//! Pure-Rust X11 EWMH backend over the X11 wire protocol (no libX11).
//!
//! Uses two connections: one dedicated to event listening, the other to
//! request/reply queries, so replies and events never need to be demultiplexed.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

use crate::backend_api::{self, Backend, BackendChange, Snapshot, make_snapshot, unix_connect};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const READ_CHUNK_SIZE: usize = 8192;
const MAX_X11_PACKET: usize = 64 * 1024 * 1024;

/// EWMH sentinel meaning a window is pinned on all virtual desktops.
pub const ALL_DESKTOPS: u32 = 0xFFFF_FFFF;

/// Interned EWMH atom names, indexed by `ATOM_*` constants.
pub const ATOMS: [&str; 7] = [
    "_NET_CLIENT_LIST",
    "_NET_CURRENT_DESKTOP",
    "_NET_SUPPORTING_WM_CHECK",
    "_NET_WM_NAME",
    "_NET_WM_DESKTOP",
    "_NET_WM_STATE",
    "_NET_WM_STATE_HIDDEN",
];

pub const ATOM_CLIENT_LIST: usize = 0;
pub const ATOM_CURRENT_DESKTOP: usize = 1;
pub const ATOM_SUPPORTING_WM_CHECK: usize = 2;
pub const ATOM_WM_NAME: usize = 3;
pub const ATOM_WM_DESKTOP: usize = 4;
pub const ATOM_WM_STATE: usize = 5;
pub const ATOM_WM_STATE_HIDDEN: usize = 6;

pub const CHANGE_ATTRIBUTES: u8 = 2;
pub const GET_ATTRIBUTES: u8 = 3;
pub const INTERN_ATOM: u8 = 16;
pub const GET_PROPERTY: u8 = 20;
pub const GET_INPUT_FOCUS: u8 = 43;
pub const QUERY_EXTENSION: u8 = 98;

pub const XRES_QUERY_VERSION: u8 = 0;
pub const XRES_QUERY_CLIENT_IDS: u8 = 4;
pub const XRES_LOCAL_PID: u32 = 2;

pub const CW_EVENT_MASK: u32 = 1 << 11;
pub const STRUCTURE_NOTIFY: u32 = 1 << 17;
pub const SUBSTRUCTURE_NOTIFY: u32 = 1 << 19;
pub const PROPERTY_CHANGE: u32 = 1 << 22;

pub const ERROR: u8 = 0;
pub const REPLY: u8 = 1;
pub const UNMAP: u8 = 18;
pub const MAP: u8 = 19;
pub const PROPERTY: u8 = 28;
pub const GENERIC: u8 = 35;

pub const VIEWABLE: u8 = 2;

const KEEPS_MAPPED_WMS: &[&str] = &[
    "gnome shell",
    "mutter",
    "muffin",
    "cinnamon",
    "kwin",
    "marco",
    "metacity",
    "compiz",
];

/// Return true if a window manager keeps hidden-desktop windows mapped.
pub fn keeps_mapped_wm(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    KEEPS_MAPPED_WMS.iter().any(|wm| lower.contains(wm))
}

// --- Wire protocol helpers ---------------------------------------------------

#[inline]
fn pad_len(len: usize) -> usize {
    (4 - (len % 4)) % 4
}

/// Pad `data` to a 4-byte X11 boundary with zero bytes.
pub fn pad(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + pad_len(data.len()));
    out.extend_from_slice(data);
    out.resize(out.len() + pad_len(data.len()), 0);
    out
}

/// Build an X11 request packet (`body.len()` must be a multiple of 4).
pub fn request(opcode: u8, minor: u8, body: &[u8]) -> Vec<u8> {
    debug_assert_eq!(body.len() % 4, 0);
    let words = (1 + body.len() / 4) as u16;
    let mut out = Vec::with_capacity(4 + body.len());
    out.push(opcode);
    out.push(minor);
    out.extend_from_slice(&words.to_ne_bytes());
    out.extend_from_slice(body);
    out
}

/// Build a `GetProperty` request for `(window, atom)`.
pub fn get_property(window: u32, atom: u32) -> Vec<u8> {
    let mut body = [0u8; 20];
    body[0..4].copy_from_slice(&window.to_ne_bytes());
    body[4..8].copy_from_slice(&atom.to_ne_bytes());
    // type = AnyPropertyType (0), long_offset = 0
    body[16..20].copy_from_slice(&0xFFFFu32.to_ne_bytes());
    request(GET_PROPERTY, 0, &body)
}

/// Build a `ChangeWindowAttributes` request setting `CWEventMask`.
pub fn select_events(window: u32, mask: u32) -> Vec<u8> {
    let mut body = [0u8; 12];
    body[0..4].copy_from_slice(&window.to_ne_bytes());
    body[4..8].copy_from_slice(&CW_EVENT_MASK.to_ne_bytes());
    body[8..12].copy_from_slice(&mask.to_ne_bytes());
    request(CHANGE_ATTRIBUTES, 0, &body)
}

/// Build a request taking a length-prefixed padded ASCII name (`InternAtom`, `QueryExtension`).
pub fn named(opcode: u8, minor: u8, name: &str) -> Vec<u8> {
    let bytes = name.as_bytes();
    let padded = bytes.len() + pad_len(bytes.len());
    let mut body = Vec::with_capacity(4 + padded);
    body.extend_from_slice(&(bytes.len() as u16).to_ne_bytes());
    body.extend_from_slice(&0u16.to_ne_bytes());
    body.extend_from_slice(bytes);
    body.resize(4 + padded, 0);
    request(opcode, minor, &body)
}

/// Extract raw property payload bytes from a `GetProperty` reply.
pub fn property_bytes(reply: Option<&[u8]>) -> &[u8] {
    let Some(reply) = reply else {
        return &[];
    };
    if reply.len() < 32 {
        return &[];
    }
    let fmt = reply[1] as usize;
    let count = u32::from_ne_bytes([reply[16], reply[17], reply[18], reply[19]]) as usize;
    let size = count.saturating_mul(fmt / 8);
    let end = 32usize.saturating_add(size).min(reply.len());
    &reply[32..end]
}

/// Extract a format-32 property as a `Vec<u32>`; empty when missing or wrong format.
pub fn property_words(reply: Option<&[u8]>) -> Vec<u32> {
    let Some(reply) = reply else {
        return Vec::new();
    };
    if reply.len() < 32 || reply[1] != 32 {
        return Vec::new();
    }
    let data = property_bytes(Some(reply));
    data.as_chunks::<4>()
        .0
        .iter()
        .map(|&c| u32::from_ne_bytes(c))
        .collect()
}

/// Parse the display number from a local `$DISPLAY` value (`:0`, `:10.1`, `unix:3`).
pub fn display_number(name: Option<&str>) -> Option<&str> {
    let s = name?;
    let rest = s.strip_prefix("unix:").or_else(|| s.strip_prefix(':'))?;
    if let Some((num, screen)) = rest.split_once('.') {
        if !num.is_empty()
            && num.bytes().all(|b| b.is_ascii_digit())
            && !screen.is_empty()
            && screen.bytes().all(|b| b.is_ascii_digit())
        {
            Some(num)
        } else {
            None
        }
    } else if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
        Some(rest)
    } else {
        None
    }
}

/// Pick `(auth_name, cookie)` for `number` and `host` out of `.Xauthority` bytes.
pub fn find_cookie(data: &[u8], number: &str, host: &str) -> (Vec<u8>, Vec<u8>) {
    let mut best_rank: u8 = 0;
    let mut best_name: &[u8] = &[];
    let mut best_cookie: &[u8] = &[];
    let mut pos = 0usize;

    let read_field = |pos: &mut usize| -> Option<&[u8]> {
        if *pos + 2 > data.len() {
            return None;
        }
        let size = u16::from_be_bytes([data[*pos], data[*pos + 1]]) as usize;
        *pos += 2;
        if *pos + size > data.len() {
            return None;
        }
        let slice = &data[*pos..*pos + size];
        *pos += size;
        Some(slice)
    };

    while pos + 2 <= data.len() {
        pos += 2; // address family
        let (Some(address), Some(num), Some(name), Some(cookie)) = (
            read_field(&mut pos),
            read_field(&mut pos),
            read_field(&mut pos),
            read_field(&mut pos),
        ) else {
            break;
        };
        if name == b"MIT-MAGIC-COOKIE-1" && (num.is_empty() || num == number.as_bytes()) {
            let rank = if address == host.as_bytes() { 2 } else { 1 };
            if rank > best_rank {
                best_rank = rank;
                best_name = name;
                best_cookie = cookie;
            }
        }
    }

    (best_name.to_vec(), best_cookie.to_vec())
}

fn local_hostname() -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc != 0 {
        return String::new();
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

fn xauthority_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("XAUTHORITY")
        && !p.is_empty()
    {
        return Some(PathBuf::from(p));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".Xauthority"))
}

fn recv_exact(sock: &mut UnixStream, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match sock.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed",
                ));
            }
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn connect_abstract(name: &str, timeout: Duration) -> io::Result<UnixStream> {
    let addr = SocketAddr::from_abstract_name(name.as_bytes())?;
    let stream = UnixStream::connect_addr(&addr)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(stream)
}

fn x_handshake(mut sock: UnixStream, auth: (&[u8], &[u8])) -> Result<(UnixStream, u32), String> {
    let order: u8 = if cfg!(target_endian = "little") {
        b'l'
    } else {
        b'B'
    };
    let mut setup = Vec::with_capacity(
        12 + auth.0.len() + pad_len(auth.0.len()) + auth.1.len() + pad_len(auth.1.len()),
    );
    setup.push(order);
    setup.push(0);
    setup.extend_from_slice(&11u16.to_ne_bytes());
    setup.extend_from_slice(&0u16.to_ne_bytes());
    setup.extend_from_slice(&(auth.0.len() as u16).to_ne_bytes());
    setup.extend_from_slice(&(auth.1.len() as u16).to_ne_bytes());
    setup.extend_from_slice(&0u16.to_ne_bytes());
    setup.extend_from_slice(auth.0);
    setup.resize(setup.len() + pad_len(auth.0.len()), 0);
    setup.extend_from_slice(auth.1);
    setup.resize(setup.len() + pad_len(auth.1.len()), 0);

    sock.write_all(&setup)
        .map_err(|e| format!("X11 setup write failed: {e}"))?;

    let mut head = [0u8; 8];
    recv_exact(&mut sock, &mut head).map_err(|e| format!("X11 setup read failed: {e}"))?;
    let status = head[0];
    let size_words = u16::from_ne_bytes([head[6], head[7]]) as usize;
    let mut info = vec![0u8; size_words * 4];
    recv_exact(&mut sock, &mut info).map_err(|e| format!("X11 setup body read failed: {e}"))?;

    if status != 1 {
        return Err("the X server refused the connection".to_string());
    }
    if info.len() < 32 {
        return Err("truncated X11 setup reply".to_string());
    }
    let vendor_len = u16::from_ne_bytes([info[16], info[17]]) as usize;
    let formats = info[21] as usize;
    let root_off = 32 + vendor_len + pad_len(vendor_len) + 8 * formats;
    if info.len() < root_off + 4 {
        return Err("truncated X11 root window info".to_string());
    }
    let root = u32::from_ne_bytes([
        info[root_off],
        info[root_off + 1],
        info[root_off + 2],
        info[root_off + 3],
    ]);
    Ok((sock, root))
}

/// Open `$DISPLAY` over its local Unix socket and complete the X11 handshake.
pub fn x_connect() -> Result<(UnixStream, u32), String> {
    let name = std::env::var("DISPLAY")
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "DISPLAY is not set".to_string())?;
    let number = display_number(Some(&name))
        .ok_or_else(|| format!("{name} is not a local display"))?;

    let auth = xauthority_path()
        .and_then(|p| fs::read(p).ok())
        .map(|data| find_cookie(&data, number, &local_hostname()))
        .unwrap_or_default();

    let sock_path = format!("/tmp/.X11-unix/X{number}");
    let sock = unix_connect(&sock_path, CONNECT_TIMEOUT)
        .or_else(|_| connect_abstract(&sock_path, CONNECT_TIMEOUT))
        .map_err(|e| format!("cannot connect to X11 display {name}: {e}"))?;

    x_handshake(sock, (&auth.0, &auth.1))
}

fn x_connect_path(path: &str) -> Result<(UnixStream, u32), String> {
    let sock =
        unix_connect(path, CONNECT_TIMEOUT).map_err(|e| format!("cannot connect to {path}: {e}"))?;
    x_handshake(sock, (&[], &[]))
}

/// Blocking request/reply X11 connection. Reopens automatically when needed.
pub struct Display {
    sock: Option<UnixStream>,
    socket_override: Option<String>,
    pub root: u32,
    pub xres: u8,
    pub xwayland: bool,
    pub atoms: [u32; 7],
}

impl Default for Display {
    fn default() -> Self {
        Self::new()
    }
}

impl Display {
    pub fn new() -> Self {
        Self {
            sock: None,
            socket_override: None,
            root: 0,
            xres: 0,
            xwayland: false,
            atoms: [0; 7],
        }
    }

    /// Create a `Display` pointed at a specific Unix socket path (for tests).
    pub fn with_socket_path(path: String) -> Self {
        Self {
            socket_override: Some(path),
            ..Self::new()
        }
    }

    pub fn close(&mut self) {
        self.sock = None;
    }

    pub fn open(&mut self) -> Result<(), String> {
        if self.sock.is_some() {
            return Ok(());
        }
        let (sock, root) = match self.socket_override.as_deref() {
            Some(p) => x_connect_path(p)?,
            None => x_connect()?,
        };
        self.sock = Some(sock);
        self.root = root;

        let mut reqs = Vec::with_capacity(2 + ATOMS.len());
        reqs.push(named(QUERY_EXTENSION, 0, "X-Resource"));
        reqs.push(named(QUERY_EXTENSION, 0, "XWAYLAND"));
        for &atom_name in &ATOMS {
            reqs.push(named(INTERN_ATOM, 0, atom_name));
        }

        let replies = self.ask(&reqs)?;
        let xres_reply = replies[0]
            .as_deref()
            .filter(|r| r.len() >= 12)
            .ok_or_else(|| {
                self.close();
                "X-Resource QueryExtension failed".to_string()
            })?;
        let xwayland_reply = replies[1]
            .as_deref()
            .filter(|r| r.len() >= 12)
            .ok_or_else(|| {
                self.close();
                "XWAYLAND QueryExtension failed".to_string()
            })?;

        for (i, reply) in replies[2..].iter().enumerate() {
            let r = reply.as_deref().filter(|r| r.len() >= 12).ok_or_else(|| {
                self.close();
                format!("InternAtom failed for {}", ATOMS[i])
            })?;
            self.atoms[i] = u32::from_ne_bytes([r[8], r[9], r[10], r[11]]);
        }

        self.xwayland = xwayland_reply[8] != 0;
        let xres_present = xres_reply[8] != 0;
        self.xres = xres_reply[9];

        let version_ok = if xres_present {
            let ver_replies =
                self.ask(&[request(self.xres, XRES_QUERY_VERSION, &[1, 2, 0, 0])])?;
            ver_replies[0]
                .as_deref()
                .filter(|r| r.len() >= 12)
                .is_some_and(|r| {
                    let major = u16::from_ne_bytes([r[8], r[9]]);
                    let minor = u16::from_ne_bytes([r[10], r[11]]);
                    (major, minor) >= (1, 2)
                })
        } else {
            false
        };

        if !version_ok {
            self.close();
            return Err("the X server cannot tell window pids (needs X-Resource 1.2)".to_string());
        }

        Ok(())
    }

    /// Send a batch of requests that each produce a reply (or X error -> `None`).
    pub fn ask(&mut self, requests: &[Vec<u8>]) -> Result<Vec<Option<Vec<u8>>>, String> {
        self.open()?;
        if requests.is_empty() {
            return Ok(Vec::new());
        }

        let total_len: usize = requests.iter().map(Vec::len).sum();
        let mut wire = Vec::with_capacity(total_len);
        for req in requests {
            wire.extend_from_slice(req);
        }

        let res: io::Result<Vec<Option<Vec<u8>>>> = (|| {
            let sock = self.sock.as_mut().expect("opened above");
            sock.write_all(&wire)?;
            let mut out = Vec::with_capacity(requests.len());
            for _ in 0..requests.len() {
                out.push(Self::read_reply(sock)?);
            }
            Ok(out)
        })();

        match res {
            Ok(replies) => Ok(replies),
            Err(e) => {
                self.close(); // stream is out of step now
                Err(format!("X11 request failed: {e}"))
            }
        }
    }

    fn read_reply(sock: &mut UnixStream) -> io::Result<Option<Vec<u8>>> {
        let mut head = [0u8; 32];
        loop {
            recv_exact(sock, &mut head)?;
            if head[0] == REPLY {
                let extra_words = u32::from_ne_bytes([head[4], head[5], head[6], head[7]]) as usize;
                let extra_bytes = extra_words.checked_mul(4).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "X11 reply length overflow")
                })?;
                if extra_bytes > MAX_X11_PACKET {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "X11 reply too large",
                    ));
                }
                let mut reply = Vec::with_capacity(32 + extra_bytes);
                reply.extend_from_slice(&head);
                if extra_bytes > 0 {
                    reply.resize(32 + extra_bytes, 0);
                    recv_exact(sock, &mut reply[32..])?;
                }
                return Ok(Some(reply));
            }
            if head[0] == ERROR {
                return Ok(None); // window is gone
            }
            // Stray event on the query connection: skip it.
        }
    }

    /// Build an `XResQueryClientIds` request for `window`'s server-known local PID.
    pub fn pid_request(&self, window: u32) -> Vec<u8> {
        let mut body = [0u8; 12];
        body[0..4].copy_from_slice(&1u32.to_ne_bytes());
        body[4..8].copy_from_slice(&window.to_ne_bytes());
        body[8..12].copy_from_slice(&XRES_LOCAL_PID.to_ne_bytes());
        request(self.xres, XRES_QUERY_CLIENT_IDS, &body)
    }

    /// Decode the local PID from an `XResQueryClientIds` reply.
    pub fn pid(reply: Option<&[u8]>) -> Option<i32> {
        let reply = reply?;
        if reply.len() < 48 {
            return None;
        }
        let raw = u32::from_ne_bytes([reply[44], reply[45], reply[46], reply[47]]);
        i32::try_from(raw).ok()
    }

    /// Query server-known local PIDs for all given X11 window IDs in a single batch.
    pub fn pids(&mut self, windows: &[u32]) -> Result<HashMap<u32, Option<i32>>, String> {
        if windows.is_empty() {
            return Ok(HashMap::new());
        }
        self.open()?;
        let reqs: Vec<Vec<u8>> = windows.iter().map(|&w| self.pid_request(w)).collect();
        let replies = self.ask(&reqs)?;
        let mut out = HashMap::with_capacity(windows.len());
        for (&w, reply) in windows.iter().zip(replies.iter()) {
            out.insert(w, Self::pid(reply.as_deref()));
        }
        Ok(out)
    }
}

// --- Visibility --------------------------------------------------------------

/// Decide whether an X11 window is currently on screen.
pub fn on_screen(
    viewable: bool,
    hidden: bool,
    desktop: Option<u32>,
    current: Option<u32>,
    keeps_mapped: bool,
) -> bool {
    if hidden || !viewable {
        return false;
    }
    !keeps_mapped
        || desktop.is_none()
        || current.is_none()
        || desktop == current
        || desktop == Some(ALL_DESKTOPS)
}

fn write_all_nonblocking(sock: &mut UnixStream, mut data: &[u8]) -> io::Result<()> {
    let fd = sock.as_raw_fd();
    while !data.is_empty() {
        match sock.write(data) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write to X11 event socket",
                ));
            }
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut pfd, 1, 1000) };
                if rc <= 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out writing to X11 event socket",
                    ));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// X11 EWMH compositor backend.
pub struct X11 {
    sock: Option<UnixStream>,
    pub display: Display,
    rest: Vec<u8>,
    read_buf: Vec<u8>,
    watched: HashSet<u32>,
    keeps_mapped: Option<bool>,
}

impl X11 {
    /// Create an unconnected X11 instance (for unit testing `feed`).
    pub fn new_unconnected() -> Self {
        Self {
            sock: None,
            display: Display::new(),
            rest: Vec::with_capacity(4096),
            read_buf: Vec::with_capacity(8192),
            watched: HashSet::new(),
            keeps_mapped: None,
        }
    }

    /// Connect to the local `$DISPLAY` X11 server if an EWMH window manager is running.
    pub fn connect_new(_runtime_dir: &str) -> Result<Option<Self>, String> {
        if std::env::var_os("DISPLAY").is_none_or(|v| v.is_empty()) {
            return Ok(None);
        }
        Self::connect_with_display(Display::new(), None)
    }

    /// Connect to an explicit X11 Unix socket path (for unit tests without `$DISPLAY`).
    pub fn connect_socket_path(path: &str) -> Result<Option<Self>, String> {
        Self::connect_with_display(Display::with_socket_path(path.to_string()), Some(path))
    }

    fn connect_with_display(
        mut display: Display,
        socket_override: Option<&str>,
    ) -> Result<Option<Self>, String> {
        display.open()?;
        if display.xwayland {
            display.close();
            return Err("this is Xwayland, which only knows some of the windows".to_string());
        }
        let root = display.root;
        let check_atom = display.atoms[ATOM_SUPPORTING_WM_CHECK];
        let wm_check = display.ask(&[get_property(root, check_atom)])?;
        if property_words(wm_check[0].as_deref()).is_empty() {
            display.close();
            return Err("no EWMH window manager is running".to_string());
        }

        let (mut sock, _) = match socket_override {
            Some(p) => x_connect_path(p)?,
            None => x_connect()?,
        };
        sock.write_all(&select_events(root, PROPERTY_CHANGE | SUBSTRUCTURE_NOTIFY))
            .map_err(|e| format!("failed to select root X11 events: {e}"))?;
        sock.set_nonblocking(true)
            .map_err(|e| format!("failed to set non-blocking mode: {e}"))?;

        Ok(Some(Self {
            sock: Some(sock),
            display,
            rest: Vec::with_capacity(4096),
            read_buf: Vec::with_capacity(8192),
            watched: HashSet::new(),
            keeps_mapped: None,
        }))
    }

    /// Buffered partial-packet bytes waiting for more data.
    pub fn buffered_len(&self) -> usize {
        self.rest.len()
    }

    /// Digest bytes from the X11 event socket.
    pub fn feed(&mut self, data: &[u8]) -> Result<BackendChange, String> {
        self.rest.extend_from_slice(data);
        let mut need = BackendChange::None;
        let mut offset = 0usize;
        let atoms = self.display.atoms;

        while self.rest.len() - offset >= 32 {
            let kind = self.rest[offset] & 0x7F;
            let mut size = 32usize;
            if kind == REPLY || kind == GENERIC {
                let extra_words = u32::from_ne_bytes([
                    self.rest[offset + 4],
                    self.rest[offset + 5],
                    self.rest[offset + 6],
                    self.rest[offset + 7],
                ]) as usize;
                let extra_bytes = extra_words
                    .checked_mul(4)
                    .ok_or_else(|| "X11 event length overflow".to_string())?;
                if extra_bytes > MAX_X11_PACKET {
                    self.rest.clear();
                    return Err("X11 event packet too large".to_string());
                }
                size += extra_bytes;
            }
            if self.rest.len() - offset < size {
                break;
            }

            let event = &self.rest[offset..offset + size];
            if kind == PROPERTY {
                let atom = u32::from_ne_bytes([event[8], event[9], event[10], event[11]]);
                if atom == atoms[ATOM_CLIENT_LIST] {
                    need = BackendChange::Rescan;
                } else if atom == atoms[ATOM_SUPPORTING_WM_CHECK] {
                    self.keeps_mapped = None;
                    need = need.stronger(BackendChange::Refresh);
                } else if atom == atoms[ATOM_CURRENT_DESKTOP]
                    || atom == atoms[ATOM_WM_DESKTOP]
                    || atom == atoms[ATOM_WM_STATE]
                {
                    need = need.stronger(BackendChange::Refresh);
                }
            } else if kind == MAP || kind == UNMAP || kind == REPLY {
                need = need.stronger(BackendChange::Refresh);
            }
            offset += size;
        }

        if offset > 0 {
            self.rest.drain(..offset);
        }
        Ok(need)
    }

    fn watch(&mut self, windows: HashSet<u32>) -> Result<(), String> {
        let mut new_windows: Vec<u32> = windows.difference(&self.watched).copied().collect();
        self.watched = windows;
        if new_windows.is_empty() {
            return Ok(());
        }
        let Some(sock) = self.sock.as_mut() else {
            return Ok(());
        };
        new_windows.sort_unstable();
        // Something may change before the server processes these selections.
        // Trailing GetInputFocus forces a REPLY once events are armed, causing another look.
        let mut wire = Vec::with_capacity(new_windows.len() * 16 + 4);
        for w in new_windows {
            wire.extend_from_slice(&select_events(w, PROPERTY_CHANGE | STRUCTURE_NOTIFY));
        }
        wire.extend_from_slice(&request(GET_INPUT_FOCUS, 0, &[]));
        write_all_nonblocking(sock, &wire)
            .map_err(|e| format!("failed to watch X11 windows: {e}"))?;
        Ok(())
    }

    fn ask_keeps_mapped(&mut self) -> Result<bool, String> {
        let root = self.display.root;
        let check_atom = self.display.atoms[ATOM_SUPPORTING_WM_CHECK];
        let name_atom = self.display.atoms[ATOM_WM_NAME];
        let check_replies = self.display.ask(&[get_property(root, check_atom)])?;
        let check_words = property_words(check_replies[0].as_deref());
        let Some(&wm_win) = check_words.first() else {
            return Ok(false);
        };
        let name_replies = self.display.ask(&[get_property(wm_win, name_atom)])?;
        let name_bytes = property_bytes(name_replies[0].as_deref());
        if name_bytes.is_empty() {
            return Ok(false);
        }
        let name = String::from_utf8_lossy(name_bytes);
        Ok(keeps_mapped_wm(&name))
    }
}

impl Backend for X11 {
    fn name(&self) -> &'static str {
        "x11"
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
        self.display.open()?;
        let keeps_mapped = match self.keeps_mapped {
            Some(v) => v,
            None => {
                let v = self.ask_keeps_mapped()?;
                self.keeps_mapped = Some(v);
                v
            }
        };

        let root = self.display.root;
        let atoms = self.display.atoms;
        let top = self.display.ask(&[
            get_property(root, atoms[ATOM_CLIENT_LIST]),
            get_property(root, atoms[ATOM_CURRENT_DESKTOP]),
        ])?;

        let clients = property_words(top[0].as_deref());
        let current_words = property_words(top[1].as_deref());
        let current = current_words.first().copied();

        self.watch(clients.iter().copied().collect())?;

        if clients.is_empty() {
            return Ok(Some(make_snapshot(std::iter::empty())));
        }

        let mut reqs = Vec::with_capacity(clients.len() * 4);
        for &w in &clients {
            reqs.push(self.display.pid_request(w));
            reqs.push(request(GET_ATTRIBUTES, 0, &w.to_ne_bytes()));
            reqs.push(get_property(w, atoms[ATOM_WM_STATE]));
            reqs.push(get_property(w, atoms[ATOM_WM_DESKTOP]));
        }

        let replies = self.display.ask(&reqs)?;
        let hidden_atom = atoms[ATOM_WM_STATE_HIDDEN];
        let mut found = Vec::with_capacity(clients.len());

        for (i, &window) in clients.iter().enumerate() {
            let pid_reply = replies[4 * i].as_deref();
            let attrs_reply = replies[4 * i + 1].as_deref();
            let state_reply = replies[4 * i + 2].as_deref();
            let desktop_reply = replies[4 * i + 3].as_deref();

            let Some(attrs) = attrs_reply else {
                continue; // window closed just now
            };
            if attrs.len() < 27 {
                continue;
            }
            let viewable = attrs[26] == VIEWABLE;
            let hidden = property_words(state_reply).contains(&hidden_atom);
            let desktop = property_words(desktop_reply).first().copied();
            let pid = Display::pid(pid_reply).unwrap_or(0);
            found.push((
                window.to_string(),
                pid,
                on_screen(viewable, hidden, desktop, current, keeps_mapped),
            ));
        }

        Ok(Some(make_snapshot(found)))
    }

    fn close(&mut self) {
        self.sock = None;
        self.display.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::thread;
    use std::time::SystemTime;

    fn temp_sock(tag: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        let n = std::time::SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        p.push(format!("af-x11-{tag}-{}-{n}.sock", std::process::id()));
        p
    }

    #[test]
    fn on_screen_rules() {
        let cases = [
            ((true, false, Some(0), Some(0), false), true),
            ((false, false, Some(0), Some(0), false), false),
            ((true, true, Some(0), Some(0), false), false),
            // mapped on another desktop: another monitor of a tiling WM
            ((true, false, Some(1), Some(0), false), true),
            // hidden under a compositor that keeps windows mapped
            ((true, false, Some(1), Some(0), true), false),
            ((true, false, Some(0), Some(0), true), true),
            ((true, false, Some(ALL_DESKTOPS), Some(0), true), true),
            ((true, false, None, Some(0), true), true),
            ((true, false, Some(1), None, true), true),
        ];
        for ((v, h, d, c, k), want) in cases {
            assert_eq!(on_screen(v, h, d, c, k), want, "{v},{h},{d:?},{c:?},{k}");
        }
    }

    #[test]
    fn keeps_mapped_wm_detection() {
        for name in ["GNOME Shell", "Mutter (Muffin)", "KWin", "Marco", "compiz"] {
            assert!(keeps_mapped_wm(name), "{name}");
        }
        for name in ["i3", "bspwm", "Openbox", "Xfwm4", "awesome", "LG3D", "qtile"] {
            assert!(!keeps_mapped_wm(name), "{name}");
        }
    }

    #[test]
    fn display_names() {
        let cases = [
            (Some(":0"), Some("0")),
            (Some(":10.1"), Some("10")),
            (Some("unix:3"), Some("3")),
            (Some("host:0"), None),
            (Some("localhost:10.0"), None),
            (Some(""), None),
            (Some(":0."), None),
            (Some(":0.1.2"), None),
            (None, None),
        ];
        for (name, want) in cases {
            assert_eq!(display_number(name), want, "{name:?}");
        }
    }

    #[test]
    fn xauthority_cookies() {
        fn entry(host: &[u8], number: &[u8], cookie: &[u8], name: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&256u16.to_be_bytes());
            for field in [host, number, name, cookie] {
                out.extend_from_slice(&(field.len() as u16).to_be_bytes());
                out.extend_from_slice(field);
            }
            out
        }

        let mut data = Vec::new();
        data.extend_from_slice(&entry(b"other", b"0", b"A", b"MIT-MAGIC-COOKIE-1"));
        data.extend_from_slice(&entry(b"me", b"1", b"B", b"MIT-MAGIC-COOKIE-1"));
        data.extend_from_slice(&entry(b"me", b"0", b"C", b"MIT-MAGIC-COOKIE-1"));
        data.extend_from_slice(&entry(b"me", b"0", b"D", b"XDM-AUTHORIZATION-1"));

        assert_eq!(find_cookie(&data, "0", "me").1, b"C");
        assert_eq!(find_cookie(&data, "0", "renamed").1, b"A");
        assert_eq!(find_cookie(&data, "5", "me"), (vec![], vec![]));
        assert_eq!(find_cookie(&data[..data.len() - 3], "0", "me").1, b"C");
    }

    #[test]
    fn event_chunks() {
        let mut b = X11::new_unconnected();
        b.display.atoms = [1, 2, 3, 4, 5, 6, 7];

        let prop = |atom: u32| -> Vec<u8> {
            let mut ev = vec![0u8; 32];
            ev[0] = PROPERTY;
            ev[4..8].copy_from_slice(&5u32.to_ne_bytes());
            ev[8..12].copy_from_slice(&atom.to_ne_bytes());
            ev
        };

        let mut other = prop(99);
        let mut unknown = vec![0u8; 32];
        unknown[0] = 22;
        other.extend_from_slice(&unknown);

        let mut generic = vec![0u8; 32 + 8];
        generic[0] = GENERIC;
        generic[4..8].copy_from_slice(&2u32.to_ne_bytes());

        let mut batch1 = other.clone();
        batch1.extend_from_slice(&generic);
        batch1.extend_from_slice(&[0u8; 32]);
        assert_eq!(b.feed(&batch1).unwrap(), BackendChange::None);

        let mut batch2 = prop(2);
        batch2.extend_from_slice(&other);
        assert_eq!(b.feed(&batch2).unwrap(), BackendChange::Refresh);

        let mut batch3 = prop(1);
        batch3.extend_from_slice(&prop(2));
        assert_eq!(b.feed(&batch3).unwrap(), BackendChange::Rescan);

        let p2 = prop(2);
        assert_eq!(b.feed(&p2[..20]).unwrap(), BackendChange::None);
        assert_eq!(b.feed(&p2[20..]).unwrap(), BackendChange::Refresh);
        assert_eq!(b.buffered_len(), 0);
    }

    #[test]
    fn fake_x11_server_end_to_end() {
        let sock_path = temp_sock("e2e");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let srv = thread::spawn(move || {
            let make_setup = |root: u32| -> Vec<u8> {
                // 32 bytes fixed + 0 vendor + 0 formats + 4 bytes root window
                let mut info = vec![0u8; 36];
                info[32..36].copy_from_slice(&root.to_ne_bytes());
                let words = (info.len() / 4) as u16;
                let mut out = vec![1, 0, 11, 0, 0, 0, 0, 0];
                out[6..8].copy_from_slice(&words.to_ne_bytes());
                out.extend_from_slice(&info);
                out
            };

            let make_prop_u32 = |vals: &[u32]| -> Vec<u8> {
                let mut r = vec![0u8; 32 + vals.len() * 4];
                r[0] = REPLY;
                r[1] = 32;
                r[4..8].copy_from_slice(&(vals.len() as u32).to_ne_bytes());
                r[16..20].copy_from_slice(&(vals.len() as u32).to_ne_bytes());
                for (i, &v) in vals.iter().enumerate() {
                    r[32 + i * 4..32 + (i + 1) * 4].copy_from_slice(&v.to_ne_bytes());
                }
                r
            };

            let make_prop_str = |s: &str| -> Vec<u8> {
                let bytes = s.as_bytes();
                let padded = pad(bytes);
                let mut r = vec![0u8; 32 + padded.len()];
                r[0] = REPLY;
                r[1] = 8;
                r[4..8].copy_from_slice(&((padded.len() / 4) as u32).to_ne_bytes());
                r[16..20].copy_from_slice(&(bytes.len() as u32).to_ne_bytes());
                r[32..32 + bytes.len()].copy_from_slice(bytes);
                r
            };

            let xres_major: u8 = 140;
            let root: u32 = 0x100;
            let wm_win: u32 = 0x200;
            let win_a: u32 = 0x301;
            let win_b: u32 = 0x302;

            // Connection 1: Display query socket
            let (mut qconn, _) = listener.accept().unwrap();
            let mut setup_hdr = [0u8; 12];
            recv_exact(&mut qconn, &mut setup_hdr).unwrap();
            qconn.write_all(&make_setup(root)).unwrap();

            // Connection 2 will arrive after Display::open + WM check
            let mut next_atom: u32 = 10;
            let mut atom_map: HashMap<String, u32> = HashMap::new();

            let mut serve_query = |conn: &mut UnixStream| -> bool {
                let mut req_hdr = [0u8; 4];
                if recv_exact(conn, &mut req_hdr).is_err() {
                    return false;
                }
                let opcode = req_hdr[0];
                let minor = req_hdr[1];
                let len_words = u16::from_ne_bytes([req_hdr[2], req_hdr[3]]) as usize;
                let mut body = vec![0u8; (len_words - 1) * 4];
                recv_exact(conn, &mut body).unwrap();

                match opcode {
                    QUERY_EXTENSION => {
                        let nlen = u16::from_ne_bytes([body[0], body[1]]) as usize;
                        let name = std::str::from_utf8(&body[4..4 + nlen]).unwrap();
                        let mut r = vec![0u8; 32];
                        r[0] = REPLY;
                        if name == "X-Resource" {
                            r[8] = 1;
                            r[9] = xres_major;
                        } else {
                            r[8] = 0; // not Xwayland
                        }
                        conn.write_all(&r).unwrap();
                    }
                    INTERN_ATOM => {
                        let nlen = u16::from_ne_bytes([body[0], body[1]]) as usize;
                        let name = std::str::from_utf8(&body[4..4 + nlen]).unwrap().to_string();
                        let id = *atom_map.entry(name).or_insert_with(|| {
                            let id = next_atom;
                            next_atom += 1;
                            id
                        });
                        let mut r = vec![0u8; 32];
                        r[0] = REPLY;
                        r[8..12].copy_from_slice(&id.to_ne_bytes());
                        conn.write_all(&r).unwrap();
                    }
                    op if op == xres_major && minor == XRES_QUERY_VERSION => {
                        let mut r = vec![0u8; 32];
                        r[0] = REPLY;
                        r[8..10].copy_from_slice(&1u16.to_ne_bytes());
                        r[10..12].copy_from_slice(&2u16.to_ne_bytes());
                        conn.write_all(&r).unwrap();
                    }
                    op if op == xres_major && minor == XRES_QUERY_CLIENT_IDS => {
                        let win = u32::from_ne_bytes([body[4], body[5], body[6], body[7]]);
                        let pid: u32 = if win == win_a { 100 } else { 200 };
                        let mut r = vec![0u8; 48];
                        r[0] = REPLY;
                        r[4..8].copy_from_slice(&4u32.to_ne_bytes());
                        r[44..48].copy_from_slice(&pid.to_ne_bytes());
                        conn.write_all(&r).unwrap();
                    }
                    GET_ATTRIBUTES => {
                        let mut r = vec![0u8; 32];
                        r[0] = REPLY;
                        r[26] = VIEWABLE;
                        conn.write_all(&r).unwrap();
                    }
                    GET_PROPERTY => {
                        let win = u32::from_ne_bytes([body[0], body[1], body[2], body[3]]);
                        let atom = u32::from_ne_bytes([body[4], body[5], body[6], body[7]]);
                        let reply = if atom == atom_map["_NET_SUPPORTING_WM_CHECK"] {
                            make_prop_u32(&[wm_win])
                        } else if atom == atom_map["_NET_WM_NAME"] {
                            make_prop_str("Mutter (Muffin)")
                        } else if atom == atom_map["_NET_CLIENT_LIST"] {
                            make_prop_u32(&[win_a, win_b])
                        } else if atom == atom_map["_NET_CURRENT_DESKTOP"] {
                            make_prop_u32(&[0])
                        } else if atom == atom_map["_NET_WM_DESKTOP"] {
                            make_prop_u32(&[if win == win_a { 0 } else { 1 }])
                        } else {
                            make_prop_u32(&[])
                        };
                        conn.write_all(&reply).unwrap();
                    }
                    _ => panic!("unexpected opcode {opcode}"),
                }
                true
            };

            // Handle initial open + WM check (11 requests: 2 ext + 7 atoms + xres ver + wm check)
            for _ in 0..11 {
                assert!(serve_query(&mut qconn));
            }

            // Accept event connection
            let (mut econn, _) = listener.accept().unwrap();
            let mut ehdr = [0u8; 12];
            recv_exact(&mut econn, &mut ehdr).unwrap();
            econn.write_all(&make_setup(root)).unwrap();
            let mut root_sel = [0u8; 16];
            recv_exact(&mut econn, &mut root_sel).unwrap();
            assert_eq!(root_sel[0], CHANGE_ATTRIBUTES);
            let mut ev_conn = econn;

            // Handle snapshot queries until client closes
            while serve_query(&mut qconn) {}

            // Verify watch requests arrived on the event socket
            let mut watch_buf = [0u8; 16 * 2 + 4];
            let _ = recv_exact(&mut ev_conn, &mut watch_buf);
        });

        let mut backend = X11::connect_socket_path(sock_path.to_str().unwrap())
            .unwrap()
            .expect("should connect");
        assert_eq!(backend.name(), "x11");
        assert!(backend.raw_fd().is_some());

        // Mutter keeps windows mapped: win_a (desktop 0 == current 0) visible, win_b (desktop 1) hidden
        let snap = backend.snapshot().unwrap().expect("snapshot");
        assert_eq!(snap.window_pids, [100, 200].into());
        assert_eq!(snap.visible_pids, [100].into());
        assert_eq!(snap.visible_ids, [0x301u32.to_string()].into());

        backend.close();
        assert!(backend.raw_fd().is_none());

        srv.join().unwrap();
        let _ = fs::remove_file(&sock_path);
    }

    #[test]
    fn fake_x11_rejects_xwayland_and_missing_ewmh() {
        for is_xwayland in [true, false] {
            let sock_path = temp_sock(if is_xwayland { "xwayland" } else { "noewmh" });
            let listener = UnixListener::bind(&sock_path).unwrap();

            let srv = thread::spawn(move || {
                let (mut conn, _) = listener.accept().unwrap();
                let mut setup_hdr = [0u8; 12];
                recv_exact(&mut conn, &mut setup_hdr).unwrap();
                let mut info = vec![0u8; 36];
                info[32..36].copy_from_slice(&0x100u32.to_ne_bytes());
                let mut setup = vec![1, 0, 11, 0, 0, 0, 9, 0];
                setup.extend_from_slice(&info);
                conn.write_all(&setup).unwrap();

                let mut req_hdr = [0u8; 4];
                while recv_exact(&mut conn, &mut req_hdr).is_ok() {
                    let opcode = req_hdr[0];
                    let minor = req_hdr[1];
                    let len_words = u16::from_ne_bytes([req_hdr[2], req_hdr[3]]) as usize;
                    let mut body = vec![0u8; (len_words - 1) * 4];
                    recv_exact(&mut conn, &mut body).unwrap();
                    let mut r = vec![0u8; 32];
                    r[0] = REPLY;
                    match opcode {
                        QUERY_EXTENSION => {
                            let nlen = u16::from_ne_bytes([body[0], body[1]]) as usize;
                            let name = std::str::from_utf8(&body[4..4 + nlen]).unwrap();
                            if name == "X-Resource" {
                                r[8] = 1;
                                r[9] = 140;
                            } else if name == "XWAYLAND" && is_xwayland {
                                r[8] = 1;
                            }
                        }
                        INTERN_ATOM => {
                            r[8..12].copy_from_slice(&1u32.to_ne_bytes());
                        }
                        140 if minor == XRES_QUERY_VERSION => {
                            r[8..10].copy_from_slice(&1u16.to_ne_bytes());
                            r[10..12].copy_from_slice(&2u16.to_ne_bytes());
                        }
                        GET_PROPERTY => {
                            // Empty _NET_SUPPORTING_WM_CHECK
                            r[1] = 0;
                        }
                        _ => {}
                    }
                    conn.write_all(&r).unwrap();
                }
            });

            let err = X11::connect_socket_path(sock_path.to_str().unwrap())
                .err()
                .expect("should reject");
            if is_xwayland {
                assert!(err.contains("Xwayland"), "{err}");
            } else {
                assert!(err.contains("no EWMH window manager"), "{err}");
            }

            srv.join().unwrap();
            let _ = fs::remove_file(&sock_path);
        }
    }
}
