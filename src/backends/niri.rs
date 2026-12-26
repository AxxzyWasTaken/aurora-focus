//! Niri backend: newline-delimited JSON event stream carrying the full window state.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, Visitor};

use crate::backend_api::{self, Backend, BackendChange, Snapshot, make_snapshot, unix_connect};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const READ_CHUNK_SIZE: usize = 8192;
const MAX_LINE_BUF: usize = 16 * 1024 * 1024;
const MAX_REPLY_LEN: usize = 64 * 1024;

type WindowMap = HashMap<u64, (Option<i32>, Option<u64>)>;
type WorkspaceMap = HashMap<u64, (Option<String>, bool)>;

#[derive(Deserialize)]
struct NiriWorkspace {
    id: u64,
    #[serde(default)]
    output: Option<String>,
    is_active: bool,
}

#[derive(Deserialize)]
struct NiriWindow {
    id: u64,
    #[serde(default)]
    pid: Option<i32>,
    #[serde(default)]
    workspace_id: Option<u64>,
}

#[derive(Deserialize)]
struct WorkspacesChangedBody {
    workspaces: Vec<NiriWorkspace>,
}

#[derive(Deserialize)]
struct WorkspaceActivatedBody {
    id: u64,
}

#[derive(Deserialize)]
struct WindowsChangedBody {
    windows: Vec<NiriWindow>,
}

#[derive(Deserialize)]
struct WindowOpenedOrChangedBody {
    window: NiriWindow,
}

#[derive(Deserialize)]
struct WindowClosedBody {
    id: u64,
}

struct EventSeed<'a> {
    windows: &'a mut Option<WindowMap>,
    workspaces: &'a mut Option<WorkspaceMap>,
}

impl<'de> DeserializeSeed<'de> for EventSeed<'_> {
    type Value = BackendChange;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        struct EventMapVisitor<'a> {
            windows: &'a mut Option<WindowMap>,
            workspaces: &'a mut Option<WorkspaceMap>,
        }

        impl<'de> Visitor<'de> for EventMapVisitor<'_> {
            type Value = BackendChange;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a Niri event JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut need = BackendChange::None;
                while let Some(name) = map.next_key::<&str>()? {
                    let change = match name {
                        "WorkspacesChanged" => {
                            let body: WorkspacesChangedBody = map.next_value()?;
                            let mut next = HashMap::with_capacity(body.workspaces.len());
                            for ws in body.workspaces {
                                next.insert(ws.id, (ws.output, ws.is_active));
                            }
                            *self.workspaces = Some(next);
                            BackendChange::Rescan
                        }
                        "WorkspaceActivated" => {
                            let body: WorkspaceActivatedBody = map.next_value()?;
                            if let Some(workspaces) = self.workspaces.as_mut()
                                && let Some((output, _)) = workspaces.get(&body.id).cloned()
                            {
                                for (&wid, (ws_output, active)) in workspaces.iter_mut() {
                                    if *ws_output == output {
                                        *active = wid == body.id;
                                    }
                                }
                                BackendChange::Refresh
                            } else {
                                BackendChange::None
                            }
                        }
                        "WindowsChanged" => {
                            let body: WindowsChangedBody = map.next_value()?;
                            let mut next = HashMap::with_capacity(body.windows.len());
                            for w in body.windows {
                                next.insert(w.id, (w.pid, w.workspace_id));
                            }
                            *self.windows = Some(next);
                            BackendChange::Rescan
                        }
                        "WindowOpenedOrChanged" => {
                            let body: WindowOpenedOrChangedBody = map.next_value()?;
                            if let Some(windows) = self.windows.as_mut() {
                                let new_val = (body.window.pid, body.window.workspace_id);
                                let old = windows.insert(body.window.id, new_val);
                                if old == Some(new_val) {
                                    BackendChange::None
                                } else if old.is_some_and(|o| o.0 == new_val.0) {
                                    BackendChange::Refresh
                                } else {
                                    BackendChange::Rescan
                                }
                            } else {
                                BackendChange::None
                            }
                        }
                        "WindowClosed" => {
                            let body: WindowClosedBody = map.next_value()?;
                            if let Some(windows) = self.windows.as_mut() {
                                windows.remove(&body.id);
                                BackendChange::Rescan
                            } else {
                                BackendChange::None
                            }
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                            BackendChange::None
                        }
                    };
                    need = need.stronger(change);
                }
                Ok(need)
            }
        }

        deserializer.deserialize_map(EventMapVisitor {
            windows: self.windows,
            workspaces: self.workspaces,
        })
    }
}

/// Niri compositor backend.
pub struct Niri {
    sock: Option<UnixStream>,
    rest: Vec<u8>,
    read_buf: Vec<u8>,
    windows: Option<WindowMap>,
    workspaces: Option<WorkspaceMap>,
}

impl Niri {
    /// Create an unconnected instance (for unit testing `feed` and `snapshot`).
    pub fn new_unconnected() -> Self {
        Self {
            sock: None,
            rest: Vec::with_capacity(4096),
            read_buf: Vec::with_capacity(8192),
            windows: None,
            workspaces: None,
        }
    }

    /// Discover and connect to a running Niri instance under `runtime_dir`.
    ///
    /// Tries `$NIRI_SOCKET` first, then `<runtime_dir>/niri.*.sock` sorted by
    /// modification time (newest first).
    pub fn connect_new(runtime_dir: &str) -> Result<Option<Self>, String> {
        let env_sock = std::env::var("NIRI_SOCKET").ok().filter(|s| !s.is_empty());
        Self::connect_with_socket(runtime_dir, env_sock.as_deref())
    }

    /// Connect with an explicit optional socket override (useful for tests).
    pub fn connect_with_socket(
        runtime_dir: &str,
        socket_override: Option<&str>,
    ) -> Result<Option<Self>, String> {
        for path in candidate_sockets(runtime_dir, socket_override) {
            let mut sock = match unix_connect(&path, CONNECT_TIMEOUT) {
                Ok(s) => s,
                Err(_) => continue,
            };

            sock.write_all(b"\"EventStream\"\n")
                .map_err(|e| format!("failed to request event stream: {e}"))?;

            // Read byte-by-byte until '\n' so initial event lines immediately
            // following the Ok reply stay unread in the kernel buffer for epoll.
            let mut reply = Vec::with_capacity(64);
            let mut byte = [0u8; 1];
            loop {
                match sock.read(&mut byte) {
                    Ok(0) => return Err("connection closed".to_string()),
                    Ok(_) => {
                        reply.push(byte[0]);
                        if byte[0] == b'\n' {
                            break;
                        }
                        if reply.len() > MAX_REPLY_LEN {
                            return Err("event stream reply too long".to_string());
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(format!("failed to read event stream reply: {e}")),
                }
            }

            let ok = serde_json::from_slice::<serde_json::Value>(&reply)
                .map_err(|e| format!("invalid event stream reply: {e}"))?
                .as_object()
                .is_some_and(|obj| obj.contains_key("Ok"));
            if !ok {
                return Err("event stream refused".to_string());
            }

            sock.set_nonblocking(true)
                .map_err(|e| format!("failed to set non-blocking mode: {e}"))?;

            return Ok(Some(Self {
                sock: Some(sock),
                rest: Vec::with_capacity(4096),
                read_buf: Vec::with_capacity(8192),
                windows: None,
                workspaces: None,
            }));
        }
        Ok(None)
    }

    fn is_complete(&self) -> bool {
        self.windows.is_some() && self.workspaces.is_some()
    }

    /// Digest event bytes from Niri's event stream.
    pub fn feed(&mut self, data: &[u8]) -> Result<BackendChange, String> {
        self.rest.extend_from_slice(data);

        let Some(last_nl) = self.rest.iter().rposition(|&b| b == b'\n') else {
            if self.rest.len() > MAX_LINE_BUF {
                self.rest.clear();
                return Err("event line exceeds maximum buffer size".to_string());
            }
            return Ok(BackendChange::None);
        };

        let mut need = BackendChange::None;
        let parse_result: Result<(), String> = (|| {
            for line in self.rest[..last_nl].split(|&b| b == b'\n') {
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let mut de = serde_json::Deserializer::from_slice(line);
                let seed = EventSeed {
                    windows: &mut self.windows,
                    workspaces: &mut self.workspaces,
                };
                let change = seed
                    .deserialize(&mut de)
                    .map_err(|e| format!("invalid event json: {e}"))?;
                de.end().map_err(|e| format!("trailing event json: {e}"))?;
                need = need.stronger(change);
            }
            Ok(())
        })();

        self.rest.drain(..=last_nl);
        parse_result?;

        if self.rest.len() > MAX_LINE_BUF {
            self.rest.clear();
            return Err("event line exceeds maximum buffer size".to_string());
        }

        Ok(if self.is_complete() {
            need
        } else {
            BackendChange::None
        })
    }
}

fn candidate_sockets(runtime_dir: &str, socket_override: Option<&str>) -> Vec<String> {
    let mut found: Vec<(SystemTime, String)> = Vec::new();
    if let Ok(entries) = fs::read_dir(runtime_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.len() >= "niri..sock".len()
                && name_str.starts_with("niri.")
                && name_str.ends_with(".sock")
            {
                let path = entry.path();
                if let Ok(meta) = fs::metadata(&path)
                    && let Some(path_str) = path.to_str()
                {
                    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    found.push((mtime, path_str.to_string()));
                }
            }
        }
    }
    found.sort_by_key(|a| std::cmp::Reverse(a.0));

    let mut out = Vec::with_capacity(found.len() + usize::from(socket_override.is_some()));
    if let Some(s) = socket_override
        && !s.is_empty()
    {
        out.push(s.to_string());
    }
    out.extend(found.into_iter().map(|(_, p)| p));
    out
}

impl Backend for Niri {
    fn name(&self) -> &'static str {
        "niri"
    }

    fn raw_fd(&self) -> Option<RawFd> {
        self.sock.as_ref().map(AsRawFd::as_raw_fd)
    }

    fn on_readable(&mut self) -> BackendChange {
        let Some(sock) = self.sock.as_mut() else {
            return BackendChange::Lost;
        };

        self.read_buf.clear();
        let mut tmp = [0u8; READ_CHUNK_SIZE];
        let mut eof = false;

        loop {
            match sock.read(&mut tmp) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => self.read_buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    eof = true;
                    break;
                }
            }
        }

        if eof {
            self.close();
            return BackendChange::Lost;
        }

        let buf = std::mem::take(&mut self.read_buf);
        let res = self.feed(&buf);
        self.read_buf = buf;

        match res {
            Ok(change) => change,
            Err(e) => {
                backend_api::log(&format!("{}: bad event stream ({e})", self.name()));
                self.close();
                BackendChange::Lost
            }
        }
    }

    fn snapshot(&mut self) -> Result<Option<Snapshot>, String> {
        let (Some(windows), Some(workspaces)) = (self.windows.as_ref(), self.workspaces.as_ref())
        else {
            return Ok(None);
        };

        let shown: HashSet<u64> = workspaces
            .iter()
            .filter_map(|(&ws_id, (output, active))| {
                (*active && output.as_deref().is_some_and(|o| !o.is_empty())).then_some(ws_id)
            })
            .collect();

        Ok(Some(make_snapshot(windows.iter().map(
            |(&wid, &(pid, ws))| {
                (
                    wid.to_string(),
                    pid.unwrap_or(0),
                    ws.is_some_and(|w| shown.contains(&w)),
                )
            },
        ))))
    }

    fn close(&mut self) {
        self.sock = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::thread;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        let n = std::time::SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        p.push(format!("af-niri-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn initial_niri() -> Niri {
        let mut b = Niri::new_unconnected();
        let ws_line = concat!(
            r#"{"WorkspacesChanged":{"workspaces":["#,
            r#"{"id":1,"idx":1,"name":null,"output":"eDP-1","is_urgent":false,"is_active":true,"is_focused":true,"active_window_id":null},"#,
            r#"{"id":2,"idx":2,"name":null,"output":"eDP-1","is_urgent":false,"is_active":false,"is_focused":false,"active_window_id":null},"#,
            r#"{"id":3,"idx":3,"name":null,"output":"DP-1","is_urgent":false,"is_active":true,"is_focused":true,"active_window_id":null},"#,
            r#"{"id":4,"idx":4,"name":null,"output":null,"is_urgent":false,"is_active":true,"is_focused":true,"active_window_id":null}"#,
            "]}}\n"
        );
        // Half the state is no state
        assert_eq!(b.feed(ws_line.as_bytes()).unwrap(), BackendChange::None);
        assert_eq!(b.snapshot().unwrap(), None);

        let win_line = concat!(
            r#"{"WindowsChanged":{"windows":["#,
            r#"{"id":10,"title":"x","app_id":"x","pid":100,"workspace_id":1,"is_focused":false,"is_floating":false,"is_urgent":false},"#,
            r#"{"id":20,"title":"x","app_id":"x","pid":200,"workspace_id":2,"is_focused":false,"is_floating":false,"is_urgent":false},"#,
            r#"{"id":30,"title":"x","app_id":"x","pid":300,"workspace_id":3,"is_focused":false,"is_floating":false,"is_urgent":false},"#,
            r#"{"id":40,"title":"x","app_id":"x","pid":400,"workspace_id":4,"is_focused":false,"is_floating":false,"is_urgent":false},"#,
            r#"{"id":50,"title":"x","app_id":"x","pid":null,"workspace_id":1,"is_focused":false,"is_floating":false,"is_urgent":false},"#,
            r#"{"id":60,"title":"x","app_id":"x","pid":600,"workspace_id":null,"is_focused":false,"is_floating":false,"is_urgent":false}"#,
            "]}}\n"
        );
        assert_eq!(b.feed(win_line.as_bytes()).unwrap(), BackendChange::Rescan);
        b
    }

    #[test]
    fn initial_state_and_incremental_events() {
        let mut b = initial_niri();
        let snap = b.snapshot().unwrap().unwrap();
        assert_eq!(snap.window_pids, [100, 200, 300, 400, 600].into());
        assert_eq!(snap.visible_pids, [100, 300].into());
        assert_eq!(snap.visible_ids, ["10".to_string(), "30".to_string()].into());

        // Workspace switch is per-output
        assert_eq!(
            b.feed(br#"{"WorkspaceActivated":{"id":2,"focused":true}}"#.as_slice())
                .unwrap(),
            BackendChange::None
        );
        assert_eq!(b.feed(b"\n").unwrap(), BackendChange::Refresh);
        assert_eq!(b.snapshot().unwrap().unwrap().visible_pids, [200, 300].into());

        // Move window 10 to workspace 2 -> refresh (same pid)
        assert_eq!(
            b.feed(
                b"{\"WindowOpenedOrChanged\":{\"window\":{\"id\":10,\"title\":\"x\",\"app_id\":\"x\",\"pid\":100,\"workspace_id\":2}}}\n"
            )
            .unwrap(),
            BackendChange::Refresh
        );
        assert_eq!(
            b.snapshot().unwrap().unwrap().visible_pids,
            [100, 200, 300].into()
        );

        // Open and close window -> rescan
        assert_eq!(
            b.feed(
                b"{\"WindowOpenedOrChanged\":{\"window\":{\"id\":70,\"title\":\"x\",\"app_id\":\"x\",\"pid\":700,\"workspace_id\":2}}}\n"
            )
            .unwrap(),
            BackendChange::Rescan
        );
        assert!(b.snapshot().unwrap().unwrap().visible_pids.contains(&700));

        assert_eq!(
            b.feed(b"{\"WindowClosed\":{\"id\":70}}\n").unwrap(),
            BackendChange::Rescan
        );
        assert!(!b.snapshot().unwrap().unwrap().window_pids.contains(&700));

        // Noise events
        assert_eq!(
            b.feed(
                b"{\"WindowOpenedOrChanged\":{\"window\":{\"id\":10,\"title\":\"new title\",\"app_id\":\"x\",\"pid\":100,\"workspace_id\":2}}}\n"
            )
            .unwrap(),
            BackendChange::None
        );
        assert_eq!(
            b.feed(b"{\"WindowFocusChanged\":{\"id\":10}}\n").unwrap(),
            BackendChange::None
        );
        assert_eq!(
            b.feed(b"{\"SomethingFromTheFuture\":{\"x\":[1]}}\n")
                .unwrap(),
            BackendChange::None
        );

        // Malformed JSON
        assert!(b.feed(b"nonsense\n").is_err());
    }

    #[test]
    fn fake_niri_socket_preserves_initial_events_and_handles_split_reads() {
        let runtime = temp_dir("sock");
        let sock_path = runtime.join("niri.wayland-1.77.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let srv = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut req = [0u8; 64];
            let n = conn.read(&mut req).unwrap();
            assert_eq!(&req[..n], b"\"EventStream\"\n");

            // Send Ok reply AND initial state in a single write (matching FakeNiri!)
            let initial = concat!(
                "{\"Ok\":\"Handled\"}\n",
                "{\"WorkspacesChanged\":{\"workspaces\":[{\"id\":1,\"output\":\"eDP-1\",\"is_active\":true},{\"id\":2,\"output\":\"eDP-1\",\"is_active\":false}]}}\n",
                "{\"WindowsChanged\":{\"windows\":[{\"id\":10,\"pid\":100,\"workspace_id\":1},{\"id\":20,\"pid\":200,\"workspace_id\":2}]}}\n",
                "{\"KeyboardLayoutsChanged\":{\"keyboard_layouts\":{\"names\":[]}}}\n",
            );
            conn.write_all(initial.as_bytes()).unwrap();
            thread::sleep(Duration::from_millis(30));

            // Send WorkspaceActivated in 7-byte chunks
            let ev = b"{\"WorkspaceActivated\":{\"id\":2,\"focused\":true}}\n";
            for chunk in ev.chunks(7) {
                conn.write_all(chunk).unwrap();
                thread::sleep(Duration::from_millis(5));
            }
            thread::sleep(Duration::from_millis(20));

            // Send garbage -> backend must close and return Lost
            conn.write_all(b"not json at all\n").unwrap();
            thread::sleep(Duration::from_millis(20));
        });

        let mut backend = Niri::connect_with_socket(runtime.to_str().unwrap(), None)
            .unwrap()
            .expect("should connect");
        assert_eq!(backend.name(), "niri");
        assert!(backend.raw_fd().is_some());

        // Initial WorkspacesChanged + WindowsChanged were left unread in kernel buffer
        assert_eq!(backend.on_readable(), BackendChange::Rescan);
        let snap = backend.snapshot().unwrap().unwrap();
        assert_eq!(snap.visible_pids, [100].into());

        // Wait for chunked WorkspaceActivated
        let mut saw_refresh = false;
        for _ in 0..20 {
            thread::sleep(Duration::from_millis(10));
            if backend.on_readable() == BackendChange::Refresh {
                saw_refresh = true;
                break;
            }
        }
        assert!(saw_refresh, "expected Refresh from chunked WorkspaceActivated");
        assert_eq!(backend.snapshot().unwrap().unwrap().visible_pids, [200].into());

        // Wait for garbage -> Lost
        let mut saw_lost = false;
        for _ in 0..20 {
            thread::sleep(Duration::from_millis(10));
            if backend.on_readable() == BackendChange::Lost {
                saw_lost = true;
                break;
            }
        }
        assert!(saw_lost, "expected Lost on garbage stream");
        assert!(backend.raw_fd().is_none());

        srv.join().unwrap();
        let _ = fs::remove_dir_all(&runtime);
    }
}
