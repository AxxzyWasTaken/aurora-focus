//! Hyprland backend: event stream on `.socket2.sock`, state from `.socket.sock`.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Deserializer};

use crate::backend_api::{self, Backend, BackendChange, Snapshot, make_snapshot, unix_connect};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const READ_CHUNK_SIZE: usize = 8192;
const MAX_LINE_BUF: usize = 16 * 1024 * 1024;

fn is_rescan_event(name: &str) -> bool {
    matches!(name, "openwindow" | "closewindow")
}

fn is_refresh_event(name: &str) -> bool {
    matches!(
        name,
        "workspace"
            | "workspacev2"
            | "movewindow"
            | "movewindowv2"
            | "activespecial"
            | "activespecialv2"
            | "moveworkspace"
            | "moveworkspacev2"
            | "renameworkspace"
            | "monitoradded"
            | "monitoraddedv2"
            | "monitorremoved"
            | "monitorremovedv2"
            | "togglegroup"
            | "moveintogroup"
            | "moveoutofgroup"
            | "pin"
            | "minimized"
    )
}

fn default_true_opt() -> Option<bool> {
    Some(true)
}

fn de_bool_or_null<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(false))
}

fn de_string_or_null<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

/// Workspace identifier in Hyprland JSON (integer in practice; `0` and `""` mean "no workspace").
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WorkspaceId {
    Int(i64),
    Str(String),
}

fn de_workspace_id<'de, D>(deserializer: D) -> Result<Option<WorkspaceId>, D::Error>
where
    D: Deserializer<'de>,
{
    struct WsIdVisitor;

    impl<'de> serde::de::Visitor<'de> for WsIdVisitor {
        type Value = Option<WorkspaceId>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a workspace id (integer, string, or null)")
        }

        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
            Ok(if v == 0 {
                None
            } else {
                Some(WorkspaceId::Int(v))
            })
        }

        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
            Ok(if v == 0 {
                None
            } else {
                Some(WorkspaceId::Int(v as i64))
            })
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok(if v.is_empty() {
                None
            } else {
                Some(WorkspaceId::Str(v.to_string()))
            })
        }

        fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
            Ok(if v.is_empty() {
                None
            } else {
                Some(WorkspaceId::Str(v))
            })
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
    }

    deserializer.deserialize_any(WsIdVisitor)
}

/// Workspace reference embedded inside a Hyprland monitor or client object.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct WorkspaceRef {
    #[serde(default, deserialize_with = "de_workspace_id")]
    pub id: Option<WorkspaceId>,
    #[serde(default)]
    pub name: Option<String>,
}

/// Monitor entry returned by `j/monitors`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Monitor {
    #[serde(default, deserialize_with = "de_bool_or_null")]
    pub disabled: bool,
    #[serde(rename = "activeWorkspace", default)]
    pub active_workspace: Option<WorkspaceRef>,
    #[serde(rename = "specialWorkspace", default)]
    pub special_workspace: Option<WorkspaceRef>,
}

/// Client (window) entry returned by `j/clients`.
#[derive(Debug, Clone, Deserialize)]
pub struct Client {
    #[serde(default, deserialize_with = "de_string_or_null")]
    pub address: String,
    #[serde(default)]
    pub pid: Option<i64>,
    #[serde(default = "default_true_opt")]
    pub mapped: Option<bool>,
    #[serde(default, deserialize_with = "de_bool_or_null")]
    pub hidden: bool,
    #[serde(default, deserialize_with = "de_bool_or_null")]
    pub pinned: bool,
    #[serde(default)]
    pub workspace: Option<WorkspaceRef>,
}

/// Compute window visibility from Hyprland's `j/monitors` and `j/clients` output.
///
/// Hyprland's own `visible` field is true for every mapped window, including on
/// hidden workspaces, so visibility is derived from the monitors' active and
/// special workspaces.
pub fn take_snapshot(monitors: &[Monitor], clients: &[Client]) -> Snapshot {
    let mut shown_names: HashSet<&str> = HashSet::with_capacity(monitors.len() * 2);
    let mut shown_ids: HashSet<&WorkspaceId> = HashSet::with_capacity(monitors.len() * 2);

    for mon in monitors {
        if !mon.disabled {
            for ws in [mon.active_workspace.as_ref(), mon.special_workspace.as_ref()]
                .into_iter()
                .flatten()
            {
                if let Some(name) = ws.name.as_deref()
                    && !name.is_empty()
                {
                    shown_names.insert(name);
                }
                if let Some(id) = ws.id.as_ref() {
                    shown_ids.insert(id);
                }
            }
        }
    }

    make_snapshot(
        clients
            .iter()
            .filter(|win| win.mapped == Some(true))
            .map(|win| {
                let wid = win
                    .address
                    .strip_prefix("0x")
                    .unwrap_or(&win.address)
                    .to_string();
                let pid = win
                    .pid
                    .and_then(|p| i32::try_from(p).ok())
                    .unwrap_or(-1);
                let on_shown_ws = win.workspace.as_ref().is_some_and(|ws| {
                    ws.name
                        .as_deref()
                        .is_some_and(|n| !n.is_empty() && shown_names.contains(n))
                        || ws.id.as_ref().is_some_and(|id| shown_ids.contains(id))
                });
                let seen = !win.hidden && (win.pinned || on_shown_ws);
                (wid, pid, seen)
            }),
    )
}

/// Incremental newline-delimited parser for Hyprland's `.socket2.sock` stream.
#[derive(Debug, Default)]
pub struct EventParser {
    rest: Vec<u8>,
}

impl EventParser {
    pub fn new() -> Self {
        Self {
            rest: Vec::with_capacity(1024),
        }
    }

    /// Buffered partial-line bytes waiting for the next newline.
    pub fn buffered_len(&self) -> usize {
        self.rest.len()
    }

    /// Digest event bytes and classify them into `None`, `Refresh`, or `Rescan`.
    ///
    /// Returns `Err` if an unterminated line exceeds the safety bound.
    pub fn feed(
        &mut self,
        data: &[u8],
        visible_ids: &HashSet<String>,
    ) -> Result<BackendChange, String> {
        self.rest.extend_from_slice(data);

        let Some(last_nl) = self.rest.iter().rposition(|&b| b == b'\n') else {
            if self.rest.len() > MAX_LINE_BUF {
                self.rest.clear();
                return Err("event line exceeds maximum buffer size".to_string());
            }
            return Ok(BackendChange::None);
        };

        let mut need = BackendChange::None;
        for line in self.rest[..last_nl].split(|&b| b == b'\n') {
            let change = classify_line(line, visible_ids);
            if change == BackendChange::Rescan {
                need = BackendChange::Rescan;
                break;
            }
            need = need.stronger(change);
        }

        self.rest.drain(..=last_nl);
        if self.rest.len() > MAX_LINE_BUF {
            self.rest.clear();
            return Err("event line exceeds maximum buffer size".to_string());
        }
        Ok(need)
    }
}

fn classify_line(line: &[u8], visible_ids: &HashSet<String>) -> BackendChange {
    match std::str::from_utf8(line) {
        Ok(s) => classify_str(s, visible_ids),
        Err(_) => {
            let lossy = String::from_utf8_lossy(line);
            classify_str(&lossy, visible_ids)
        }
    }
}

fn classify_str(line: &str, visible_ids: &HashSet<String>) -> BackendChange {
    let (name, arg) = match line.split_once(">>") {
        Some((n, a)) => (n, a),
        None => (line, ""),
    };
    if is_rescan_event(name) {
        return BackendChange::Rescan;
    }
    // Focus moves constantly, but only changes what is on screen when it brings
    // another tab of a group to the front.
    if is_refresh_event(name)
        || (name == "activewindowv2"
            && !arg.is_empty()
            && arg != ","
            && !visible_ids.contains(arg))
    {
        return BackendChange::Refresh;
    }
    BackendChange::None
}

/// Hyprland compositor backend.
pub struct Hyprland {
    dir: String,
    sock: Option<UnixStream>,
    parser: EventParser,
    visible_ids: HashSet<String>,
    read_buf: Vec<u8>,
    query_buf: Vec<u8>,
}

impl Hyprland {
    /// Discover and connect to a running Hyprland instance under `runtime_dir`.
    ///
    /// Tries `$HYPRLAND_INSTANCE_SIGNATURE` first, then falls back to directories
    /// in `<runtime_dir>/hypr/*/` sorted by modification time (newest first).
    pub fn connect_new(runtime_dir: &str) -> Result<Option<Self>, String> {
        let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
            .ok()
            .filter(|s| !s.is_empty());
        Self::connect_with_signature(runtime_dir, sig.as_deref())
    }

    /// Connect with an explicit optional instance signature (useful for tests).
    pub fn connect_with_signature(
        runtime_dir: &str,
        signature: Option<&str>,
    ) -> Result<Option<Self>, String> {
        let base = format!("{runtime_dir}/hypr");
        let candidates = candidate_dirs(&base, signature);
        for dir in candidates {
            let ev_path = format!("{dir}/.socket2.sock");
            let sock = match unix_connect(&ev_path, CONNECT_TIMEOUT) {
                Ok(s) => s,
                Err(_) => continue,
            };
            sock.set_nonblocking(true)
                .map_err(|e| format!("failed to set non-blocking mode: {e}"))?;
            return Ok(Some(Self {
                dir,
                sock: Some(sock),
                parser: EventParser::new(),
                visible_ids: HashSet::new(),
                read_buf: Vec::with_capacity(8192),
                query_buf: Vec::with_capacity(16384),
            }));
        }
        Ok(None)
    }

    fn query<T: serde::de::DeserializeOwned>(&mut self, command: &[u8]) -> Result<T, String> {
        let cmd_path = format!("{}/.socket.sock", self.dir);
        let mut sock =
            unix_connect(&cmd_path, CONNECT_TIMEOUT).map_err(|e| format!("{cmd_path}: {e}"))?;
        sock.write_all(command)
            .map_err(|e| format!("write command: {e}"))?;

        self.query_buf.clear();
        sock.read_to_end(&mut self.query_buf)
            .map_err(|e| format!("read reply: {e}"))?;

        let parsed = match std::str::from_utf8(&self.query_buf) {
            Ok(s) => serde_json::from_str(s),
            Err(_) => {
                let lossy = String::from_utf8_lossy(&self.query_buf);
                serde_json::from_str(&lossy)
            }
        };
        parsed.map_err(|e| {
            if e.is_data() {
                format!("fatal: unexpected json schema: {e}")
            } else {
                format!("invalid json: {e}")
            }
        })
    }
}

fn candidate_dirs(base: &str, signature: Option<&str>) -> Vec<String> {
    let mut dirs: Vec<(SystemTime, String)> = Vec::new();
    if let Ok(entries) = fs::read_dir(base) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            if let Ok(meta) = fs::metadata(&path)
                && meta.is_dir()
            {
                let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                if let Some(s) = path.to_str() {
                    dirs.push((mtime, s.to_string()));
                }
            }
        }
    }
    dirs.sort_by_key(|a| std::cmp::Reverse(a.0));

    let mut out = Vec::with_capacity(dirs.len() + usize::from(signature.is_some()));
    if let Some(sig) = signature
        && !sig.is_empty()
    {
        let p = Path::new(base).join(sig);
        if let Some(s) = p.to_str() {
            out.push(s.to_string());
        }
    }
    out.extend(dirs.into_iter().map(|(_, p)| p));
    out
}

impl Backend for Hyprland {
    fn name(&self) -> &'static str {
        "hyprland"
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

        match self.parser.feed(&self.read_buf, &self.visible_ids) {
            Ok(change) => change,
            Err(e) => {
                backend_api::log(&format!("{}: bad event stream ({e})", self.name()));
                self.close();
                BackendChange::Lost
            }
        }
    }

    fn snapshot(&mut self) -> Result<Option<Snapshot>, String> {
        self.visible_ids.clear();
        let monitors: Vec<Monitor> = self.query(b"j/monitors")?;
        let clients: Vec<Client> = self.query(b"j/clients")?;
        let snap = take_snapshot(&monitors, &clients);
        self.visible_ids = snap.visible_ids.clone();
        Ok(Some(snap))
    }

    fn close(&mut self) {
        self.sock = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use std::thread;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        let n = std::time::SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        p.push(format!("af-hypr-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn event_parser_kinds() {
        let visible: HashSet<String> = ["aa".to_string()].into_iter().collect();
        let cases = [
            ("workspace>>2", BackendChange::Refresh),
            ("workspacev2>>2,2", BackendChange::Refresh),
            ("movewindow>>a,2", BackendChange::Refresh),
            ("movewindowv2>>a,2,2", BackendChange::Refresh),
            ("activespecial>>special:term,eDP-1", BackendChange::Refresh),
            ("activespecialv2>>,,eDP-1", BackendChange::Refresh),
            ("monitoradded>>HDMI-A-1", BackendChange::Refresh),
            ("monitorremoved>>HDMI-A-1", BackendChange::Refresh),
            ("openwindow>>a,2,foot,foot", BackendChange::Rescan),
            ("closewindow>>a", BackendChange::Rescan),
            ("activewindowv2>>aa", BackendChange::None),
            ("activewindowv2>>", BackendChange::None),
            ("activewindowv2>>,", BackendChange::None),
            ("activewindowv2>>bb", BackendChange::Refresh),
            ("windowtitlev2>>a,workspace>>2", BackendChange::None),
            ("activelayout>>k,x", BackendChange::None),
        ];

        for (line, want) in cases {
            let mut p = EventParser::new();
            let mut bytes = line.as_bytes().to_vec();
            bytes.push(b'\n');
            assert_eq!(p.feed(&bytes, &visible).unwrap(), want, "{line}");
            assert_eq!(p.buffered_len(), 0);
        }
    }

    #[test]
    fn event_parser_split_reads_and_invalid_utf8() {
        let mut p = EventParser::new();
        let empty = HashSet::new();
        assert_eq!(p.feed(b"works", &empty).unwrap(), BackendChange::None);
        assert_eq!(
            p.feed(b"pace>>2\nopenwin", &empty).unwrap(),
            BackendChange::Refresh
        );
        assert_eq!(
            p.feed(b"dow>>a,b\n", &empty).unwrap(),
            BackendChange::Rescan
        );
        assert_eq!(p.buffered_len(), 0);

        // Invalid UTF-8 in title/arg must not fail
        assert_eq!(
            p.feed(b"windowtitlev2>>a,\xff\xfe\nworkspace>>3\n", &empty)
                .unwrap(),
            BackendChange::Refresh
        );
    }

    #[test]
    fn take_snapshot_visibility_rules() {
        let monitors: Vec<Monitor> = serde_json::from_str(
            r#"[
                {"id": 0, "disabled": false,
                 "activeWorkspace": {"id": 1, "name": "1"},
                 "specialWorkspace": {"id": -98, "name": "special:x"}},
                {"id": 1, "disabled": true,
                 "activeWorkspace": {"id": 2, "name": "2"},
                 "specialWorkspace": {"id": 0, "name": ""}}
            ]"#,
        )
        .unwrap();

        let clients: Vec<Client> = serde_json::from_str(
            r#"[
                {"address": "0xaaaa0001", "pid": 100, "mapped": true, "hidden": false, "pinned": false, "visible": true, "workspace": {"id": 1, "name": "1"}},
                {"address": "0xaaaa0002", "pid": 200, "mapped": true, "hidden": false, "pinned": false, "visible": true, "workspace": {"id": 2, "name": "2"}},
                {"address": "0xaaaa0003", "pid": 300, "mapped": true, "hidden": false, "pinned": false, "workspace": {"id": -98, "name": "special:x"}},
                {"address": "0xaaaa0004", "pid": 400, "mapped": true, "hidden": true,  "pinned": false, "workspace": {"id": 1, "name": "1"}},
                {"address": "0xaaaa0005", "pid": 500, "mapped": true, "hidden": false, "pinned": true,  "workspace": {"id": 9, "name": "9"}},
                {"address": "0xaaaa0006", "pid": 600, "mapped": false, "hidden": false, "pinned": true, "workspace": {"id": 1, "name": "1"}},
                {"address": "0xaaaa0007", "pid": 700, "mapped": true, "hidden": false, "pinned": false, "workspace": {"id": 0, "name": ""}}
            ]"#,
        )
        .unwrap();

        let snap = take_snapshot(&monitors, &clients);
        assert_eq!(snap.window_pids, [100, 200, 300, 400, 500, 700].into());
        assert_eq!(snap.visible_pids, [100, 300, 500].into());
        assert_eq!(
            snap.visible_ids,
            ["aaaa0001", "aaaa0003", "aaaa0005"]
                .into_iter()
                .map(String::from)
                .collect()
        );
    }

    #[test]
    fn fake_hyprland_socket_roundtrip_and_eof() {
        let runtime = temp_dir("sock");
        let sig_dir = runtime.join("hypr/sig");
        fs::create_dir_all(&sig_dir).unwrap();

        let req_listener = UnixListener::bind(sig_dir.join(".socket.sock")).unwrap();
        let ev_listener = UnixListener::bind(sig_dir.join(".socket2.sock")).unwrap();

        let broken = Arc::new(AtomicBool::new(false));
        let queries = Arc::new(AtomicUsize::new(0));
        let broken_t = Arc::clone(&broken);
        let queries_t = Arc::clone(&queries);

        let req_thread = thread::spawn(move || {
            for stream in req_listener.incoming().flatten() {
                let mut s = stream;
                let mut buf = [0u8; 64];
                let n = s.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                queries_t.fetch_add(1, Ordering::SeqCst);
                if broken_t.load(Ordering::SeqCst) {
                    let _ = s.write_all(b"nonsense");
                } else if &buf[..n] == b"j/monitors" {
                    let _ = s.write_all(
                        br#"[{"id":0,"disabled":false,"activeWorkspace":{"id":1,"name":"1"},"specialWorkspace":{"id":0,"name":""}}]"#,
                    );
                } else {
                    let _ = s.write_all(
                        br#"[{"address":"0xaa","pid":100,"mapped":true,"hidden":false,"pinned":false,"workspace":{"id":1,"name":"1"}},
                             {"address":"0xbb","pid":200,"mapped":true,"hidden":false,"pinned":false,"workspace":{"id":2,"name":"2"}}]"#,
                    );
                }
            }
        });

        let (tx, rx) = std::sync::mpsc::channel::<&'static [u8]>();
        let ev_thread = thread::spawn(move || {
            let (mut conn, _) = ev_listener.accept().unwrap();
            while let Ok(msg) = rx.recv() {
                conn.write_all(msg).unwrap();
            }
            drop(conn);
        });

        // Stale signature falls back to existing sig directory
        let mut backend =
            Hyprland::connect_with_signature(runtime.to_str().unwrap(), Some("stale"))
                .unwrap()
                .expect("should connect");
        assert_eq!(backend.name(), "hyprland");
        assert!(backend.raw_fd().is_some());

        let snap = backend.snapshot().unwrap().expect("snapshot");
        assert_eq!(snap.window_pids, [100, 200].into());
        assert_eq!(snap.visible_pids, [100].into());
        assert_eq!(queries.load(Ordering::SeqCst), 2);

        let wait_readable = |fd: RawFd| {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, 2000) };
            assert!(rc > 0, "expected readable socket");
        };

        // First event: focus on already-visible window -> None
        tx.send(b"activewindowv2>>aa\n").unwrap();
        wait_readable(backend.raw_fd().unwrap());
        assert_eq!(backend.on_readable(), BackendChange::None);

        // Next event -> Refresh
        tx.send(b"workspace>>2\n").unwrap();
        wait_readable(backend.raw_fd().unwrap());
        assert_eq!(backend.on_readable(), BackendChange::Refresh);

        // Next event -> Rescan
        tx.send(b"openwindow>>cc,1,foot,foot\n").unwrap();
        wait_readable(backend.raw_fd().unwrap());
        assert_eq!(backend.on_readable(), BackendChange::Rescan);

        // Broken reply -> snapshot error
        broken.store(true, Ordering::SeqCst);
        assert!(backend.snapshot().is_err());

        // EOF -> Lost + closed
        drop(tx);
        ev_thread.join().unwrap();
        wait_readable(backend.raw_fd().unwrap());
        assert_eq!(backend.on_readable(), BackendChange::Lost);
        assert!(backend.raw_fd().is_none());

        // Stop req_thread
        drop(UnixStream::connect(sig_dir.join(".socket.sock")));
        let _ = req_thread.join();
        let _ = fs::remove_dir_all(&runtime);
    }
}
