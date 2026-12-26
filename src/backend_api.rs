//! Shared interface between compositor backends and the scheduling daemon.

use std::collections::HashSet;
use std::io::{self, Write};
use std::os::fd::RawFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// Window visibility snapshot reported by a compositor backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// Processes that own at least one window (pid > 1).
    pub window_pids: HashSet<i32>,
    /// Processes that own at least one window currently on screen.
    pub visible_pids: HashSet<i32>,
    /// Backend-defined window identifiers currently on screen.
    pub visible_ids: HashSet<String>,
}

/// Build a [`Snapshot`] from `(window_id, pid, visible)` tuples, filtering `pid > 1`.
pub fn make_snapshot<I>(windows: I) -> Snapshot
where
    I: IntoIterator<Item = (String, i32, bool)>,
{
    let mut window_pids = HashSet::new();
    let mut visible_pids = HashSet::new();
    let mut visible_ids = HashSet::new();
    for (wid, pid, seen) in windows {
        if pid <= 1 {
            continue;
        }
        window_pids.insert(pid);
        if seen {
            visible_pids.insert(pid);
            visible_ids.insert(wid);
        }
    }
    Snapshot {
        window_pids,
        visible_pids,
        visible_ids,
    }
}

/// What a backend event stream asks the daemon to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendChange {
    /// No policy refresh needed.
    None,
    /// Re-query visibility without rescanning `/proc` pid->unit mappings.
    Refresh,
    /// Re-query visibility AND rescan `/proc` pid->unit mappings (windows opened/closed).
    Rescan,
    /// Compositor connection was lost or stream became invalid; backend is closed.
    Lost,
}

impl BackendChange {
    /// Combine two change requests: `Lost` > `Rescan` > `Refresh` > `None`.
    pub fn stronger(self, other: Self) -> Self {
        use BackendChange::*;
        match (self, other) {
            (Lost, _) | (_, Lost) => Lost,
            (Rescan, _) | (_, Rescan) => Rescan,
            (Refresh, _) | (_, Refresh) => Refresh,
            (None, None) => None,
        }
    }
}

/// Uniform interface for every compositor backend (socket-based or D-Bus push-based).
///
/// Every backend owns a single non-blocking Unix socket file descriptor that the
/// daemon's single-threaded `epoll` loop waits on with zero polling and zero idle wakeups.
pub trait Backend {
    /// Short lowercase backend name (e.g. `"hyprland"`, `"sway"`, `"niri"`, `"kwin"`, `"gnome"`, `"x11"`).
    fn name(&self) -> &'static str;

    /// Non-blocking file descriptor to monitor for `EPOLLIN | EPOLLHUP | EPOLLERR`.
    fn raw_fd(&self) -> Option<RawFd>;

    /// Drain all currently available bytes/messages from `raw_fd()` without blocking.
    /// Must call `self.close()` before returning [`BackendChange::Lost`].
    fn on_readable(&mut self) -> BackendChange;

    /// Return the current window visibility snapshot, or `Ok(None)` when unknown.
    fn snapshot(&mut self) -> Result<Option<Snapshot>, String>;

    /// Stop listening and clean up any compositor-side state. Idempotent.
    fn close(&mut self);
}

/// Print a diagnostic message to stderr and flush immediately.
pub fn log(msg: &str) {
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "{msg}");
    let _ = err.flush();
}

/// Connect to a Unix stream socket with read/write timeouts (for blocking setup/query sockets).
pub fn unix_connect(path: &str, timeout: Duration) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(stream)
}
