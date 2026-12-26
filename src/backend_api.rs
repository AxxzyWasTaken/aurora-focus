//! Shared interface between compositor backends and the scheduling daemon.

use std::collections::HashSet;
use std::io::{self, Write};
use std::mem;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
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

fn connect_unix_raw(bytes: &[u8], abstract_ns: bool, timeout: Duration) -> io::Result<UnixStream> {
    let mut addr: libc::sockaddr_un = unsafe { mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;

    let max_path = addr.sun_path.len();
    let addr_len: libc::socklen_t = if abstract_ns {
        if bytes.is_empty() || 1 + bytes.len() > max_path {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid abstract Unix socket name length",
            ));
        }
        unsafe {
            addr.sun_path[0] = 0;
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr().cast::<libc::c_char>(),
                addr.sun_path.as_mut_ptr().add(1),
                bytes.len(),
            );
        }
        (mem::offset_of!(libc::sockaddr_un, sun_path) + 1 + bytes.len()) as libc::socklen_t
    } else {
        if bytes.is_empty() || bytes.len() >= max_path || bytes.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid Unix socket path",
            ));
        }
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr().cast::<libc::c_char>(),
                addr.sun_path.as_mut_ptr(),
                bytes.len(),
            );
            addr.sun_path[bytes.len()] = 0;
        }
        (mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t
    };

    let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    // Set SO_SNDTIMEO and SO_RCVTIMEO BEFORE connect() so a frozen listener with a
    // full accept queue times out cleanly instead of blocking indefinitely.
    let tv = libc::timeval {
        tv_sec: timeout.as_secs().min(i64::MAX as u64) as libc::time_t,
        tv_usec: timeout.subsec_micros() as libc::suseconds_t,
    };
    let tv_size = mem::size_of::<libc::timeval>() as libc::socklen_t;
    for opt in [libc::SO_SNDTIMEO, libc::SO_RCVTIMEO] {
        let rc = unsafe {
            libc::setsockopt(
                raw_fd,
                libc::SOL_SOCKET,
                opt,
                (&tv as *const libc::timeval).cast::<libc::c_void>(),
                tv_size,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
    }

    loop {
        let rc = unsafe {
            libc::connect(
                raw_fd,
                (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
                addr_len,
            )
        };
        if rc == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN | libc::EINPROGRESS | libc::ETIMEDOUT) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "unix socket connect timed out",
                ));
            }
            _ => return Err(err),
        }
    }

    Ok(UnixStream::from(fd))
}

/// Connect to a filesystem Unix stream socket with bounded connect, read, and write timeouts.
pub fn unix_connect(path: &str, timeout: Duration) -> io::Result<UnixStream> {
    connect_unix_raw(path.as_bytes(), false, timeout)
}

/// Connect to a filesystem Unix stream socket given raw path bytes with bounded timeouts.
pub fn unix_connect_path_bytes(path: &[u8], timeout: Duration) -> io::Result<UnixStream> {
    connect_unix_raw(path, false, timeout)
}

/// Connect to a Linux abstract-namespace Unix stream socket with bounded timeouts.
pub fn unix_connect_abstract(name: &[u8], timeout: Duration) -> io::Result<UnixStream> {
    connect_unix_raw(name, true, timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    #[test]
    fn unix_connect_times_out_when_listener_accept_queue_is_full() {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sock_path = std::env::temp_dir().join(format!(
            "af-backlog-{}-{n}.sock",
            std::process::id()
        ));
        let path_str = sock_path.to_str().unwrap();

        // Create a listener with backlog=1 and never call accept().
        let lfd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        assert!(lfd >= 0);
        let _listener = unsafe { OwnedFd::from_raw_fd(lfd) };
        let mut addr: libc::sockaddr_un = unsafe { mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        unsafe {
            std::ptr::copy_nonoverlapping(
                path_str.as_bytes().as_ptr().cast::<libc::c_char>(),
                addr.sun_path.as_mut_ptr(),
                path_str.len(),
            );
        }
        let len = (mem::offset_of!(libc::sockaddr_un, sun_path) + path_str.len() + 1)
            as libc::socklen_t;
        assert_eq!(
            unsafe {
                libc::bind(
                    lfd,
                    (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
                    len,
                )
            },
            0
        );
        assert_eq!(unsafe { libc::listen(lfd, 1) }, 0);

        // Fill the backlog (Linux allows backlog + 1 queued connections on AF_UNIX).
        let mut held = Vec::new();
        let timeout = Duration::from_millis(120);
        let mut hit_timeout = false;
        for _ in 0..8 {
            let t0 = Instant::now();
            match unix_connect(path_str, timeout) {
                Ok(s) => held.push(s),
                Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                    assert!(
                        t0.elapsed() < Duration::from_secs(2),
                        "connect blocked too long: {:?}",
                        t0.elapsed()
                    );
                    hit_timeout = true;
                    break;
                }
                Err(e) => panic!("unexpected connect error: {e}"),
            }
        }
        assert!(hit_timeout, "expected TimedOut once accept queue filled");
        drop(held);
        let _ = std::fs::remove_file(&sock_path);
    }
}
