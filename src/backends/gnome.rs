//! GNOME Shell compositor backend (via the `aurora-focus` GNOME Shell extension).
//!
//! Subscribes to `Changed(s)` signals and `NameOwnerChanged` for both the extension
//! and `org.gnome.Shell`, fetches initial state via `Get()` whenever the extension
//! appears, clears its snapshot when the extension disappears, and falls back to X11
//! if the extension is not enabled in an X11 session.

use std::collections::HashSet;
use std::os::fd::RawFd;

use crate::backend_api::{Backend, BackendChange, Snapshot, log, make_snapshot};
use crate::dbus::{
    DBUS_DEST, DBUS_IFACE, DEFAULT_TIMEOUT, DbusConn, DbusMessage, MessageType,
    match_rule_name_owner_changed,
};

pub const SHELL: &str = "org.gnome.Shell";
pub const EXTENSION: &str = "io.github.axxzywastaken.AuroraFocus.GnomeShell";
pub const PATH: &str = "/io/github/axxzywastaken/AuroraFocus";
pub const INTERFACE: &str = "io.github.axxzywastaken.AuroraFocus.GnomeShell";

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

fn match_rule_changed() -> String {
    format!(
        "type='signal',sender='{EXTENSION}',interface='{INTERFACE}',member='Changed',path='{PATH}'"
    )
}

/// GNOME Shell D-Bus push backend.
pub struct Gnome {
    bus: Option<DbusConn>,
    shell_owner: String,
    match_rules: Vec<String>,
    ids: Option<WindowKeySet>,
    snap: Option<Snapshot>,
}

impl Gnome {
    /// Connect to GNOME Shell via the session bus.
    ///
    /// Returns `Ok(None)` if `org.gnome.Shell` is not running, or if the extension is
    /// not enabled under an X11 session (`XDG_SESSION_TYPE == "x11"`).
    pub fn connect_new(_runtime_dir: &str) -> Result<Option<Self>, String> {
        let bus = DbusConn::connect_session().map_err(|e| format!("no session bus ({e})"))?;
        let session_type = std::env::var("XDG_SESSION_TYPE").ok();
        Self::connect_with_bus(bus, session_type.as_deref())
    }

    /// Connect against an explicit D-Bus address and session type (primarily for tests).
    pub fn connect_on_address(
        _runtime_dir: &str,
        bus_address: &str,
        session_type: Option<&str>,
    ) -> Result<Option<Self>, String> {
        let bus = DbusConn::connect_address(bus_address)
            .map_err(|e| format!("no session bus ({e})"))?;
        Self::connect_with_bus(bus, session_type)
    }

    fn connect_with_bus(
        mut bus: DbusConn,
        session_type: Option<&str>,
    ) -> Result<Option<Self>, String> {
        let Some(shell_owner) = bus.get_name_owner(SHELL).map_err(|e| e.to_string())? else {
            return Ok(None);
        };

        let ext_present = bus
            .get_name_owner(EXTENSION)
            .map_err(|e| e.to_string())?
            .is_some();
        if !ext_present {
            if session_type == Some("x11") {
                return Ok(None); // let the X11 backend handle it
            }
            log("gnome: the aurora-focus extension is not enabled; waiting for it");
        }

        let rules = vec![
            match_rule_changed(),
            match_rule_name_owner_changed(EXTENSION),
            match_rule_name_owner_changed(SHELL),
        ];
        let mut added: Vec<String> = Vec::with_capacity(rules.len());
        for rule in rules {
            if let Err(e) = bus.add_match(&rule) {
                for r in &added {
                    let _ = bus.remove_match(r);
                }
                return Err(e.to_string());
            }
            added.push(rule);
        }

        // Re-check extension ownership after subscribing so we never miss an enable race.
        let ext_now = bus
            .get_name_owner(EXTENSION)
            .map_err(|e| e.to_string())?
            .is_some();

        let mut backend = Self {
            bus: Some(bus),
            shell_owner,
            match_rules: added,
            ids: None,
            snap: None,
        };

        if ext_now {
            backend.fetch_extension();
        }

        // Drain any signals buffered during AddMatch/Get so nothing is stranded before epoll_wait.
        if backend.on_readable() == BackendChange::Lost {
            return Ok(None);
        }

        Ok(Some(backend))
    }

    fn fetch_extension(&mut self) -> BackendChange {
        let result = match self.bus.as_mut() {
            Some(bus) => bus
                .call_blocking(EXTENSION, PATH, INTERFACE, "Get", "", &[], DEFAULT_TIMEOUT)
                .and_then(|msg| msg.decode_string()),
            None => return BackendChange::Lost,
        };
        match result {
            Ok(payload) => self.received(Some(&payload)),
            Err(e) => {
                log(&format!("gnome: {e}"));
                self.received(None)
            }
        }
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
                    log(&format!("gnome: bad payload ({e})"));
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
        if msg.msg_type != MessageType::Signal {
            return BackendChange::None;
        }
        if msg.interface.as_deref() == Some(INTERFACE)
            && msg.member.as_deref() == Some("Changed")
            && msg.path.as_deref() == Some(PATH)
        {
            match msg.decode_string() {
                Ok(payload) => return self.received(Some(&payload)),
                Err(e) => {
                    log(&format!("gnome: bad Changed signal ({e})"));
                    return BackendChange::None;
                }
            }
        }

        if msg.sender.as_deref() == Some(DBUS_DEST)
            && msg.interface.as_deref() == Some(DBUS_IFACE)
            && msg.member.as_deref() == Some("NameOwnerChanged")
            && let Ok((name, old_owner, new_owner)) = msg.decode_name_owner_changed()
        {
            if name == SHELL {
                if new_owner.is_empty()
                    || old_owner == self.shell_owner
                    || new_owner != self.shell_owner
                {
                    self.close();
                    return BackendChange::Lost;
                }
            } else if name == EXTENSION {
                if new_owner.is_empty() {
                    return self.received(None);
                }
                return self.fetch_extension();
            }
        }

        BackendChange::None
    }
}

impl Backend for Gnome {
    fn name(&self) -> &'static str {
        "gnome"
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
        if let Some(bus) = self.bus.as_mut() {
            for rule in self.match_rules.drain(..) {
                let _ = bus.remove_match(&rule);
            }
        } else {
            self.match_rules.clear();
        }
        self.bus = None;
    }
}

impl Drop for Gnome {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus::DbusEncoder;
    use crate::dbus::test_util::PrivateBus;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    enum MockGnomeCmd {
        SetWindows(String),
        Enable,
        Disable,
        Quit,
    }

    struct MockGnome {
        cmd_tx: mpsc::Sender<MockGnomeCmd>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl MockGnome {
        fn start(address: &str, initial_windows: &str, start_enabled: bool) -> Self {
            let (cmd_tx, cmd_rx) = mpsc::channel();
            let (ready_tx, ready_rx) = mpsc::channel();
            let addr = address.to_string();
            let mut windows = initial_windows.to_string();

            let handle = thread::spawn(move || {
                let mut bus = DbusConn::connect_address(&addr).unwrap();
                if start_enabled {
                    assert_eq!(bus.request_name(EXTENSION, 0).unwrap(), 1);
                }
                assert_eq!(bus.request_name(SHELL, 0).unwrap(), 1);
                ready_tx.send(()).unwrap();

                loop {
                    if let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            MockGnomeCmd::SetWindows(json) => {
                                windows = json;
                                let mut enc = DbusEncoder::new();
                                enc.write_string(&windows);
                                let _ = bus.send_signal(
                                    PATH,
                                    INTERFACE,
                                    "Changed",
                                    "s",
                                    enc.as_bytes(),
                                );
                            }
                            MockGnomeCmd::Enable => {
                                let _ = bus.request_name(EXTENSION, 0);
                            }
                            MockGnomeCmd::Disable => {
                                let _ = bus.release_name(EXTENSION);
                            }
                            MockGnomeCmd::Quit => break,
                        }
                    }

                    let msgs = match bus.drain_incoming() {
                        Ok(m) => m,
                        Err(_) => break,
                    };
                    for msg in msgs {
                        if msg.msg_type == MessageType::MethodCall
                            && msg.path.as_deref() == Some(PATH)
                            && msg.member.as_deref() == Some("Get")
                        {
                            let mut enc = DbusEncoder::new();
                            enc.write_string(&windows);
                            let _ = bus.send_reply(
                                msg.serial,
                                msg.sender.as_deref(),
                                "s",
                                enc.as_bytes(),
                            );
                        }
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            });

            ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            Self {
                cmd_tx,
                handle: Some(handle),
            }
        }

        fn send(&self, cmd: MockGnomeCmd) {
            self.cmd_tx.send(cmd).unwrap();
        }

        fn stop(mut self) {
            let _ = self.cmd_tx.send(MockGnomeCmd::Quit);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    impl Drop for MockGnome {
        fn drop(&mut self) {
            let _ = self.cmd_tx.send(MockGnomeCmd::Quit);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn wait_change(backend: &mut Gnome) -> BackendChange {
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
    fn gnome_full_lifecycle_extension_toggle_and_shell_vanish() {
        let bus = PrivateBus::start();

        // Without GNOME Shell on the bus, returns Ok(None).
        assert!(Gnome::connect_on_address("/tmp", &bus.address, Some("wayland"))
            .unwrap()
            .is_none());

        let mock = MockGnome::start(&bus.address, r#"[[1, 100, true], [2, 200, false]]"#, true);

        let mut g = Gnome::connect_on_address("/tmp", &bus.address, Some("wayland"))
            .unwrap()
            .expect("Gnome should connect");
        assert_eq!(g.name(), "gnome");
        assert!(g.raw_fd().is_some());

        // Initial Get() already populated snapshot during connect.
        let snap = g.snapshot().unwrap().expect("initial snapshot");
        assert_eq!(snap.window_pids, HashSet::from([100, 200]));
        assert_eq!(snap.visible_pids, HashSet::from([100]));
        assert_eq!(snap.visible_ids, HashSet::from(["1".to_string()]));

        // Changed signal with same window IDs -> Refresh.
        mock.send(MockGnomeCmd::SetWindows(
            r#"[[1, 100, false], [2, 200, true]]"#.to_string(),
        ));
        assert_eq!(wait_change(&mut g), BackendChange::Refresh);
        assert_eq!(g.snapshot().unwrap().unwrap().visible_pids, HashSet::from([200]));

        // Disable extension -> snapshot cleared + Rescan.
        mock.send(MockGnomeCmd::Disable);
        assert_eq!(wait_change(&mut g), BackendChange::Rescan);
        assert!(g.snapshot().unwrap().is_none());

        // Re-enable extension -> fetches via Get() + Rescan.
        mock.send(MockGnomeCmd::Enable);
        assert_eq!(wait_change(&mut g), BackendChange::Rescan);
        assert_eq!(g.snapshot().unwrap().unwrap().visible_pids, HashSet::from([200]));

        // GNOME Shell vanishes -> BackendChange::Lost + closed.
        mock.stop();
        assert_eq!(wait_change(&mut g), BackendChange::Lost);
        assert!(g.raw_fd().is_none());
    }

    #[test]
    fn gnome_extension_missing_x11_fallback_vs_wayland_wait() {
        let bus = PrivateBus::start();
        let mock = MockGnome::start(&bus.address, r#"[[1, 100, true], [2, 200, false]]"#, false);

        // Under X11 without extension, returns Ok(None) so X11 backend takes over.
        assert!(Gnome::connect_on_address("/tmp", &bus.address, Some("x11"))
            .unwrap()
            .is_none());

        // Under Wayland without extension, stays connected with None snapshot and waits for enable.
        let mut g = Gnome::connect_on_address("/tmp", &bus.address, Some("wayland"))
            .unwrap()
            .expect("Gnome should stay connected waiting for extension");
        assert!(g.snapshot().unwrap().is_none());

        // Enabling extension later triggers Get() and populates snapshot.
        mock.send(MockGnomeCmd::Enable);
        assert_eq!(wait_change(&mut g), BackendChange::Rescan);
        assert_eq!(g.snapshot().unwrap().unwrap().visible_pids, HashSet::from([100]));

        g.close();
        assert!(g.raw_fd().is_none());
    }
}
