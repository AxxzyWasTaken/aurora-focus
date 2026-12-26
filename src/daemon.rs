//! Single-threaded `epoll` event-loop daemon for `aurora-focus`.
//!
//! Coordinates power profile monitoring (system D-Bus `power-profiles-daemon` with
//! `inotify` `--platform-profile` fallback), compositor backend visibility events,
//! `pw-dump --monitor` audio stream tracking, and a deadline wheel driven through
//! `epoll_wait` timeouts (so `PR_SET_TIMERSLACK` coalesces 1 s ticks with zero
//! spurious wakeups while idle).

use std::fs;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::Duration;

use crate::audio::AudioGraph;
use crate::backend_api::{Backend, BackendChange, log};
use crate::backends;
use crate::controller::Controller;
use crate::dbus::{
    DBUS_DEST, DBUS_IFACE, DBUS_PROPS_IFACE, DbusConn, DbusMessage, MessageType, PPD_DEST,
    PPD_PATH, match_rule_name_owner_changed, match_rule_ppd_properties_changed,
};
use crate::enforcer::Enforcer;
use crate::epoll_loop::{
    DEFAULT_TIMERSLACK_NS, DeadlineWheel, EPOLLERR, EPOLLHUP, EPOLLIN, Epoll, EpollEvent,
    ProfileWatcher, SignalFd, set_timerslack_ns,
};
use crate::topology::{TICK_S, eas_blockers};

const TOKEN_SIGNAL: u64 = 1;
const TOKEN_DBUS: u64 = 3;
const TOKEN_PROFILE: u64 = 4;
const TOKEN_BACKEND: u64 = 5;
const TOKEN_PW: u64 = 6;

const PPD_GET_TIMEOUT_S: u64 = 5;
const PW_READ_CHUNK: usize = 65536;

/// Single-threaded event-loop daemon driving [`Controller`].
pub struct Daemon {
    ctl: Controller<Enforcer>,
    backend_choice: String,
    profile_glob: String,
    cpu_root: PathBuf,
    epoll: Epoll,
    signals: SignalFd,
    timers: DeadlineWheel,

    bus: Option<DbusConn>,
    bus_fd: Option<RawFd>,
    ppd_owner: Option<String>,
    ppd_get_serial: Option<u32>,
    ppd_profile: Option<String>,
    bus_backoff: u64,

    file_monitor: Option<ProfileWatcher>,
    file_monitor_fd: Option<RawFd>,

    backend: Option<Box<dyn Backend>>,
    backend_fd: Option<RawFd>,

    pw: Option<Child>,
    pw_stdout: Option<ChildStdout>,
    pw_fd: Option<RawFd>,
    pw_buf: Vec<u8>,
    graph: Option<AudioGraph>,

    pw_backoff: u64,
    backend_backoff: u64,

    running: bool,
    cleaned_up: bool,
    exit_code: i32,
}

impl Daemon {
    pub fn new(
        ctl: Controller<Enforcer>,
        backend_choice: impl Into<String>,
        profile_glob: impl Into<String>,
        cpu_root: impl Into<PathBuf>,
    ) -> io::Result<Self> {
        let epoll = Epoll::new()?;
        let signals = SignalFd::daemon_signals()?;
        let timers = DeadlineWheel::new();

        epoll.add(signals.raw_fd(), TOKEN_SIGNAL, EPOLLIN)?;

        Ok(Self {
            ctl,
            backend_choice: backend_choice.into(),
            profile_glob: profile_glob.into(),
            cpu_root: cpu_root.into(),
            epoll,
            signals,
            timers,
            bus: None,
            bus_fd: None,
            ppd_owner: None,
            ppd_get_serial: None,
            ppd_profile: None,
            bus_backoff: 2,
            file_monitor: None,
            file_monitor_fd: None,
            backend: None,
            backend_fd: None,
            pw: None,
            pw_stdout: None,
            pw_fd: None,
            pw_buf: Vec::new(),
            graph: None,
            pw_backoff: 2,
            backend_backoff: 1,
            running: true,
            cleaned_up: false,
            exit_code: 0,
        })
    }

    fn stop(&mut self, code: i32) {
        self.exit_code = code;
        self.running = false;
    }

    // --- power profile -------------------------------------------------------

    fn close_bus(&mut self) {
        if let Some(fd) = self.bus_fd.take() {
            let _ = self.epoll.del(fd);
        }
        self.bus = None;
        self.ppd_owner = None;
        self.ppd_get_serial = None;
        self.timers.cancel("ppd_get");
    }

    fn retry_bus(&mut self) {
        self.timers
            .schedule_once("bus", Duration::from_secs(self.bus_backoff));
        self.bus_backoff = (self.bus_backoff * 2).min(60);
    }

    fn stop_file_monitor(&mut self) {
        if let Some(fd) = self.file_monitor_fd.take() {
            let _ = self.epoll.del(fd);
        }
        self.file_monitor = None;
    }

    fn watch_profile(&mut self) {
        if self.bus.is_some() {
            return;
        }
        let mut bus = match DbusConn::connect_system() {
            Ok(b) => b,
            Err(e) => {
                if self.bus_backoff == 2 {
                    log(&format!("no system bus ({e}); using the platform profile"));
                }
                self.retry_bus();
                self.profile_changed();
                return;
            }
        };

        // Subscribe BEFORE querying current owner so a restart in between
        // cannot leave us with a stale owner.
        if let Err(e) = bus.add_match(&match_rule_ppd_properties_changed()) {
            if self.bus_backoff == 2 {
                log(&format!("no system bus ({e}); using the platform profile"));
            }
            self.retry_bus();
            self.profile_changed();
            return;
        }
        if let Err(e) = bus.add_match(&match_rule_name_owner_changed(PPD_DEST)) {
            if self.bus_backoff == 2 {
                log(&format!("no system bus ({e}); using the platform profile"));
            }
            self.retry_bus();
            self.profile_changed();
            return;
        }

        let owner = match bus.get_name_owner(PPD_DEST) {
            Ok(o) => o,
            Err(e) => {
                log(&format!("power-profiles-daemon: {e}"));
                self.retry_bus();
                self.set_ppd(None);
                return;
            }
        };

        let fd = bus.raw_fd();
        if let Err(e) = self.epoll.add(fd, TOKEN_DBUS, EPOLLIN | EPOLLHUP | EPOLLERR) {
            log(&format!("no system bus ({e}); using the platform profile"));
            self.retry_bus();
            self.profile_changed();
            return;
        }

        self.bus_backoff = 2;
        self.timers.cancel("bus");
        self.bus_fd = Some(fd);
        self.bus = Some(bus);
        self.ppd_owner = owner;

        if self.ppd_owner.is_some() {
            self.fetch_ppd();
        } else {
            self.set_ppd(None);
        }
    }

    fn fetch_ppd(&mut self) {
        let res = match self.bus.as_mut() {
            Some(bus) => bus.send_get_ppd_active_profile_async(),
            None => return,
        };
        match res {
            Ok(serial) => {
                self.ppd_get_serial = Some(serial);
                self.timers.cancel("ppd_get");
                self.timers
                    .schedule_once("ppd_get", Duration::from_secs(PPD_GET_TIMEOUT_S));
            }
            Err(e) => {
                log(&format!("power-profiles-daemon: {e}"));
                self.set_ppd(None);
            }
        }
    }

    fn on_dbus_readable(&mut self) {
        loop {
            if !self.running {
                return;
            }
            let msgs = match self.bus.as_mut() {
                Some(bus) => match bus.drain_incoming() {
                    Ok(m) => m,
                    Err(e) => {
                        log(&format!(
                            "system bus lost ({e}); using the platform profile"
                        ));
                        self.close_bus();
                        self.retry_bus();
                        self.set_ppd(None);
                        return;
                    }
                },
                None => return,
            };

            if msgs.is_empty() {
                break;
            }

            for msg in msgs {
                if !self.running {
                    return;
                }
                self.handle_dbus_message(msg);
            }

            let keep_going = self
                .bus
                .as_ref()
                .is_some_and(|b| b.has_pending() || b.is_eof());
            if !keep_going {
                break;
            }
        }
    }

    fn handle_dbus_message(&mut self, msg: DbusMessage) {
        match msg.msg_type {
            MessageType::MethodReturn => {
                if self.ppd_get_serial.is_some() && msg.reply_serial == self.ppd_get_serial {
                    self.ppd_get_serial = None;
                    self.timers.cancel("ppd_get");
                    match msg.decode_variant_string() {
                        Ok(profile) => self.set_ppd(Some(profile)),
                        Err(e) => {
                            log(&format!("power-profiles-daemon: {e}"));
                            self.set_ppd(None);
                        }
                    }
                }
            }
            MessageType::Error => {
                if self.ppd_get_serial.is_some() && msg.reply_serial == self.ppd_get_serial {
                    self.ppd_get_serial = None;
                    self.timers.cancel("ppd_get");
                    let detail = msg.decode_error_message();
                    let label = if detail.is_empty() {
                        msg.error_name.as_deref().unwrap_or("D-Bus error")
                    } else {
                        detail.as_str()
                    };
                    log(&format!("power-profiles-daemon: {label}"));
                    self.set_ppd(None);
                }
            }
            MessageType::Signal => {
                if msg.sender.as_deref() == Some(DBUS_DEST)
                    && msg.interface.as_deref() == Some(DBUS_IFACE)
                    && msg.member.as_deref() == Some("NameOwnerChanged")
                    && let Ok((name, _old_owner, new_owner)) = msg.decode_name_owner_changed()
                    && name == PPD_DEST
                {
                    if new_owner.is_empty() {
                        self.ppd_owner = None;
                        self.ppd_get_serial = None;
                        self.timers.cancel("ppd_get");
                        self.set_ppd(None);
                    } else {
                        self.ppd_owner = Some(new_owner);
                        self.fetch_ppd();
                    }
                    return;
                }

                // Authenticate sender against the verified PPD unique bus name so
                // unprivileged local peers cannot spoof unicast PropertiesChanged signals.
                if msg.interface.as_deref() == Some(DBUS_PROPS_IFACE)
                    && msg.member.as_deref() == Some("PropertiesChanged")
                    && msg.path.as_deref() == Some(PPD_PATH)
                    && self.ppd_owner.is_some()
                    && msg.sender.as_deref() == self.ppd_owner.as_deref()
                    && let Ok(Some(value)) = msg.decode_active_profile_changed()
                {
                    // Cancel any in-flight Get so an older error/timeout cannot overwrite this.
                    self.ppd_get_serial = None;
                    self.timers.cancel("ppd_get");
                    self.set_ppd(Some(value));
                }
            }
            MessageType::MethodCall => {}
        }
    }

    fn set_ppd(&mut self, profile: Option<String>) {
        self.ppd_profile = profile;
        self.profile_changed();
    }

    fn platform_profile(&mut self) -> Option<String> {
        let paths = glob_paths(&self.profile_glob);
        let first = paths.first()?;
        if self
            .file_monitor
            .as_ref()
            .is_some_and(|w| w.path() != first.as_path())
        {
            self.stop_file_monitor();
        }
        if self.file_monitor.is_none()
            && let Ok(watcher) = ProfileWatcher::new(first)
        {
            let fd = watcher.raw_fd();
            if self
                .epoll
                .add(fd, TOKEN_PROFILE, EPOLLIN | EPOLLHUP | EPOLLERR)
                .is_ok()
            {
                self.file_monitor_fd = Some(fd);
                self.file_monitor = Some(watcher);
            }
        }
        fs::read_to_string(first).ok()
    }

    fn on_profile_readable(&mut self) {
        let changed = match self.file_monitor.as_mut() {
            Some(watcher) => match watcher.drain() {
                Ok(c) => c,
                Err(_) => {
                    self.stop_file_monitor();
                    true
                }
            },
            None => false,
        };
        if changed {
            self.profile_changed();
        }
    }

    fn profile_changed(&mut self) {
        let name = if let Some(ppd) = self.ppd_profile.clone() {
            self.stop_file_monitor();
            Some(ppd)
        } else {
            self.platform_profile()
        };

        if self.ctl.set_profile(name.as_deref()) {
            log(&format!("profile {}", self.ctl.profile()));
            if self.ctl.enforcing() {
                let bad = eas_blockers(&self.cpu_root);
                if !bad.is_empty() {
                    log(&format!(
                        "governor {} keeps energy-aware scheduling off: \
                         caps are set but will not move work to the E cores",
                        bad.join(", ")
                    ));
                }
            }
        }
        self.sync();
    }

    // --- windows -------------------------------------------------------------

    fn open_backend(&mut self) {
        if self.backend.is_some() || !self.ctl.enforcing() {
            return;
        }
        let runtime_dir = self.ctl.runtime_dir().to_string_lossy().into_owned();
        let (backend, reasons) = backends::connect(&self.backend_choice, &runtime_dir);
        let Some(mut b) = backend else {
            if self.backend_backoff == 1 {
                let mut msg =
                    String::from("no supported compositor found; nothing is touched");
                for r in reasons {
                    msg.push_str("\n  ");
                    msg.push_str(&r);
                }
                log(&msg);
            }
            self.retry_backend();
            return;
        };

        let name = b.name();
        if let Some(fd) = b.raw_fd()
            && let Err(e) = self
                .epoll
                .add(fd, TOKEN_BACKEND, EPOLLIN | EPOLLHUP | EPOLLERR)
        {
            log(&format!("{name}: epoll add failed: {e}"));
            b.close();
            self.retry_backend();
            return;
        }
        self.backend_fd = b.raw_fd();
        log(&format!("backend {name}"));
        self.ctl.set_backend(Some(name.to_string()));
        self.backend = Some(b);
        self.refresh(true);
    }

    fn retry_backend(&mut self) {
        self.timers
            .schedule_once("backend", Duration::from_secs(self.backend_backoff));
        self.backend_backoff = (self.backend_backoff * 2).min(30);
    }

    fn close_backend(&mut self) {
        let old_fd = self.backend_fd.take();
        if let Some(mut b) = self.backend.take() {
            if let Some(fd) = old_fd
                && b.raw_fd() == Some(fd)
            {
                let _ = self.epoll.del(fd);
            }
            b.close();
            self.ctl.set_backend(None);
        }
    }

    fn on_backend_lost(&mut self) {
        if let Some(b) = &self.backend {
            log(&format!("{} went away", b.name()));
        }
        self.close_backend();
        self.ctl.release();
        self.retry_backend();
        self.sync();
    }

    fn on_backend_readable(&mut self) {
        let change = match self.backend.as_mut() {
            Some(b) => b.on_readable(),
            None => return,
        };
        match change {
            BackendChange::Lost => self.on_backend_lost(),
            BackendChange::Rescan => self.refresh(true),
            BackendChange::Refresh => self.refresh(false),
            BackendChange::None => {}
        }
    }

    fn refresh(&mut self, rescan: bool) {
        if self.backend.is_none() || !self.ctl.enforcing() {
            return;
        }
        let name = self.backend.as_ref().unwrap().name();
        let snap = match self.backend.as_mut().unwrap().snapshot() {
            Ok(s) => s,
            Err(e) if e.starts_with("fatal: ") => {
                log(&format!("{name} internal error: {e}"));
                self.stop(1);
                return;
            }
            Err(e) => {
                log(&format!("{name} query failed: {e}"));
                self.timers.schedule_once("query", Duration::from_secs(1));
                None
            }
        };

        if let Some(snap) = snap {
            self.backend_backoff = 1;
            self.ctl.set_snapshot(snap, rescan);
        } else {
            // Not knowing what is on screen means nothing may stay capped.
            self.ctl.release();
        }
        self.sync();
    }

    // --- audio ---------------------------------------------------------------

    fn start_audio(&mut self) {
        if self.pw.is_some() || self.timers.has_timer("pw") || !self.ctl.wants_audio() {
            return;
        }
        self.graph = Some(AudioGraph::new());
        let mut cmd = Command::new("pw-dump");
        cmd.args(["--monitor", "--no-colors"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Unblock termination signals inherited from our signalfd mask and ask
        // the kernel to terminate pw-dump if the daemon is ever SIGKILLed.
        unsafe {
            cmd.pre_exec(|| {
                let mut mask: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut mask);
                libc::sigaddset(&mut mask, libc::SIGTERM);
                libc::sigaddset(&mut mask, libc::SIGINT);
                libc::sigaddset(&mut mask, libc::SIGHUP);
                let _ = libc::pthread_sigmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut());
                let _ = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                log(&format!("pw-dump: {e}; hidden apps stay uncapped"));
                self.graph = None;
                self.audio_retry();
                return;
            }
        };

        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            self.graph = None;
            self.audio_retry();
            return;
        };

        let fd = stdout.as_raw_fd();
        if let Err(e) = set_nonblocking(fd)
            .and_then(|()| self.epoll.add(fd, TOKEN_PW, EPOLLIN | EPOLLHUP | EPOLLERR))
        {
            log(&format!("pw-dump: {e}; hidden apps stay uncapped"));
            drop(stdout);
            let _ = child.kill();
            let _ = child.wait();
            self.graph = None;
            self.audio_retry();
            return;
        }

        if self.pw_buf.is_empty() {
            self.pw_buf.resize(PW_READ_CHUNK, 0);
        }
        self.pw = Some(child);
        self.pw_stdout = Some(stdout);
        self.pw_fd = Some(fd);
    }

    fn stop_audio(&mut self) {
        if let Some(fd) = self.pw_fd.take() {
            let _ = self.epoll.del(fd);
        }
        if let Some(mut child) = self.pw.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.pw_stdout = None;
        self.graph = None;
        self.ctl.set_audio(None);
    }

    fn audio_retry(&mut self) {
        self.timers
            .schedule_once("pw", Duration::from_secs(self.pw_backoff));
        self.pw_backoff = (self.pw_backoff * 2).min(60);
    }

    fn on_audio_readable(&mut self) {
        let mut updated = false;
        let mut err_msg: Option<String> = None;

        if self.pw_buf.len() < PW_READ_CHUNK {
            self.pw_buf.resize(PW_READ_CHUNK, 0);
        }

        if let (Some(stdout), Some(graph)) = (self.pw_stdout.as_mut(), self.graph.as_mut()) {
            loop {
                match stdout.read(&mut self.pw_buf) {
                    Ok(0) => {
                        err_msg = Some("pw-dump exited".to_string());
                        break;
                    }
                    Ok(n) => match graph.feed(&self.pw_buf[..n]) {
                        Ok(u) => updated |= u,
                        Err(e) => {
                            err_msg = Some(e.to_string());
                            break;
                        }
                    },
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        err_msg = Some(e.to_string());
                        break;
                    }
                }
            }
        } else {
            return;
        }

        if let Some(reason) = err_msg {
            log(&format!(
                "audio state lost ({reason}); hidden apps stay uncapped until it is back"
            ));
            self.stop_audio();
            self.audio_retry();
            self.sync();
            return;
        }

        if updated {
            self.pw_backoff = 2;
            let active = self.graph.as_ref().unwrap().active();
            self.ctl.set_audio(Some(active));
            self.sync();
        }
    }

    // --- timers & sync -------------------------------------------------------

    fn fire_due_timers(&mut self) {
        let fired = self.timers.fire_due();

        if fired.tick && self.running {
            self.ctl.tick();
            self.sync();
        }

        for name in fired.oneshots {
            if !self.running {
                break;
            }
            match name.as_str() {
                "backend" => self.open_backend(),
                "pw" => self.start_audio(),
                "query" => self.refresh(true),
                "bus" => self.watch_profile(),
                "ppd_get" if self.ppd_get_serial.take().is_some() => {
                    log("power-profiles-daemon: timed out");
                    self.set_ppd(None);
                }
                _ => {}
            }
        }
    }

    fn sync(&mut self) {
        if self.ctl.enforcer_mut().take_fatal_error().is_some() {
            self.stop(1);
            return;
        }
        if !self.running {
            return;
        }
        if !self.ctl.enforcing() {
            self.close_backend();
            self.stop_audio();
            self.timers.cancel("backend");
            self.timers.cancel("pw");
            self.timers.cancel("query");
            self.backend_backoff = 1;
            self.pw_backoff = 2;
        } else {
            if self.backend.is_none() && !self.timers.has_timer("backend") {
                self.open_backend();
            }
            self.start_audio();
        }

        if self.ctl.enforcer_mut().take_fatal_error().is_some() {
            self.stop(1);
            return;
        }

        let desired_tick = if self.ctl.wants_tick() {
            Some(Duration::from_secs(TICK_S))
        } else {
            None
        };
        self.timers.set_tick(desired_tick);
    }

    // --- main loop -----------------------------------------------------------

    /// Run the daemon until a termination signal or fatal error, then clean up and return exit code.
    pub fn run(mut self) -> i32 {
        // Let the kernel fold the 1 s epoll_wait timeout into other wakeups.
        let _ = set_timerslack_ns(DEFAULT_TIMERSLACK_NS);

        let loop_result = panic::catch_unwind(AssertUnwindSafe(|| {
            self.watch_profile();
            let mut events: Vec<EpollEvent> = Vec::with_capacity(16);

            while self.running {
                // Drain any D-Bus messages buffered during blocking calls before sleeping.
                while self.running
                    && self
                        .bus
                        .as_ref()
                        .is_some_and(|b| b.has_pending() || b.is_eof())
                {
                    self.on_dbus_readable();
                }
                if !self.running {
                    break;
                }

                let timeout = self.timers.next_timeout();
                if let Err(e) = self.epoll.wait(&mut events, timeout) {
                    log(&format!("epoll_wait failed: {e}"));
                    self.stop(1);
                    break;
                }

                // Process termination signals at high priority before other fds or timers.
                if events.iter().any(|ev| ev.token == TOKEN_SIGNAL)
                    && let Ok(sigs) = self.signals.drain()
                    && !sigs.is_empty()
                {
                    self.stop(0);
                    break;
                }

                for ev in &events {
                    if !self.running {
                        break;
                    }
                    match ev.token {
                        TOKEN_SIGNAL => {}
                        TOKEN_DBUS => self.on_dbus_readable(),
                        TOKEN_PROFILE => self.on_profile_readable(),
                        TOKEN_BACKEND => self.on_backend_readable(),
                        TOKEN_PW => self.on_audio_readable(),
                        _ => {}
                    }
                }

                if self.running {
                    self.fire_due_timers();
                }
            }
        }));

        if let Err(payload) = loop_result {
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            log(&format!("internal error: {msg}"));
            self.exit_code = 1;
        }

        // Keep termination signals blocked through cleanup and process exit so a
        // second SIGTERM/SIGINT cannot turn a clean exit 0 into a signal kill.
        self.signals.keep_blocked_on_drop();
        self.cleanup();
        self.exit_code
    }

    fn cleanup(&mut self) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        // Release caps FIRST so nothing stays capped even if a backend or D-Bus
        // teardown blocks or panics, and so stop_audio()'s set_audio(None) sees
        // snap == None and cannot trigger another reconcile().
        let _ = panic::catch_unwind(AssertUnwindSafe(|| self.ctl.release()));
        let _ = panic::catch_unwind(AssertUnwindSafe(|| self.close_backend()));
        let _ = panic::catch_unwind(AssertUnwindSafe(|| self.stop_audio()));
        let _ = panic::catch_unwind(AssertUnwindSafe(|| self.stop_file_monitor()));
        let _ = panic::catch_unwind(AssertUnwindSafe(|| self.close_bus()));
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// --- minimal zero-dependency glob for --platform-profile ---------------------

fn has_glob_meta(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'*' | b'?' | b'['))
}

/// Match a single path segment against a shell glob pattern (`*`, `?`, `[...]`).
fn glob_match_segment(pat: &[u8], text: &[u8]) -> bool {
    // Leading '.' in filename is only matched by an explicit leading '.' in pattern.
    if text.first() == Some(&b'.') && pat.first() != Some(&b'.') {
        return false;
    }
    glob_match_inner(pat, text)
}

fn glob_match_inner(pat: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < text.len() {
        if pi < pat.len() && pat[pi] == b'*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if pi < pat.len() && pat[pi] == b'?' {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == b'[' {
            if let Some((matched, next_pi)) = match_char_class(pat, pi, text[ti]) {
                if matched {
                    pi = next_pi;
                    ti += 1;
                    continue;
                }
            } else if pat[pi] == text[ti] {
                pi += 1;
                ti += 1;
                continue;
            }
            if let Some(sp) = star_pi {
                star_ti += 1;
                ti = star_ti;
                pi = sp + 1;
            } else {
                return false;
            }
        } else if pi < pat.len() && pat[pi] == text[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }

    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

fn match_char_class(pat: &[u8], start: usize, ch: u8) -> Option<(bool, usize)> {
    let mut i = start + 1;
    if i >= pat.len() {
        return None;
    }
    let negate = pat[i] == b'!' || pat[i] == b'^';
    if negate {
        i += 1;
    }
    let mut matched = false;
    let first = i;
    while i < pat.len() {
        if pat[i] == b']' && i > first {
            return Some((if negate { !matched } else { matched }, i + 1));
        }
        if i + 2 < pat.len() && pat[i + 1] == b'-' && pat[i + 2] != b']' {
            if ch >= pat[i] && ch <= pat[i + 2] {
                matched = true;
            }
            i += 3;
        } else {
            if ch == pat[i] {
                matched = true;
            }
            i += 1;
        }
    }
    None
}

/// Expand a filesystem glob pattern (e.g. `/sys/class/platform-profile/*/profile`),
/// returning sorted matching paths.
pub fn glob_paths(pattern: &str) -> Vec<PathBuf> {
    if pattern.is_empty() {
        return Vec::new();
    }
    if !has_glob_meta(pattern) {
        let p = PathBuf::from(pattern);
        return if fs::symlink_metadata(&p).is_ok() {
            vec![p]
        } else {
            Vec::new()
        };
    }

    let is_abs = pattern.starts_with('/');
    let segments: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let mut current: Vec<PathBuf> = vec![if is_abs {
        PathBuf::from("/")
    } else {
        PathBuf::new()
    }];

    for seg in segments {
        let mut next = Vec::new();
        if has_glob_meta(seg) {
            for base in &current {
                let dir_to_read = if base.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    base.as_path()
                };
                let Ok(entries) = fs::read_dir(dir_to_read) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    if glob_match_segment(seg.as_bytes(), name.as_encoded_bytes()) {
                        next.push(base.join(name));
                    }
                }
            }
        } else {
            for base in &current {
                let cand = base.join(seg);
                if fs::symlink_metadata(&cand).is_ok() {
                    next.push(cand);
                }
            }
        }
        current = next;
        if current.is_empty() {
            break;
        }
    }

    current.sort();
    current
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cgroups::Cgroups;
    use crate::dbus::{DbusEncoder, Endian};
    use crate::procfs::Proc;
    use crate::topology::Topology;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_dir(tag: &str) -> PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!("af-daemon-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn glob_paths_exact_and_wildcard() {
        let root = tmp_dir("glob");
        let a = root.join("platform-profile-0");
        let b = root.join("platform-profile-1");
        let hidden = root.join(".hidden");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::create_dir_all(&hidden).unwrap();
        fs::write(a.join("profile"), "balanced\n").unwrap();
        fs::write(b.join("profile"), "low-power\n").unwrap();
        fs::write(hidden.join("profile"), "performance\n").unwrap();

        let exact = glob_paths(&a.join("profile").to_string_lossy());
        assert_eq!(exact, vec![a.join("profile")]);

        let missing = glob_paths(&root.join("nope/profile").to_string_lossy());
        assert!(missing.is_empty());

        let wild = glob_paths(&format!("{}/platform-profile-*/profile", root.display()));
        assert_eq!(wild, vec![a.join("profile"), b.join("profile")]);

        let star = glob_paths(&format!("{}/*/profile", root.display()));
        assert_eq!(star, vec![a.join("profile"), b.join("profile")]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn glob_segment_matching() {
        assert!(glob_match_segment(b"*", b"abc"));
        assert!(!glob_match_segment(b"*", b".dot"));
        assert!(glob_match_segment(b".*", b".dot"));
        assert!(glob_match_segment(b"cpu[0-9]", b"cpu3"));
        assert!(!glob_match_segment(b"cpu[0-9]", b"cpua"));
        assert!(glob_match_segment(b"a?c", b"abc"));
        assert!(!glob_match_segment(b"a?c", b"ac"));
    }

    #[test]
    fn spoofed_properties_changed_signal_is_rejected() {
        let root = tmp_dir("spoof");
        let cg_root = root.join("cg");
        let proc_root = root.join("proc");
        let cpu_root = root.join("cpu");
        let run_dir = root.join("run");
        fs::create_dir_all(&cg_root).unwrap();
        fs::create_dir_all(&proc_root).unwrap();
        fs::create_dir_all(&cpu_root).unwrap();
        fs::create_dir_all(&run_dir).unwrap();
        let cg = Cgroups::new(&cg_root, "/app.slice");
        let enf = Enforcer::new(cg.clone(), run_dir.join("state.json"));
        let topo = Topology {
            e_capacity: 383,
            p_capacity: 1024,
            cap: "35.06".to_string(),
        };
        let ctl = Controller::new(cg, Proc::new(&proc_root), enf, Some(topo), &run_dir);
        let mut daemon = Daemon::new(ctl, "hyprland", root.join("nope").to_string_lossy(), &cpu_root)
            .unwrap();
        daemon.ppd_owner = Some(":1.42".to_string());
        daemon.set_ppd(Some("balanced".to_string()));
        assert_eq!(daemon.ctl.profile(), "balanced");

        let build_sig = |sender: &str, iface: &str, profile: &str| {
            let mut enc = DbusEncoder::new();
            enc.write_string(iface);
            enc.write_array(8, |a| {
                a.write_struct(|s| {
                    s.write_string("ActiveProfile");
                    s.write_variant("s", |v| v.write_string(profile));
                });
            });
            enc.write_array(4, |_| {});
            DbusMessage {
                msg_type: MessageType::Signal,
                flags: 0,
                serial: 99,
                endian: Endian::Little,
                path: Some(PPD_PATH.to_string()),
                interface: Some(DBUS_PROPS_IFACE.to_string()),
                member: Some("PropertiesChanged".to_string()),
                error_name: None,
                reply_serial: None,
                destination: None,
                sender: Some(sender.to_string()),
                signature: "sa{sv}as".to_string(),
                body: enc.into_bytes(),
            }
        };

        // 1. Wrong sender (unicast spoof from another peer) -> ignored
        daemon.handle_dbus_message(build_sig(":1.999", PPD_DEST, "power-saver"));
        assert_eq!(daemon.ctl.profile(), "balanced");

        // 2. Wrong interface name in body -> ignored
        daemon.handle_dbus_message(build_sig(":1.42", "org.evil.Fake", "power-saver"));
        assert_eq!(daemon.ctl.profile(), "balanced");

        // 3. Empty profile value -> ignored
        daemon.handle_dbus_message(build_sig(":1.42", PPD_DEST, ""));
        assert_eq!(daemon.ctl.profile(), "balanced");

        // 4. Legitimate sender + interface + value -> accepted
        daemon.handle_dbus_message(build_sig(":1.42", PPD_DEST, "power-saver"));
        assert_eq!(daemon.ctl.profile(), "power-saver");

        let _ = fs::remove_dir_all(&root);
    }
}
