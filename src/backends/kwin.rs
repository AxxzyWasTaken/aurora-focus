//! KWin 6 (Plasma, Wayland and X11) compositor backend.
//!
//! Loads an embedded JavaScript snippet into KWin over the session D-Bus only while
//! the daemon is enforcing, receives `Update(s)` calls with the JSON window list,
//! and unloads/removes the script cleanly on close or crash recovery.

use std::collections::HashSet;
use std::fs::{self, DirBuilder};
use std::os::fd::RawFd;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use crate::backend_api::{Backend, BackendChange, Snapshot, log, make_snapshot};
use crate::dbus::{
    DBUS_DEST, DBUS_IFACE, DEFAULT_TIMEOUT, DbusConn, DbusEncoder, DbusMessage,
    FLAG_NO_REPLY_EXPECTED, MessageType, match_rule_name_owner_changed,
};

pub const KWIN: &str = "org.kde.KWin";
pub const SCRIPTING: &str = "org.kde.kwin.Scripting";
pub const PATH: &str = "/io/github/axxzywastaken/AuroraFocus";
pub const INTERFACE: &str = "io.github.axxzywastaken.AuroraFocus";

const KWIN_JS: &str = include_str!("../../backends/kwin.js");

/// Compute the KWin script name from its temporary file path (e.g. `focus-123.js` -> `aurora-focus-123`).
pub fn script_name(path: &Path) -> String {
    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let stem = base.strip_suffix(".js").unwrap_or(base);
    format!("aurora-{stem}")
}

type WindowKeySet = HashSet<(String, Option<i64>)>;

fn parse_window_payload(payload: &str) -> Result<(WindowKeySet, Snapshot), String> {
    let entries: Vec<serde_json::Value> =
        serde_json::from_str(payload).map_err(|e| format!("invalid JSON: {e}"))?;
    let mut ids = HashSet::with_capacity(entries.len());
    let mut rows = Vec::with_capacity(entries.len());
    for entry in entries {
        let arr = entry
            .as_array()
            .ok_or_else(|| "window entry is not a JSON array".to_string())?;
        if arr.len() < 3 {
            return Err("window entry has fewer than 3 elements".to_string());
        }
        let wid = match &arr[0] {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let pid_i64 = arr[1].as_i64();
        let pid = pid_i64
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(0);
        let visible = arr[2]
            .as_bool()
            .ok_or_else(|| "window visible flag is not a boolean".to_string())?;
        ids.insert((wid.clone(), pid_i64));
        rows.push((wid, pid, visible));
    }
    Ok((ids, make_snapshot(rows)))
}

/// KWin 6 D-Bus push backend.
pub struct KWin {
    bus: Option<DbusConn>,
    kwin_owner: String,
    script: Option<PathBuf>,
    ids: Option<WindowKeySet>,
    snap: Option<Snapshot>,
}

impl KWin {
    /// Connect to KWin on the session bus and load the embedded watcher script.
    ///
    /// Returns `Ok(None)` if `org.kde.KWin` is not present on the session bus,
    /// or `Err(...)` if the session bus or KWin scripting failed.
    pub fn connect_new(runtime_dir: &str) -> Result<Option<Self>, String> {
        let bus = DbusConn::connect_session().map_err(|e| format!("no session bus ({e})"))?;
        Self::connect_with_bus(runtime_dir, bus)
    }

    /// Connect using an explicit D-Bus address (primarily for tests).
    pub fn connect_on_address(runtime_dir: &str, bus_address: &str) -> Result<Option<Self>, String> {
        let bus = DbusConn::connect_address(bus_address)
            .map_err(|e| format!("no session bus ({e})"))?;
        Self::connect_with_bus(runtime_dir, bus)
    }

    fn connect_with_bus(runtime_dir: &str, mut bus: DbusConn) -> Result<Option<Self>, String> {
        // Subscribe to NameOwnerChanged BEFORE querying the current owner so a
        // KWin restart in between cannot leave us with a stale owner name.
        let rule = match_rule_name_owner_changed(KWIN);
        bus.add_match(&rule).map_err(|e| e.to_string())?;

        let Some(kwin_owner) = bus.get_name_owner(KWIN).map_err(|e| e.to_string())? else {
            return Ok(None);
        };

        let mut backend = Self {
            bus: Some(bus),
            kwin_owner,
            script: None,
            ids: None,
            snap: None,
        };

        if let Err(e) = backend.load_script(runtime_dir) {
            backend.close();
            return Err(e);
        }

        // Process any Update or NameOwnerChanged that arrived during loadScript/start.
        if backend.on_readable() == BackendChange::Lost {
            return Ok(None);
        }

        Ok(Some(backend))
    }

    fn load_script(&mut self, runtime_dir: &str) -> Result<(), String> {
        let unique = self
            .bus
            .as_ref()
            .ok_or_else(|| "session bus not connected".to_string())?
            .unique_name()
            .to_string();

        let source = KWIN_JS
            .replace("@ADDRESS@", &unique)
            .replace("@PATH@", PATH)
            .replace("@INTERFACE@", INTERFACE);

        let dir = PathBuf::from(runtime_dir).join("aurora-focus");
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|e| format!("create {}: {e}", dir.display()))?;

        let path = dir.join(format!("focus-{}.js", std::process::id()));
        fs::write(&path, source).map_err(|e| format!("write {}: {e}", path.display()))?;
        self.script = Some(path.clone());

        let path_str = path.to_string_lossy();
        let name = script_name(&path);

        let bus = self.bus.as_mut().unwrap();
        let mut enc = DbusEncoder::new();
        enc.write_string(&path_str);
        enc.write_string(&name);
        let reply = bus
            .call_blocking(
                KWIN,
                "/Scripting",
                SCRIPTING,
                "loadScript",
                "ss",
                enc.as_bytes(),
                DEFAULT_TIMEOUT,
            )
            .map_err(|e| format!("loadScript: {e}"))?;
        let script_id = reply
            .decode_i32()
            .map_err(|e| format!("loadScript: {e}"))?;
        if script_id < 0 {
            return Err("KWin did not load the script".to_string());
        }

        // Start every loaded script that is not running yet (KWin reuses numeric IDs after unload).
        bus.call_blocking(
            KWIN,
            "/Scripting",
            SCRIPTING,
            "start",
            "",
            &[],
            DEFAULT_TIMEOUT,
        )
        .map_err(|e| format!("start: {e}"))?;

        Ok(())
    }

    fn received(&mut self, payload: Option<&str>) -> BackendChange {
        let before = self.ids.take();
        match payload {
            None => {
                self.ids = None;
                self.snap = None;
            }
            Some(text) => match parse_window_payload(text) {
                Ok((new_ids, new_snap)) => {
                    self.ids = Some(new_ids);
                    self.snap = Some(new_snap);
                }
                Err(e) => {
                    self.ids = before;
                    log(&format!("kwin: bad payload ({e})"));
                    return BackendChange::None;
                }
            },
        }
        if self.ids != before {
            BackendChange::Rescan
        } else {
            BackendChange::Refresh
        }
    }

    fn handle_message(&mut self, msg: DbusMessage) -> BackendChange {
        match msg.msg_type {
            MessageType::MethodCall => {
                let wants_reply = (msg.flags & FLAG_NO_REPLY_EXPECTED) == 0;
                let is_update = msg.path.as_deref() == Some(PATH)
                    && msg.member.as_deref() == Some("Update")
                    && matches!(msg.interface.as_deref(), Some(INTERFACE) | None);
                if is_update {
                    if wants_reply && let Some(bus) = self.bus.as_mut() {
                        let _ = bus.send_reply(msg.serial, msg.sender.as_deref(), "", &[]);
                    }
                    if msg.sender.as_deref() == Some(self.kwin_owner.as_str()) {
                        match msg.decode_string() {
                            Ok(payload) => return self.received(Some(&payload)),
                            Err(e) => log(&format!("kwin: bad Update args ({e})")),
                        }
                    }
                } else if msg.interface.as_deref() == Some("org.freedesktop.DBus.Peer")
                    && msg.member.as_deref() == Some("Ping")
                {
                    if wants_reply && let Some(bus) = self.bus.as_mut() {
                        let _ = bus.send_reply(msg.serial, msg.sender.as_deref(), "", &[]);
                    }
                } else if wants_reply && let Some(bus) = self.bus.as_mut() {
                    let _ = bus.send_error(
                        msg.serial,
                        msg.sender.as_deref(),
                        "org.freedesktop.DBus.Error.UnknownMethod",
                        "unknown method",
                    );
                }
                BackendChange::None
            }
            MessageType::Signal => {
                if msg.sender.as_deref() == Some(DBUS_DEST)
                    && msg.interface.as_deref() == Some(DBUS_IFACE)
                    && msg.member.as_deref() == Some("NameOwnerChanged")
                    && let Ok((name, old_owner, new_owner)) = msg.decode_name_owner_changed()
                    && name == KWIN
                    && (new_owner.is_empty()
                        || old_owner == self.kwin_owner
                        || new_owner != self.kwin_owner)
                {
                    self.close();
                    return BackendChange::Lost;
                }
                BackendChange::None
            }
            _ => BackendChange::None,
        }
    }

    fn unload(bus: Option<&mut DbusConn>, path: &Path) {
        if let Some(bus) = bus {
            let mut enc = DbusEncoder::new();
            enc.write_string(&script_name(path));
            let _ = bus.call_blocking(
                KWIN,
                "/Scripting",
                SCRIPTING,
                "unloadScript",
                "s",
                enc.as_bytes(),
                DEFAULT_TIMEOUT,
            );
        }
        let _ = fs::remove_file(path);
    }

    /// Remove and unload any leftover `focus-*.js` scripts from a previously killed instance.
    pub fn clean_up(runtime_dir: &str) {
        let paths = leftover_scripts(runtime_dir);
        if paths.is_empty() {
            return;
        }
        let Ok(mut bus) = DbusConn::connect_session() else {
            return;
        };
        for path in paths {
            Self::unload(Some(&mut bus), &path);
        }
    }

    /// Clean up leftovers against an explicit D-Bus address (primarily for tests).
    pub fn clean_up_on_address(runtime_dir: &str, bus_address: &str) {
        let paths = leftover_scripts(runtime_dir);
        if paths.is_empty() {
            return;
        }
        let Ok(mut bus) = DbusConn::connect_address(bus_address) else {
            return;
        };
        for path in paths {
            Self::unload(Some(&mut bus), &path);
        }
    }
}

fn leftover_scripts(runtime_dir: &str) -> Vec<PathBuf> {
    let dir = PathBuf::from(runtime_dir).join("aurora-focus");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(name) = path.file_name().and_then(|s| s.to_str())
            && name.starts_with("focus-")
            && name.ends_with(".js")
        {
            paths.push(path);
        }
    }
    paths.sort();
    paths
}

impl Backend for KWin {
    fn name(&self) -> &'static str {
        "kwin"
    }

    fn raw_fd(&self) -> Option<RawFd> {
        self.bus.as_ref().map(DbusConn::raw_fd)
    }

    fn on_readable(&mut self) -> BackendChange {
        let mut change = BackendChange::None;
        loop {
            let msgs = match self.bus.as_mut() {
                Some(bus) => match bus.drain_incoming() {
                    Ok(msgs) => msgs,
                    Err(_) => {
                        self.close();
                        return BackendChange::Lost;
                    }
                },
                None => return BackendChange::Lost,
            };

            for msg in msgs {
                let c = self.handle_message(msg);
                change = change.stronger(c);
                if change == BackendChange::Lost {
                    return BackendChange::Lost;
                }
            }

            let Some(bus) = self.bus.as_ref() else {
                return BackendChange::Lost;
            };
            if bus.is_eof() {
                self.close();
                return BackendChange::Lost;
            }
            if !bus.has_pending() {
                break;
            }
        }
        change
    }

    fn snapshot(&mut self) -> Result<Option<Snapshot>, String> {
        Ok(self.snap.clone())
    }

    fn close(&mut self) {
        if let Some(path) = self.script.take() {
            Self::unload(self.bus.as_mut(), &path);
        }
        // Closing the D-Bus connection automatically removes all match rules.
        self.bus = None;
    }
}

impl Drop for KWin {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus::test_util::PrivateBus;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn script_name_strips_suffix() {
        assert_eq!(
            script_name(Path::new("/run/user/1000/aurora-focus/focus-42.js")),
            "aurora-focus-42"
        );
    }

    /// Spawns a mock KWin Scripting service on a private D-Bus in a background thread.
    struct MockKWin {
        cmd_tx: mpsc::Sender<MockCmd>,
        event_rx: mpsc::Receiver<String>,
        handle: Option<thread::JoinHandle<()>>,
    }

    enum MockCmd {
        Push(String),
        Quit,
    }

    impl MockKWin {
        fn start(address: &str, initial_windows: &str) -> Self {
            let (cmd_tx, cmd_rx) = mpsc::channel();
            let (event_tx, event_rx) = mpsc::channel();
            let (ready_tx, ready_rx) = mpsc::channel();
            let addr = address.to_string();
            let mut current_windows = initial_windows.to_string();

            let handle = thread::spawn(move || {
                let mut bus = DbusConn::connect_address(&addr).unwrap();
                assert_eq!(bus.request_name(KWIN, 0).unwrap(), 1);
                ready_tx.send(()).unwrap();

                let mut loaded: Option<(String, String, String, String)> = None; // (name, dest, path, iface)
                let mut running = false;

                loop {
                    if let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            MockCmd::Push(json) => {
                                current_windows = json;
                                if running && let Some((_, ref dest, ref path, ref iface)) = loaded {
                                    let mut enc = DbusEncoder::new();
                                    enc.write_string(&current_windows);
                                    let _ = bus.call_blocking(
                                        dest,
                                        path,
                                        iface,
                                        "Update",
                                        "s",
                                        enc.as_bytes(),
                                        Duration::from_secs(2),
                                    );
                                }
                            }
                            MockCmd::Quit => break,
                        }
                    }

                    let msgs = match bus.drain_incoming() {
                        Ok(m) => m,
                        Err(_) => break,
                    };
                    for msg in msgs {
                        if msg.msg_type != MessageType::MethodCall {
                            continue;
                        }
                        match msg.member.as_deref() {
                            Some("loadScript") => {
                                let vals = msg.decode_body().unwrap();
                                let script_path = vals[0].as_str().unwrap().to_string();
                                let sname = vals[1].as_str().unwrap().to_string();
                                let js = fs::read_to_string(&script_path).unwrap();
                                // Extract callDBus("@ADDRESS@", "@PATH@", "@INTERFACE@", "Update"
                                let call_part = js.split("callDBus(\"").nth(1).unwrap();
                                let parts: Vec<&str> = call_part.split('"').collect();
                                let dest = parts[0].to_string();
                                let path = parts[2].to_string();
                                let iface = parts[4].to_string();
                                loaded = Some((sname.clone(), dest, path, iface));
                                let _ = event_tx.send(format!("loadScript {sname}"));
                                let mut enc = DbusEncoder::new();
                                enc.write_i32(0);
                                bus.send_reply(
                                    msg.serial,
                                    msg.sender.as_deref(),
                                    "i",
                                    enc.as_bytes(),
                                )
                                .unwrap();
                            }
                            Some("start") => {
                                running = true;
                                let _ = event_tx.send("start".to_string());
                                bus.send_reply(msg.serial, msg.sender.as_deref(), "", &[])
                                    .unwrap();
                                if let Some((_, ref dest, ref path, ref iface)) = loaded {
                                    let mut enc = DbusEncoder::new();
                                    enc.write_string(&current_windows);
                                    let _ = bus.send_call_async(
                                        dest,
                                        path,
                                        iface,
                                        "Update",
                                        "s",
                                        enc.as_bytes(),
                                    );
                                }
                            }
                            Some("unloadScript") => {
                                let sname = msg.decode_string().unwrap();
                                let existed = loaded
                                    .as_ref()
                                    .is_some_and(|(n, ..)| n == &sname);
                                if existed {
                                    loaded = None;
                                    running = false;
                                }
                                let _ = event_tx.send(format!("unloadScript {sname}"));
                                let mut enc = DbusEncoder::new();
                                enc.write_bool(existed);
                                bus.send_reply(
                                    msg.serial,
                                    msg.sender.as_deref(),
                                    "b",
                                    enc.as_bytes(),
                                )
                                .unwrap();
                            }
                            _ => {}
                        }
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            });

            ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            Self {
                cmd_tx,
                event_rx,
                handle: Some(handle),
            }
        }

        fn push(&self, json: &str) {
            self.cmd_tx.send(MockCmd::Push(json.to_string())).unwrap();
        }

        fn stop(mut self) {
            let _ = self.cmd_tx.send(MockCmd::Quit);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    impl Drop for MockKWin {
        fn drop(&mut self) {
            let _ = self.cmd_tx.send(MockCmd::Quit);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn wait_change(backend: &mut KWin) -> BackendChange {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let c = backend.on_readable();
            if c != BackendChange::None {
                return c;
            }
            thread::sleep(Duration::from_millis(5));
        }
        BackendChange::None
    }

    #[test]
    fn kwin_full_lifecycle_spoof_rejection_vanish_and_cleanup() {
        let bus = PrivateBus::start();
        let runtime = bus.dir.join("runtime");
        fs::create_dir_all(&runtime).unwrap();
        let runtime_str = runtime.to_str().unwrap();

        // Without KWin on the bus, connect returns Ok(None).
        assert!(KWin::connect_on_address(runtime_str, &bus.address)
            .unwrap()
            .is_none());

        // Start mock KWin.
        let mock = MockKWin::start(&bus.address, r#"[["a", 100, true], ["b", 200, false]]"#);
        let mut kw = KWin::connect_on_address(runtime_str, &bus.address)
            .unwrap()
            .expect("KWin should connect");
        assert_eq!(kw.name(), "kwin");
        assert!(kw.raw_fd().is_some());

        // Wait for initial snapshot (may already be loaded during connect or arrive right after).
        if kw.snapshot().unwrap().is_none() {
            assert_eq!(wait_change(&mut kw), BackendChange::Rescan);
        }
        let snap = kw.snapshot().unwrap().expect("initial snapshot");
        assert_eq!(snap.window_pids, HashSet::from([100, 200]));
        assert_eq!(snap.visible_pids, HashSet::from([100]));
        assert_eq!(snap.visible_ids, HashSet::from(["a".to_string()]));

        // Spoofed sender calls Update: must receive an empty MethodReturn (no timeout) AND be ignored!
        let target_unique = kw.bus.as_ref().unwrap().unique_name().to_string();
        let spoofer_addr = bus.address.clone();
        let spoofer = thread::spawn(move || {
            let mut attacker = DbusConn::connect_address(&spoofer_addr).unwrap();
            let mut enc = DbusEncoder::new();
            enc.write_string(r#"[["b", 200, true]]"#);
            attacker
                .call_blocking(
                    &target_unique,
                    PATH,
                    INTERFACE,
                    "Update",
                    "s",
                    enc.as_bytes(),
                    Duration::from_secs(2),
                )
                .expect("spoofed Update must still receive empty reply");
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !spoofer.is_finished() && Instant::now() < deadline {
            assert_eq!(kw.on_readable(), BackendChange::None);
            thread::sleep(Duration::from_millis(5));
        }
        spoofer.join().unwrap();
        // Snapshot unchanged!
        assert_eq!(kw.snapshot().unwrap().unwrap().visible_pids, HashSet::from([100]));

        // Real KWin updates visibility (same window IDs -> Refresh, not Rescan).
        mock.push(r#"[["a", 100, false], ["b", 200, true]]"#);
        assert_eq!(wait_change(&mut kw), BackendChange::Refresh);
        assert_eq!(kw.snapshot().unwrap().unwrap().visible_pids, HashSet::from([200]));

        // Real KWin opens a new window (different window IDs -> Rescan).
        mock.push(r#"[["a", 100, false], ["b", 200, true], ["c", 300, true]]"#);
        assert_eq!(wait_change(&mut kw), BackendChange::Rescan);
        assert_eq!(
            kw.snapshot().unwrap().unwrap().window_pids,
            HashSet::from([100, 200, 300])
        );

        // Close unloads script and removes the temporary file.
        kw.close();
        assert!(kw.raw_fd().is_none());
        assert!(leftover_scripts(runtime_str).is_empty());

        let ev1 = mock.event_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let ev2 = mock.event_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let ev3 = mock.event_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(ev1.starts_with("loadScript aurora-focus-"));
        assert_eq!(ev2, "start");
        assert!(ev3.starts_with("unloadScript aurora-focus-"));

        // Reconnect, then simulate crash recovery via clean_up_on_address.
        let mut kw2 = KWin::connect_on_address(runtime_str, &bus.address)
            .unwrap()
            .expect("KWin reconnect");
        let leaked_path = kw2.script.take().unwrap(); // simulate SIGKILL leaving file behind
        let leaked_name = script_name(&leaked_path);
        drop(kw2);
        assert!(leaked_path.exists());

        KWin::clean_up_on_address(runtime_str, &bus.address);
        assert!(!leaked_path.exists());
        let mut saw_unload = false;
        while let Ok(ev) = mock.event_rx.recv_timeout(Duration::from_millis(200)) {
            if ev == format!("unloadScript {leaked_name}") {
                saw_unload = true;
                break;
            }
        }
        assert!(saw_unload, "clean_up must unload leftover script");

        // Reconnect and kill KWin -> NameOwnerChanged vanish -> BackendChange::Lost.
        let mut kw3 = KWin::connect_on_address(runtime_str, &bus.address)
            .unwrap()
            .expect("KWin reconnect 2");
        mock.stop();
        assert_eq!(wait_change(&mut kw3), BackendChange::Lost);
        assert!(kw3.raw_fd().is_none());
    }

    #[test]
    fn kwin_load_script_failure_cleans_up_temp_file() {
        let bus = PrivateBus::start();
        let runtime = bus.dir.join("runtime");
        fs::create_dir_all(&runtime).unwrap();
        let runtime_str = runtime.to_str().unwrap();

        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let addr = bus.address.clone();
        let handle = thread::spawn(move || {
            let mut conn = DbusConn::connect_address(&addr).unwrap();
            assert_eq!(conn.request_name(KWIN, 0).unwrap(), 1);
            ready_tx.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if done_rx.try_recv().is_ok() {
                    break;
                }
                for msg in conn.drain_incoming().unwrap_or_default() {
                    if msg.msg_type == MessageType::MethodCall
                        && msg.member.as_deref() == Some("loadScript")
                    {
                        let mut enc = DbusEncoder::new();
                        enc.write_i32(-1);
                        let _ = conn.send_reply(
                            msg.serial,
                            msg.sender.as_deref(),
                            "i",
                            enc.as_bytes(),
                        );
                    } else if msg.msg_type == MessageType::MethodCall
                        && msg.member.as_deref() == Some("unloadScript")
                    {
                        let mut enc = DbusEncoder::new();
                        enc.write_bool(false);
                        let _ = conn.send_reply(
                            msg.serial,
                            msg.sender.as_deref(),
                            "b",
                            enc.as_bytes(),
                        );
                    }
                }
                thread::sleep(Duration::from_millis(5));
            }
        });
        ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();

        let err = KWin::connect_on_address(runtime_str, &bus.address)
            .err()
            .expect("loadScript returning -1 must error");
        assert!(err.contains("did not load the script"), "{err}");
        assert!(
            leftover_scripts(runtime_str).is_empty(),
            "temp script file must be removed on loadScript failure"
        );

        let _ = done_tx.send(());
        let _ = handle.join();
    }
}
