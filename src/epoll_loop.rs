//! Single-threaded Linux `epoll`, `signalfd`, `inotify`, and `timerfd` primitives.
//!
//! Designed for zero polling and zero idle wakeups: when no timers are armed and no
//! fds are active, `Epoll::wait(..., None)` sleeps indefinitely in the kernel.

use std::collections::HashMap;
use std::ffi::{CStr, CString, OsStr};
use std::fs;
use std::io;
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{Duration, Instant};

pub const EPOLLIN: u32 = libc::EPOLLIN as u32;
pub const EPOLLOUT: u32 = libc::EPOLLOUT as u32;
pub const EPOLLHUP: u32 = libc::EPOLLHUP as u32;
pub const EPOLLERR: u32 = libc::EPOLLERR as u32;
pub const EPOLLRDHUP: u32 = libc::EPOLLRDHUP as u32;

/// Default daemon timer slack (100 ms), allowing the kernel to coalesce 1 s ticks.
pub const DEFAULT_TIMERSLACK_NS: u64 = 100_000_000;

/// Event returned by [`Epoll::wait`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpollEvent {
    pub token: u64,
    pub events: u32,
}

/// RAII wrapper around a Linux `epoll` instance (`EPOLL_CLOEXEC`).
pub struct Epoll {
    fd: OwnedFd,
}

impl Epoll {
    pub fn new() -> io::Result<Self> {
        let raw = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub fn add(&self, fd: RawFd, token: u64, events: u32) -> io::Result<()> {
        let mut ev = libc::epoll_event {
            events,
            u64: token,
        };
        let rc = unsafe { libc::epoll_ctl(self.raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut ev) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn modify(&self, fd: RawFd, token: u64, events: u32) -> io::Result<()> {
        let mut ev = libc::epoll_event {
            events,
            u64: token,
        };
        let rc = unsafe { libc::epoll_ctl(self.raw_fd(), libc::EPOLL_CTL_MOD, fd, &mut ev) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn del(&self, fd: RawFd) -> io::Result<()> {
        let rc = unsafe {
            libc::epoll_ctl(self.raw_fd(), libc::EPOLL_CTL_DEL, fd, ptr::null_mut())
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Wait for readiness events, retrying transparently on `EINTR`.
    ///
    /// Pass `timeout: None` to sleep indefinitely with zero spurious wakeups.
    pub fn wait(&self, out: &mut Vec<EpollEvent>, timeout: Option<Duration>) -> io::Result<usize> {
        out.clear();
        let mut raw_events = [libc::epoll_event { events: 0, u64: 0 }; 32];
        let deadline = timeout.map(|d| Instant::now() + d);

        loop {
            let timeout_ms: i32 = match (timeout, deadline) {
                (None, _) => -1,
                (Some(d), _) if d.is_zero() => 0,
                (Some(_), Some(dl)) => {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        0
                    } else {
                        // Round up to whole ms so we never wake sub-ms early and spin.
                        rem.as_nanos().div_ceil(1_000_000).clamp(1, i32::MAX as u128) as i32
                    }
                }
                (Some(_), None) => -1,
            };

            let n = unsafe {
                libc::epoll_wait(
                    self.raw_fd(),
                    raw_events.as_mut_ptr(),
                    raw_events.len() as i32,
                    timeout_ms,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            let count = n as usize;
            for ev in &raw_events[..count] {
                out.push(EpollEvent {
                    token: ev.u64,
                    events: ev.events,
                });
            }
            return Ok(count);
        }
    }
}

// ---------------------------------------------------------------------------
// SignalFd
// ---------------------------------------------------------------------------

/// RAII wrapper around Linux `signalfd(2)` (`SFD_NONBLOCK | SFD_CLOEXEC`).
///
/// Blocks the specified signals on construction and restores any signals that
/// were not previously blocked when dropped.
pub struct SignalFd {
    fd: OwnedFd,
    unblock_on_drop: Vec<i32>,
}

impl SignalFd {
    /// Block `signals` on the current thread and receive them via a non-blocking `signalfd`.
    pub fn new(signals: &[i32]) -> io::Result<Self> {
        let mut mask: libc::sigset_t = unsafe { mem::zeroed() };
        let mut old_mask: libc::sigset_t = unsafe { mem::zeroed() };
        unsafe {
            libc::sigemptyset(&mut mask);
            for &sig in signals {
                if libc::sigaddset(&mut mask, sig) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            let rc = libc::pthread_sigmask(libc::SIG_BLOCK, &mask, &mut old_mask);
            if rc != 0 {
                return Err(io::Error::from_raw_os_error(rc));
            }
        }

        let mut unblock_on_drop = Vec::new();
        for &sig in signals {
            let was_blocked = unsafe { libc::sigismember(&old_mask, sig) } == 1;
            if !was_blocked {
                unblock_on_drop.push(sig);
            }
        }

        let raw = unsafe {
            libc::signalfd(-1, &mask, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC)
        };
        if raw < 0 {
            let err = io::Error::last_os_error();
            unblock_signals(&unblock_on_drop);
            return Err(err);
        }

        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
            unblock_on_drop,
        })
    }

    /// Standard daemon termination signals (`SIGTERM`, `SIGINT`, `SIGHUP`).
    pub fn daemon_signals() -> io::Result<Self> {
        Self::new(&[libc::SIGTERM, libc::SIGINT, libc::SIGHUP])
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Leave the masked signals blocked when dropped (used during daemon shutdown
    /// so a second signal cannot terminate cleanup/exit with a non-zero signal status).
    pub fn keep_blocked_on_drop(&mut self) {
        self.unblock_on_drop.clear();
    }

    /// Drain all pending signals without blocking.
    pub fn drain(&self) -> io::Result<Vec<i32>> {
        let mut out = Vec::new();
        let mut info: libc::signalfd_siginfo = unsafe { mem::zeroed() };
        let size = mem::size_of::<libc::signalfd_siginfo>();
        loop {
            let n = unsafe {
                libc::read(
                    self.raw_fd(),
                    (&mut info as *mut libc::signalfd_siginfo).cast::<libc::c_void>(),
                    size,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                return Err(err);
            }
            if n == 0 {
                break;
            }
            if n as usize == size {
                out.push(info.ssi_signo as i32);
            }
        }
        Ok(out)
    }
}

fn unblock_signals(signals: &[i32]) {
    if signals.is_empty() {
        return;
    }
    unsafe {
        let mut mask: libc::sigset_t = mem::zeroed();
        libc::sigemptyset(&mut mask);
        for &sig in signals {
            libc::sigaddset(&mut mask, sig);
        }
        let _ = libc::pthread_sigmask(libc::SIG_UNBLOCK, &mask, ptr::null_mut());
    }
}

impl Drop for SignalFd {
    fn drop(&mut self) {
        unblock_signals(&self.unblock_on_drop);
    }
}

// ---------------------------------------------------------------------------
// ProfileWatcher (inotify for --platform-profile)
// ---------------------------------------------------------------------------

const FILE_WATCH_MASK: u32 =
    libc::IN_MODIFY | libc::IN_CLOSE_WRITE | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF;
const DIR_WATCH_MASK: u32 =
    libc::IN_MODIFY | libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_CREATE;

/// Non-blocking `inotify` watcher for a `--platform-profile` file.
///
/// Watches both the target file (for direct/sysfs writes) and its parent directory
/// (for atomic renames or creation), ignoring unrelated files in the parent directory.
pub struct ProfileWatcher {
    fd: OwnedFd,
    path: PathBuf,
    file_name: Vec<u8>,
    file_wd: Option<i32>,
    dir_wd: Option<i32>,
}

impl ProfileWatcher {
    pub fn new(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file_name = path
            .file_name()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "platform profile path has no filename",
                )
            })?
            .as_bytes()
            .to_vec();

        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };

        let mut watcher = Self {
            fd,
            path,
            file_name,
            file_wd: None,
            dir_wd: None,
        };

        if let Some(parent) = watcher.path.parent() {
            let dir_path = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            if let Ok(wd) = add_inotify_watch(watcher.raw_fd(), dir_path, DIR_WATCH_MASK) {
                watcher.dir_wd = Some(wd);
            }
        }
        if let Ok(wd) = add_inotify_watch(watcher.raw_fd(), &watcher.path, FILE_WATCH_MASK) {
            watcher.file_wd = Some(wd);
        }

        if watcher.file_wd.is_none() && watcher.dir_wd.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("cannot watch {}", watcher.path.display()),
            ));
        }

        Ok(watcher)
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Drain all pending `inotify` events without blocking.
    ///
    /// Returns `Ok(true)` if the watched profile file was modified, created, or moved into place.
    pub fn drain(&mut self) -> io::Result<bool> {
        #[repr(C, align(8))]
        struct AlignedBuf([u8; 4096]);

        let mut buf = AlignedBuf([0u8; 4096]);
        let mut changed = false;
        let mut reattach_file = false;
        let hdr_size = mem::size_of::<libc::inotify_event>();

        loop {
            let n = unsafe {
                libc::read(
                    self.raw_fd(),
                    buf.0.as_mut_ptr().cast::<libc::c_void>(),
                    buf.0.len(),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                return Err(err);
            }
            if n == 0 {
                break;
            }
            let total = n as usize;
            let mut offset = 0;
            while offset + hdr_size <= total {
                let ev: libc::inotify_event = unsafe {
                    ptr::read_unaligned(buf.0.as_ptr().add(offset).cast::<libc::inotify_event>())
                };
                let name_len = ev.len as usize;
                let step = hdr_size.saturating_add(name_len);
                if offset + step > total {
                    break;
                }

                if Some(ev.wd) == self.file_wd {
                    if (ev.mask & libc::IN_IGNORED) != 0 {
                        self.file_wd = None;
                    }
                    if (ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF)) != 0 {
                        reattach_file = true;
                        changed = true;
                    }
                    if (ev.mask & (libc::IN_MODIFY | libc::IN_CLOSE_WRITE)) != 0 {
                        changed = true;
                    }
                } else if Some(ev.wd) == self.dir_wd {
                    if (ev.mask & libc::IN_IGNORED) != 0 {
                        self.dir_wd = None;
                        return Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            "watched directory removed",
                        ));
                    }
                    if name_len > 0 {
                        let name_bytes = &buf.0[offset + hdr_size..offset + step];
                        let actual_name = match CStr::from_bytes_until_nul(name_bytes) {
                            Ok(c) => c.to_bytes(),
                            Err(_) => name_bytes,
                        };
                        if actual_name == self.file_name.as_slice() {
                            changed = true;
                            if (ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO)) != 0 {
                                reattach_file = true;
                            }
                        }
                    }
                }

                offset += step;
            }
        }

        if reattach_file {
            if let Some(old_wd) = self.file_wd.take() {
                unsafe {
                    libc::inotify_rm_watch(self.raw_fd(), old_wd);
                }
            }
            if let Ok(wd) = add_inotify_watch(self.raw_fd(), &self.path, FILE_WATCH_MASK) {
                self.file_wd = Some(wd);
            }
        }

        Ok(changed)
    }
}

fn add_inotify_watch(inotify_fd: RawFd, path: &Path, mask: u32) -> io::Result<i32> {
    let os: &OsStr = path.as_os_str();
    let cpath = CString::new(os.as_bytes()).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "path contains interior NUL byte")
    })?;
    let wd = unsafe { libc::inotify_add_watch(inotify_fd, cpath.as_ptr(), mask) };
    if wd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(wd)
}

// ---------------------------------------------------------------------------
// TimerWheel (single timerfd for periodic tick + named one-shot retry timers)
// ---------------------------------------------------------------------------

/// Timers that fired during a single [`TimerWheel::on_readable`] call.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FiredTimers {
    /// True if the periodic `TICK_S` timer fired.
    pub tick: bool,
    /// Names of all one-shot retry timers whose deadlines elapsed (sorted).
    pub oneshots: Vec<String>,
}

/// Single-`timerfd` deadline wheel supporting a periodic tick and named one-shot retry timers.
///
/// When both the periodic tick is disabled and no one-shot timers are pending, the
/// underlying `timerfd` is completely disarmed (0 kernel wakeups).
pub struct TimerWheel {
    fd: OwnedFd,
    tick_interval: Option<Duration>,
    next_tick: Option<Instant>,
    oneshots: HashMap<String, Instant>,
}

impl TimerWheel {
    pub fn new() -> io::Result<Self> {
        let raw = unsafe {
            libc::timerfd_create(
                libc::CLOCK_MONOTONIC,
                libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
            tick_interval: None,
            next_tick: None,
            oneshots: HashMap::new(),
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Enable or disable the periodic tick timer.
    ///
    /// Calling `set_tick(Some(d))` when already enabled with the same interval `d`
    /// preserves the current tick deadline.
    pub fn set_tick(&mut self, interval: Option<Duration>) -> io::Result<()> {
        let normalized = interval.map(|d| d.max(Duration::from_millis(1)));
        if self.tick_interval == normalized {
            return Ok(());
        }
        self.tick_interval = normalized;
        self.next_tick = normalized.map(|d| Instant::now() + d);
        self.rearm()
    }

    /// True if the periodic tick timer is currently enabled.
    pub fn tick_active(&self) -> bool {
        self.tick_interval.is_some()
    }

    /// Schedule a named one-shot timer (e.g. `"backend"`, `"pw"`, `"query"`).
    ///
    /// No-op returning `Ok(false)` if a timer with the same `name` is already pending.
    pub fn schedule_once(&mut self, name: impl Into<String>, delay: Duration) -> io::Result<bool> {
        let name = name.into();
        if self.oneshots.contains_key(&name) {
            return Ok(false);
        }
        self.oneshots.insert(name, Instant::now() + delay);
        self.rearm()?;
        Ok(true)
    }

    /// True if a named one-shot timer is currently pending.
    pub fn has_timer(&self, name: &str) -> bool {
        self.oneshots.contains_key(name)
    }

    /// Cancel a single named one-shot timer. Returns `Ok(true)` if it was pending.
    pub fn cancel(&mut self, name: &str) -> io::Result<bool> {
        let removed = self.oneshots.remove(name).is_some();
        if removed {
            self.rearm()?;
        }
        Ok(removed)
    }

    /// Cancel all pending one-shot retry timers (e.g. when leaving enforcing mode).
    pub fn cancel_all_oneshot(&mut self) -> io::Result<()> {
        if !self.oneshots.is_empty() {
            self.oneshots.clear();
            self.rearm()?;
        }
        Ok(())
    }

    /// True if neither the periodic tick nor any one-shot timer is armed.
    pub fn is_idle(&self) -> bool {
        self.next_tick.is_none() && self.oneshots.is_empty()
    }

    /// Drain the `timerfd`, collect all due timers, and re-arm for the next earliest deadline.
    pub fn on_readable(&mut self) -> io::Result<FiredTimers> {
        // Consume expiration counter from timerfd.
        let mut expirations: u64 = 0;
        loop {
            let n = unsafe {
                libc::read(
                    self.raw_fd(),
                    (&mut expirations as *mut u64).cast::<libc::c_void>(),
                    mem::size_of::<u64>(),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                return Err(err);
            }
            break;
        }

        let now = Instant::now();
        let mut fired = FiredTimers::default();

        if let (Some(interval), Some(deadline)) = (self.tick_interval, self.next_tick)
            && deadline <= now
        {
            fired.tick = true;
            self.next_tick = Some(now + interval);
        }

        let mut due = Vec::new();
        self.oneshots.retain(|name, deadline| {
            if *deadline <= now {
                due.push(name.clone());
                false
            } else {
                true
            }
        });
        due.sort();
        fired.oneshots = due;

        self.rearm()?;
        Ok(fired)
    }

    fn rearm(&self) -> io::Result<()> {
        let earliest = self
            .next_tick
            .into_iter()
            .chain(self.oneshots.values().copied())
            .min();

        let it_value = match earliest {
            None => libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            Some(deadline) => {
                let rel = deadline.saturating_duration_since(Instant::now());
                if rel.is_zero() {
                    // 1 ns arms an immediate expiration without disarming ({0, 0} disarms).
                    libc::timespec {
                        tv_sec: 0,
                        tv_nsec: 1,
                    }
                } else {
                    libc::timespec {
                        tv_sec: rel.as_secs() as libc::time_t,
                        tv_nsec: rel.subsec_nanos() as libc::c_long,
                    }
                }
            }
        };

        let spec = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value,
        };
        let rc = unsafe { libc::timerfd_settime(self.raw_fd(), 0, &spec, ptr::null_mut()) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Timer slack helper
// ---------------------------------------------------------------------------

/// Pure in-process deadline wheel driven via [`Epoll::wait`] timeout.
///
/// Unlike `timerfd`, `epoll_wait` timeouts obey `PR_SET_TIMERSLACK` so the Linux
/// kernel coalesces periodic 1 s ticks with other system wakeups. When no tick or
/// one-shot timer is armed, [`next_timeout`](Self::next_timeout) returns `None`
/// (infinite sleep, zero wakeups).
#[derive(Debug, Default)]
pub struct DeadlineWheel {
    tick_interval: Option<Duration>,
    next_tick: Option<Instant>,
    oneshots: HashMap<String, Instant>,
}

impl DeadlineWheel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_tick(&mut self, interval: Option<Duration>) {
        let normalized = interval.map(|d| d.max(Duration::from_millis(1)));
        if self.tick_interval == normalized {
            return;
        }
        self.tick_interval = normalized;
        self.next_tick = normalized.map(|d| Instant::now() + d);
    }

    pub fn schedule_once(&mut self, name: impl Into<String>, delay: Duration) -> bool {
        let name = name.into();
        if self.oneshots.contains_key(&name) {
            return false;
        }
        self.oneshots.insert(name, Instant::now() + delay);
        true
    }

    pub fn has_timer(&self, name: &str) -> bool {
        self.oneshots.contains_key(name)
    }

    pub fn cancel(&mut self, name: &str) -> bool {
        self.oneshots.remove(name).is_some()
    }

    pub fn next_timeout(&self) -> Option<Duration> {
        let earliest = self
            .next_tick
            .into_iter()
            .chain(self.oneshots.values().copied())
            .min()?;
        Some(earliest.saturating_duration_since(Instant::now()))
    }

    pub fn fire_due(&mut self) -> FiredTimers {
        let now = Instant::now();
        let mut fired = FiredTimers::default();

        if let (Some(interval), Some(deadline)) = (self.tick_interval, self.next_tick)
            && deadline <= now
        {
            fired.tick = true;
            self.next_tick = Some(now + interval);
        }

        let mut due = Vec::new();
        self.oneshots.retain(|name, deadline| {
            if *deadline <= now {
                due.push(name.clone());
                false
            } else {
                true
            }
        });
        due.sort();
        fired.oneshots = due;
        fired
    }
}

/// Set the current thread's timer slack in nanoseconds (default `100_000_000` = 100 ms)
/// so the kernel can coalesce periodic 1 s ticks into other system wakeups.
pub fn set_timerslack_ns(ns: u64) -> io::Result<()> {
    let rc = unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, ns as libc::c_ulong, 0, 0, 0) };
    if rc == 0 {
        return Ok(());
    }
    fs::write("/proc/self/timerslack_ns", ns.to_string())
}

/// Read the current thread's timer slack in nanoseconds via `prctl(PR_GET_TIMERSLACK)`.
pub fn get_timerslack_ns() -> io::Result<u64> {
    let rc = unsafe { libc::prctl(libc::PR_GET_TIMERSLACK, 0, 0, 0, 0) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(rc as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static DIR_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let id = DIR_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "aurora-focus-epoll-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn signalfd_delivers_signal_through_epoll() {
        // Use SIGUSR1 so we never terminate the test runner.
        let sfd = SignalFd::new(&[libc::SIGUSR1]).unwrap();
        let ep = Epoll::new().unwrap();
        ep.add(sfd.raw_fd(), 1, EPOLLIN).unwrap();

        let mut events = Vec::new();
        // No signal yet -> zero spurious wakeups.
        assert_eq!(ep.wait(&mut events, Some(Duration::from_millis(20))).unwrap(), 0);

        // Send SIGUSR1 to self.
        let rc = unsafe { libc::pthread_kill(libc::pthread_self(), libc::SIGUSR1) };
        assert_eq!(rc, 0);

        let n = ep.wait(&mut events, Some(Duration::from_secs(1))).unwrap();
        assert_eq!(n, 1);
        assert_eq!(events[0].token, 1);
        assert_eq!(sfd.drain().unwrap(), vec![libc::SIGUSR1]);
        // Second drain is empty and non-blocking.
        assert!(sfd.drain().unwrap().is_empty());
    }

    #[test]
    fn inotify_profile_watcher_direct_write_atomic_rename_and_ignores_siblings() {
        let dir = temp_dir("inotify");
        let profile = dir.join("profile");
        let sibling = dir.join("unrelated");
        fs::write(&profile, "performance\n").unwrap();

        let mut watcher = ProfileWatcher::new(&profile).unwrap();
        let ep = Epoll::new().unwrap();
        ep.add(watcher.raw_fd(), 2, EPOLLIN).unwrap();
        let mut events = Vec::new();

        // Writing an unrelated sibling file must NOT report a profile change.
        fs::write(&sibling, "noise\n").unwrap();
        let _ = ep.wait(&mut events, Some(Duration::from_millis(50))).unwrap();
        assert!(!watcher.drain().unwrap());

        // Direct write to profile file triggers change.
        fs::write(&profile, "low-power\n").unwrap();
        let n = ep.wait(&mut events, Some(Duration::from_secs(1))).unwrap();
        assert!(n >= 1);
        assert!(watcher.drain().unwrap());

        // Atomic rename replacement also triggers change AND re-attaches file watch.
        let tmp = dir.join("profile.tmp");
        fs::write(&tmp, "balanced\n").unwrap();
        fs::rename(&tmp, &profile).unwrap();
        let n = ep.wait(&mut events, Some(Duration::from_secs(1))).unwrap();
        assert!(n >= 1);
        assert!(watcher.drain().unwrap());

        // Subsequent direct write on the new inode still triggers change!
        fs::write(&profile, "performance\n").unwrap();
        let n = ep.wait(&mut events, Some(Duration::from_secs(1))).unwrap();
        assert!(n >= 1);
        assert!(watcher.drain().unwrap());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn timer_wheel_oneshots_periodic_tick_and_zero_spurious_wakeups() {
        let mut tw = TimerWheel::new().unwrap();
        let ep = Epoll::new().unwrap();
        ep.add(tw.raw_fd(), 3, EPOLLIN).unwrap();
        let mut events = Vec::new();

        // Idle wheel -> 0 spurious wakeups.
        assert!(tw.is_idle());
        assert_eq!(ep.wait(&mut events, Some(Duration::from_millis(40))).unwrap(), 0);

        // Schedule duplicate one-shot: second call returns false.
        assert!(tw.schedule_once("backend", Duration::from_millis(30)).unwrap());
        assert!(!tw.schedule_once("backend", Duration::from_millis(500)).unwrap());
        assert!(tw.schedule_once("pw", Duration::from_millis(90)).unwrap());
        assert!(tw.has_timer("backend"));
        assert!(tw.has_timer("pw"));

        // First wakeup fires "backend", keeping "pw" armed.
        let n = ep.wait(&mut events, Some(Duration::from_secs(1))).unwrap();
        assert_eq!(n, 1);
        let fired = tw.on_readable().unwrap();
        assert!(!fired.tick);
        assert_eq!(fired.oneshots, vec!["backend"]);
        assert!(!tw.has_timer("backend"));
        assert!(tw.has_timer("pw"));

        // Cancel "pw" before it fires -> wheel becomes idle -> 0 wakeups.
        assert!(tw.cancel("pw").unwrap());
        assert!(tw.is_idle());
        assert_eq!(ep.wait(&mut events, Some(Duration::from_millis(120))).unwrap(), 0);

        // Enable periodic tick (40ms), observe two ticks, then disable -> 0 wakeups.
        tw.set_tick(Some(Duration::from_millis(40))).unwrap();
        assert!(tw.tick_active());
        for _ in 0..2 {
            let n = ep.wait(&mut events, Some(Duration::from_secs(1))).unwrap();
            assert_eq!(n, 1);
            let fired = tw.on_readable().unwrap();
            assert!(fired.tick);
            assert!(fired.oneshots.is_empty());
        }
        tw.set_tick(None).unwrap();
        assert!(tw.is_idle());
        assert_eq!(ep.wait(&mut events, Some(Duration::from_millis(80))).unwrap(), 0);
    }

    #[test]
    fn timerslack_sets_successfully() {
        set_timerslack_ns(DEFAULT_TIMERSLACK_NS).unwrap();
        assert_eq!(get_timerslack_ns().unwrap(), DEFAULT_TIMERSLACK_NS);
    }

    #[test]
    fn epoll_modify_del_and_cancel_all_oneshot() {
        let mut tw = TimerWheel::new().unwrap();
        let ep = Epoll::new().unwrap();
        ep.add(tw.raw_fd(), 10, EPOLLIN).unwrap();
        ep.modify(tw.raw_fd(), 20, EPOLLIN | EPOLLHUP).unwrap();

        tw.schedule_once("backend", Duration::from_millis(25)).unwrap();
        tw.schedule_once("query", Duration::from_millis(30)).unwrap();
        tw.cancel_all_oneshot().unwrap();
        assert!(tw.is_idle());

        let mut events = Vec::new();
        assert_eq!(ep.wait(&mut events, Some(Duration::from_millis(50))).unwrap(), 0);

        tw.schedule_once("retry", Duration::from_millis(15)).unwrap();
        assert_eq!(ep.wait(&mut events, Some(Duration::from_secs(1))).unwrap(), 1);
        assert_eq!(events[0].token, 20);
        assert_eq!(tw.on_readable().unwrap().oneshots, vec!["retry"]);

        ep.del(tw.raw_fd()).unwrap();
    }
}
