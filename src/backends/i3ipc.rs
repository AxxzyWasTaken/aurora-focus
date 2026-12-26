//! Sway and i3 backends: the binary `i3-ipc` protocol.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Deserializer};

use super::x11::Display;
use crate::backend_api::{self, Backend, BackendChange, Snapshot, make_snapshot, unix_connect};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const READ_CHUNK_SIZE: usize = 8192;
const MAX_IPC_PAYLOAD: usize = 64 * 1024 * 1024;

pub const MAGIC: &[u8; 6] = b"i3-ipc";
pub const HEADER_SIZE: usize = 14;
pub const SUBSCRIBE: u32 = 2;
pub const GET_TREE: u32 = 4;
pub const EVENT: u32 = 1 << 31;
pub const WORKSPACE: u32 = EVENT;
pub const OUTPUT: u32 = EVENT | 1;
pub const WINDOW: u32 = EVENT | 3;
pub const BINDING: u32 = EVENT | 5;

/// Events subscribed on both Sway and i3.
pub const EVENTS: &[&str] = &["window", "workspace", "output", "binding"];
const SUBSCRIBE_PAYLOAD: &[u8] = br#"["window","workspace","output","binding"]"#;

/// Pack an i3-ipc binary frame: `"i3-ipc"` + u32 length + u32 type + payload.
pub fn pack(kind: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_SIZE + payload.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
    out.extend_from_slice(&kind.to_ne_bytes());
    out.extend_from_slice(payload);
    out
}

/// Unpack a 14-byte i3-ipc header into `(payload_size, message_kind)`.
pub fn unpack_header(data: &[u8]) -> Result<(usize, u32), String> {
    if data.len() < HEADER_SIZE {
        return Err("truncated i3 IPC header".to_string());
    }
    if &data[..6] != MAGIC {
        return Err("not an i3 IPC message".to_string());
    }
    let size = u32::from_ne_bytes([data[6], data[7], data[8], data[9]]) as usize;
    let kind = u32::from_ne_bytes([data[10], data[11], data[12], data[13]]);
    Ok((size, kind))
}

fn de_vec_or_null<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

/// Container node in a Sway / i3 `GET_TREE` reply.
#[derive(Debug, Clone, Deserialize)]
pub struct TreeNode {
    pub id: i64,
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub layout: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub pid: Option<i32>,
    #[serde(default)]
    pub window: Option<u32>,
    #[serde(default)]
    pub visible: Option<bool>,
    #[serde(default, deserialize_with = "de_vec_or_null")]
    pub focus: Vec<i64>,
    #[serde(default, deserialize_with = "de_vec_or_null")]
    pub nodes: Vec<TreeNode>,
    #[serde(default, deserialize_with = "de_vec_or_null")]
    pub floating_nodes: Vec<TreeNode>,
}

/// Window extracted from a Sway / i3 tree along with its visibility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeWindow {
    pub id: i64,
    pub pid: Option<i32>,
    pub window: Option<u32>,
    pub visible: bool,
}

/// Extract every window from a Sway or i3 `GET_TREE` tree with visibility.
///
/// Sway reports `visible` directly on nodes. i3 omits it, so visibility is
/// inferred by following focus order: each output shows its first workspace in
/// focus order, and a tabbed or stacked container shows its focused child
/// (unless focus is currently on a floating window).
pub fn windows(tree: &TreeNode) -> Vec<TreeWindow> {
    fn walk(node: &TreeNode, mut shown: bool, out: &mut Vec<TreeWindow>) {
        let has_pid = node.pid.is_some_and(|p| p != 0);
        let has_win = node.window.is_some_and(|w| w != 0);
        if has_pid || has_win {
            out.push(TreeWindow {
                id: node.id,
                pid: node.pid,
                window: node.window,
                visible: node.visible.unwrap_or(shown),
            });
        }

        let kind = node.kind.as_deref();
        let one = matches!(node.layout.as_deref(), Some("tabbed" | "stacked"))
            || (kind == Some("con")
                && node
                    .nodes
                    .iter()
                    .any(|k| k.kind.as_deref() == Some("workspace")));
        let front = node.focus.first().copied();
        if kind == Some("output") && node.name.as_deref().is_some_and(|n| n.starts_with("__")) {
            shown = false; // the scratchpad
        }

        // The focus may be on a floating window; then every tab counts.
        let front_in_kids = one && front.is_some_and(|f| node.nodes.iter().any(|k| k.id == f));
        for kid in &node.nodes {
            let tucked = front_in_kids && Some(kid.id) != front;
            walk(kid, shown && !tucked, out);
        }
        for kid in &node.floating_nodes {
            walk(kid, shown, out);
        }
    }

    let mut out = Vec::new();
    walk(tree, true, &mut out);
    out
}

#[derive(Deserialize)]
struct SubscribeReply {
    #[serde(default)]
    success: bool,
}

#[derive(Deserialize)]
struct EventChange<'a> {
    #[serde(borrow, default)]
    change: Option<Cow<'a, str>>,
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

fn read_frame_into(sock: &mut UnixStream, buf: &mut Vec<u8>) -> Result<u32, String> {
    let mut hdr = [0u8; HEADER_SIZE];
    recv_exact(sock, &mut hdr).map_err(|e| format!("i3 IPC read header failed: {e}"))?;
    let (size, kind) = unpack_header(&hdr)?;
    if size > MAX_IPC_PAYLOAD {
        return Err("i3 IPC payload too large".to_string());
    }
    buf.resize(size, 0);
    if size > 0 {
        recv_exact(sock, buf).map_err(|e| format!("i3 IPC read payload failed: {e}"))?;
    }
    Ok(kind)
}

fn judge_event(kind: u32, change: Option<&str>) -> BackendChange {
    if kind == WINDOW && matches!(change, Some("new" | "close")) {
        return BackendChange::Rescan;
    }
    if kind == WINDOW && matches!(change, Some("title" | "urgent" | "mark")) {
        return BackendChange::None;
    }
    if kind == WORKSPACE && matches!(change, Some("rename" | "urgent")) {
        return BackendChange::None;
    }
    BackendChange::Refresh
}

#[derive(Clone, Copy)]
enum IpcKind {
    Sway,
    I3,
}

impl IpcKind {
    fn name(self) -> &'static str {
        match self {
            IpcKind::Sway => "sway",
            IpcKind::I3 => "i3",
        }
    }

    fn env_var(self) -> &'static str {
        match self {
            IpcKind::Sway => "SWAYSOCK",
            IpcKind::I3 => "I3SOCK",
        }
    }

    fn candidate_sockets(self, runtime_dir: &str, socket_override: Option<&str>) -> Vec<String> {
        let mut found: Vec<(SystemTime, String)> = Vec::new();
        let (scan_dir, prefix, suffix) = match self {
            IpcKind::Sway => (Path::new(runtime_dir).to_path_buf(), "sway-ipc.", ".sock"),
            IpcKind::I3 => (Path::new(runtime_dir).join("i3"), "ipc-socket.", ""),
        };

        if let Ok(entries) = fs::read_dir(&scan_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                if name_str.len() >= prefix.len() + suffix.len()
                    && name_str.starts_with(prefix)
                    && name_str.ends_with(suffix)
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
}

struct IpcInner {
    kind: IpcKind,
    path: String,
    sock: Option<UnixStream>,
    rest: Vec<u8>,
    read_buf: Vec<u8>,
    query_buf: Vec<u8>,
    display: Option<Display>,
    x11_socket_override: Option<String>,
}

impl IpcInner {
    fn new_unconnected(kind: IpcKind) -> Self {
        Self {
            kind,
            path: String::new(),
            sock: None,
            rest: Vec::with_capacity(4096),
            read_buf: Vec::with_capacity(8192),
            query_buf: Vec::with_capacity(16384),
            display: None,
            x11_socket_override: None,
        }
    }

    fn connect(
        kind: IpcKind,
        runtime_dir: &str,
        socket_override: Option<&str>,
    ) -> Result<Option<Self>, String> {
        for path in kind.candidate_sockets(runtime_dir, socket_override) {
            let mut sock = match unix_connect(&path, CONNECT_TIMEOUT) {
                Ok(s) => s,
                Err(_) => continue,
            };

            let sub = pack(SUBSCRIBE, SUBSCRIBE_PAYLOAD);
            sock.write_all(&sub)
                .map_err(|e| format!("i3 IPC subscribe write failed: {e}"))?;

            let mut reply_buf = Vec::with_capacity(64);
            read_frame_into(&mut sock, &mut reply_buf)?;
            let reply: SubscribeReply = serde_json::from_slice(&reply_buf)
                .map_err(|e| format!("invalid subscribe reply: {e}"))?;
            if !reply.success {
                return Err("subscription refused".to_string());
            }

            sock.set_nonblocking(true)
                .map_err(|e| format!("failed to set non-blocking mode: {e}"))?;

            return Ok(Some(Self {
                kind,
                path,
                sock: Some(sock),
                rest: Vec::with_capacity(4096),
                read_buf: Vec::with_capacity(8192),
                query_buf: Vec::with_capacity(16384),
                display: None,
                x11_socket_override: None,
            }));
        }
        Ok(None)
    }

    fn feed(&mut self, data: &[u8]) -> Result<BackendChange, String> {
        self.rest.extend_from_slice(data);
        let mut need = BackendChange::None;
        let mut offset = 0usize;

        while self.rest.len() - offset >= HEADER_SIZE {
            let (size, kind) = match unpack_header(&self.rest[offset..offset + HEADER_SIZE]) {
                Ok(v) => v,
                Err(e) => {
                    self.rest.clear();
                    return Err(e);
                }
            };
            if size > MAX_IPC_PAYLOAD {
                self.rest.clear();
                return Err("i3 IPC payload too large".to_string());
            }
            let end = offset + HEADER_SIZE + size;
            if self.rest.len() < end {
                break;
            }
            let payload = &self.rest[offset + HEADER_SIZE..end];
            let parsed: EventChange<'_> = match serde_json::from_slice(payload) {
                Ok(ev) => ev,
                Err(e) => {
                    self.rest.clear();
                    return Err(format!("invalid i3 IPC event json: {e}"));
                }
            };
            need = need.stronger(judge_event(kind, parsed.change.as_deref()));
            offset = end;
        }

        if offset > 0 {
            self.rest.drain(..offset);
        }
        Ok(need)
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
                backend_api::log(&format!("{}: bad event stream ({e})", self.kind.name()));
                self.close();
                BackendChange::Lost
            }
        }
    }

    fn x11_pids(&mut self, xids: &[u32]) -> Result<HashMap<u32, Option<i32>>, String> {
        if xids.is_empty() {
            return Ok(HashMap::new());
        }
        let display = self.display.get_or_insert_with(|| {
            match self.x11_socket_override.as_ref() {
                Some(p) => Display::with_socket_path(p.clone()),
                None => Display::new(),
            }
        });
        display.pids(xids)
    }

    fn snapshot(&mut self) -> Result<Option<Snapshot>, String> {
        let mut sock =
            unix_connect(&self.path, CONNECT_TIMEOUT).map_err(|e| format!("{}: {e}", self.path))?;
        let req = pack(GET_TREE, &[]);
        sock.write_all(&req)
            .map_err(|e| format!("GET_TREE write failed: {e}"))?;

        self.query_buf.clear();
        read_frame_into(&mut sock, &mut self.query_buf)?;

        let tree: TreeNode = match std::str::from_utf8(&self.query_buf) {
            Ok(s) => serde_json::from_str(s).map_err(|e| format!("invalid GET_TREE json: {e}"))?,
            Err(_) => {
                let lossy = String::from_utf8_lossy(&self.query_buf);
                serde_json::from_str(&lossy)
                    .map_err(|e| format!("invalid GET_TREE json: {e}"))?
            }
        };

        let found = windows(&tree);
        let xids: Vec<u32> = found
            .iter()
            .filter_map(|w| {
                if w.pid.unwrap_or(0) == 0 {
                    w.window.filter(|&x| x != 0)
                } else {
                    None
                }
            })
            .collect();

        let pids = self.x11_pids(&xids)?;

        Ok(Some(make_snapshot(found.into_iter().map(|w| {
            let pid = w
                .pid
                .filter(|&p| p != 0)
                .or_else(|| w.window.and_then(|x| pids.get(&x).copied().flatten()))
                .unwrap_or(0);
            (w.id.to_string(), pid, w.visible)
        }))))
    }

    fn close(&mut self) {
        self.sock = None;
        if let Some(d) = self.display.as_mut() {
            d.close();
        }
        self.display = None;
    }
}

/// Sway compositor backend (`$SWAYSOCK` / `<runtime_dir>/sway-ipc.*.sock`).
pub struct Sway(IpcInner);

impl Sway {
    pub fn new_unconnected() -> Self {
        Self(IpcInner::new_unconnected(IpcKind::Sway))
    }

    pub fn connect_new(runtime_dir: &str) -> Result<Option<Self>, String> {
        let env_sock = std::env::var(IpcKind::Sway.env_var())
            .ok()
            .filter(|s| !s.is_empty());
        Self::connect_with_socket(runtime_dir, env_sock.as_deref())
    }

    pub fn connect_with_socket(
        runtime_dir: &str,
        socket_override: Option<&str>,
    ) -> Result<Option<Self>, String> {
        Ok(IpcInner::connect(IpcKind::Sway, runtime_dir, socket_override)?.map(Self))
    }

    pub fn feed(&mut self, data: &[u8]) -> Result<BackendChange, String> {
        self.0.feed(data)
    }

    pub fn buffered_len(&self) -> usize {
        self.0.rest.len()
    }
}

impl Backend for Sway {
    fn name(&self) -> &'static str {
        "sway"
    }

    fn raw_fd(&self) -> Option<RawFd> {
        self.0.sock.as_ref().map(AsRawFd::as_raw_fd)
    }

    fn on_readable(&mut self) -> BackendChange {
        self.0.on_readable()
    }

    fn snapshot(&mut self) -> Result<Option<Snapshot>, String> {
        self.0.snapshot()
    }

    fn close(&mut self) {
        self.0.close();
    }
}

/// i3 window manager backend (`$I3SOCK` / `<runtime_dir>/i3/ipc-socket.*`).
pub struct I3(IpcInner);

impl I3 {
    pub fn new_unconnected() -> Self {
        Self(IpcInner::new_unconnected(IpcKind::I3))
    }

    pub fn connect_new(runtime_dir: &str) -> Result<Option<Self>, String> {
        let env_sock = std::env::var(IpcKind::I3.env_var())
            .ok()
            .filter(|s| !s.is_empty());
        Self::connect_with_socket(runtime_dir, env_sock.as_deref())
    }

    pub fn connect_with_socket(
        runtime_dir: &str,
        socket_override: Option<&str>,
    ) -> Result<Option<Self>, String> {
        Ok(IpcInner::connect(IpcKind::I3, runtime_dir, socket_override)?.map(Self))
    }

    pub fn feed(&mut self, data: &[u8]) -> Result<BackendChange, String> {
        self.0.feed(data)
    }

    pub fn buffered_len(&self) -> usize {
        self.0.rest.len()
    }
}

impl Backend for I3 {
    fn name(&self) -> &'static str {
        "i3"
    }

    fn raw_fd(&self) -> Option<RawFd> {
        self.0.sock.as_ref().map(AsRawFd::as_raw_fd)
    }

    fn on_readable(&mut self) -> BackendChange {
        self.0.on_readable()
    }

    fn snapshot(&mut self) -> Result<Option<Snapshot>, String> {
        self.0.snapshot()
    }

    fn close(&mut self) {
        self.0.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::collections::HashSet;
    use std::os::unix::net::UnixListener;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::thread;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        let n = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        p.push(format!("af-ipc-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn con(
        cid: i64,
        kind: &str,
        nodes: Vec<Value>,
        floating: Vec<Value>,
        layout: &str,
        focus: Option<Vec<i64>>,
        extra: Value,
    ) -> Value {
        let default_focus: Vec<i64> = nodes
            .iter()
            .chain(floating.iter())
            .map(|n| n["id"].as_i64().unwrap())
            .collect();
        let mut obj = json!({
            "id": cid,
            "type": kind,
            "layout": layout,
            "nodes": nodes,
            "floating_nodes": floating,
            "name": format!("n{cid}"),
            "focus": focus.unwrap_or(default_focus),
        });
        if let Some(map) = extra.as_object() {
            for (k, v) in map {
                obj[k] = v.clone();
            }
        }
        obj
    }

    fn seen(tree_val: Value) -> HashSet<i64> {
        let tree: TreeNode = serde_json::from_value(tree_val).unwrap();
        windows(&tree)
            .into_iter()
            .filter(|w| w.visible)
            .map(|w| w.id)
            .collect()
    }

    fn i3_output(workspaces: Vec<Value>, front: Option<i64>, name: &str) -> Value {
        let content = con(
            90,
            "con",
            workspaces,
            vec![],
            "splith",
            front.map(|f| vec![f]),
            json!({}),
        );
        con(
            91,
            "output",
            vec![
                con(
                    92,
                    "dockarea",
                    vec![con(93, "con", vec![], vec![], "splith", None, json!({"window": 93}))],
                    vec![],
                    "dockarea",
                    None,
                    json!({}),
                ),
                content,
            ],
            vec![],
            "output",
            Some(vec![90, 92]),
            json!({"name": name}),
        )
    }

    #[test]
    fn sway_tree_visibility() {
        let tree_val = con(
            1,
            "root",
            vec![con(
                2,
                "output",
                vec![
                    con(
                        3,
                        "workspace",
                        vec![
                            con(4, "con", vec![], vec![], "splith", None, json!({"pid": 10, "visible": true})),
                            con(5, "con", vec![], vec![], "splith", None, json!({"pid": 11, "visible": false})),
                        ],
                        vec![],
                        "splith",
                        None,
                        json!({}),
                    ),
                    con(
                        6,
                        "workspace",
                        vec![con(7, "con", vec![], vec![], "splith", None, json!({"pid": 12, "visible": false}))],
                        vec![con(8, "floating_con", vec![], vec![], "splith", None, json!({"pid": 13, "visible": true}))],
                        "splith",
                        None,
                        json!({}),
                    ),
                ],
                vec![],
                "splith",
                None,
                json!({}),
            )],
            vec![],
            "splith",
            None,
            json!({}),
        );

        let tree: TreeNode = serde_json::from_value(tree_val.clone()).unwrap();
        let all: HashSet<i64> = windows(&tree).into_iter().map(|w| w.id).collect();
        assert_eq!(all, [4, 5, 7, 8].into());
        assert_eq!(seen(tree_val), [4, 8].into());
    }

    #[test]
    fn i3_tree_focus_tabs_floating_and_scratchpad() {
        // Front workspace
        let out = i3_output(
            vec![
                con(10, "workspace", vec![con(11, "con", vec![], vec![], "splith", None, json!({"window": 1}))], vec![], "splith", None, json!({})),
                con(20, "workspace", vec![con(21, "con", vec![], vec![], "splith", None, json!({"window": 2}))], vec![], "splith", None, json!({})),
            ],
            Some(20),
            "eDP-1",
        );
        assert_eq!(seen(con(1, "root", vec![out], vec![], "splith", None, json!({}))), [93, 21].into());

        // Tabs and stacking
        for layout in ["tabbed", "stacked"] {
            let ws = con(
                10,
                "workspace",
                vec![
                    con(11, "con", vec![], vec![], "splith", None, json!({"window": 1})),
                    con(
                        12,
                        "con",
                        vec![
                            con(13, "con", vec![], vec![], "splith", None, json!({"window": 3})),
                            con(
                                14,
                                "con",
                                vec![
                                    con(15, "con", vec![], vec![], "splith", None, json!({"window": 5})),
                                    con(16, "con", vec![], vec![], "splith", None, json!({"window": 6})),
                                ],
                                vec![],
                                "splith",
                                None,
                                json!({}),
                            ),
                        ],
                        vec![],
                        layout,
                        Some(vec![14, 13]),
                        json!({}),
                    ),
                ],
                vec![],
                "splith",
                None,
                json!({}),
            );
            assert_eq!(
                seen(con(1, "root", vec![i3_output(vec![ws], None, "eDP-1")], vec![], "splith", None, json!({}))),
                [93, 11, 15, 16].into()
            );
        }

        // Focus on a floating window hides no tab
        let ws = con(
            10,
            "workspace",
            vec![
                con(11, "con", vec![], vec![], "splith", None, json!({"window": 1})),
                con(12, "con", vec![], vec![], "splith", None, json!({"window": 2})),
            ],
            vec![con(
                13,
                "floating_con",
                vec![con(14, "con", vec![], vec![], "splith", None, json!({"window": 4}))],
                vec![],
                "splith",
                None,
                json!({}),
            )],
            "tabbed",
            Some(vec![13, 12, 11]),
            json!({}),
        );
        assert_eq!(
            seen(con(1, "root", vec![i3_output(vec![ws], None, "eDP-1")], vec![], "splith", None, json!({}))),
            [93, 11, 12, 14].into()
        );

        // Scratchpad (__i3) is never visible
        let ws = con(
            10,
            "workspace",
            vec![],
            vec![con(
                11,
                "floating_con",
                vec![con(12, "con", vec![], vec![], "splith", None, json!({"window": 2}))],
                vec![],
                "splith",
                None,
                json!({}),
            )],
            "splith",
            None,
            json!({}),
        );
        assert_eq!(
            seen(con(1, "root", vec![i3_output(vec![ws], None, "__i3")], vec![], "splith", None, json!({}))),
            HashSet::new()
        );
    }

    #[test]
    fn framing_chunking_and_event_classification() {
        let hdr = pack(GET_TREE, &[]);
        let mut expected = Vec::from(*MAGIC);
        expected.extend_from_slice(&0u32.to_ne_bytes());
        expected.extend_from_slice(&4u32.to_ne_bytes());
        assert_eq!(hdr, expected);

        let ev = |kind: u32, change: &str| {
            pack(kind, format!(r#"{{"change":"{change}"}}"#).as_bytes())
        };

        // Event classification table
        let cases = [
            (WINDOW, "new", BackendChange::Rescan),
            (WINDOW, "close", BackendChange::Rescan),
            (WINDOW, "move", BackendChange::Refresh),
            (WINDOW, "focus", BackendChange::Refresh),
            (WINDOW, "fullscreen_mode", BackendChange::Refresh),
            (WINDOW, "floating", BackendChange::Refresh),
            (WINDOW, "title", BackendChange::None),
            (WINDOW, "urgent", BackendChange::None),
            (WINDOW, "mark", BackendChange::None),
            (WORKSPACE, "focus", BackendChange::Refresh),
            (WORKSPACE, "move", BackendChange::Refresh),
            (WORKSPACE, "rename", BackendChange::None),
            (OUTPUT, "unspecified", BackendChange::Refresh),
            (BINDING, "run", BackendChange::Refresh),
        ];
        let mut sway = Sway::new_unconnected();
        for (kind, change, want) in cases {
            assert_eq!(sway.feed(&ev(kind, change)).unwrap(), want, "{change}");
        }

        // Strongest wins within one read
        let mut batch = ev(WINDOW, "move");
        batch.extend_from_slice(&ev(WINDOW, "title"));
        assert_eq!(sway.feed(&batch).unwrap(), BackendChange::Refresh);

        let mut msgs = Vec::new();
        for (kind, change) in [
            (WINDOW, "title"),
            (WORKSPACE, "focus"),
            (WINDOW, "new"),
            (WINDOW, "title"),
        ] {
            msgs.extend_from_slice(&ev(kind, change));
        }
        assert_eq!(sway.feed(&msgs).unwrap(), BackendChange::Rescan);

        // Split across arbitrary chunk sizes (1..=19 bytes)
        for step in 1..=19 {
            let mut b = Sway::new_unconnected();
            let mut strongest = BackendChange::None;
            for chunk in msgs.chunks(step) {
                strongest = strongest.stronger(b.feed(chunk).unwrap());
            }
            assert_eq!(strongest, BackendChange::Rescan, "step {step}");
            assert_eq!(b.buffered_len(), 0);
        }

        // Realistic Sway window event with nested container payload
        let full_window_ev = pack(
            WINDOW,
            br#"{"change":"new","container":{"id":42,"name":"foot","pid":1234,"nodes":[],"rect":{"x":0,"y":0}}}"#,
        );
        assert_eq!(sway.feed(&full_window_ev).unwrap(), BackendChange::Rescan);

        // Garbage magic
        assert!(Sway::new_unconnected().feed(b"HTTP/1.1 400 Bad Request").is_err());
    }

    #[test]
    fn fake_sway_socket_roundtrip_and_garbage() {
        let runtime = temp_dir("sway");
        let sock_path = runtime.join("sway-ipc.1001.77.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let garbage = Arc::new(AtomicBool::new(false));
        let garbage_t = Arc::clone(&garbage);

        let srv = thread::spawn(move || {
            let mut ev_conn: Option<UnixStream> = None;
            for stream in listener.incoming().flatten() {
                let mut conn = stream;
                let mut hdr = [0u8; HEADER_SIZE];
                if recv_exact(&mut conn, &mut hdr).is_err() {
                    break;
                }
                let (size, kind) = unpack_header(&hdr).unwrap();
                let mut body = vec![0u8; size];
                if size > 0 {
                    recv_exact(&mut conn, &mut body).unwrap();
                }
                if kind == SUBSCRIBE {
                    assert_eq!(body, SUBSCRIBE_PAYLOAD);
                    conn.write_all(&pack(SUBSCRIBE, br#"{"success":true}"#))
                        .unwrap();
                    // Send a chunked workspace focus event, then garbage
                    let frame = pack(WORKSPACE, br#"{"change":"focus"}"#);
                    for chunk in frame.chunks(5) {
                        conn.write_all(chunk).unwrap();
                    }
                    ev_conn = Some(conn);
                } else if kind == GET_TREE {
                    if garbage_t.load(Ordering::SeqCst) {
                        conn.write_all(b"garbage-garbage").unwrap();
                    } else {
                        let tree = br#"{"id":1,"type":"root","nodes":[{"id":2,"type":"output","nodes":[{"id":3,"type":"workspace","nodes":[{"id":4,"type":"con","pid":100,"visible":true},{"id":7,"type":"con","pid":200,"visible":false}]}]}]}"#;
                        conn.write_all(&pack(GET_TREE, tree)).unwrap();
                    }
                }
                if garbage_t.load(Ordering::SeqCst)
                    && let Some(mut ec) = ev_conn.take()
                {
                    let _ = ec.write_all(b"this is not i3 IPC at all");
                    break;
                }
            }
        });

        let mut backend = Sway::connect_with_socket(runtime.to_str().unwrap(), None)
            .unwrap()
            .expect("should connect");
        assert_eq!(backend.name(), "sway");
        assert!(backend.raw_fd().is_some());

        let snap = backend.snapshot().unwrap().unwrap();
        assert_eq!(snap.window_pids, [100, 200].into());
        assert_eq!(snap.visible_pids, [100].into());
        assert_eq!(snap.visible_ids, ["4".to_string()].into());

        // Chunked workspace focus event -> Refresh
        let mut saw_refresh = false;
        for _ in 0..20 {
            thread::sleep(Duration::from_millis(5));
            if backend.on_readable() == BackendChange::Refresh {
                saw_refresh = true;
                break;
            }
        }
        assert!(saw_refresh);

        // Trigger garbage GET_TREE + garbage event stream
        garbage.store(true, Ordering::SeqCst);
        assert!(backend.snapshot().is_err());

        let mut saw_lost = false;
        for _ in 0..20 {
            thread::sleep(Duration::from_millis(5));
            if backend.on_readable() == BackendChange::Lost {
                saw_lost = true;
                break;
            }
        }
        assert!(saw_lost);
        assert!(backend.raw_fd().is_none());

        srv.join().unwrap();
        let _ = fs::remove_dir_all(&runtime);
    }

    #[test]
    fn i3_discovers_i3_subdirectory_socket() {
        let runtime = temp_dir("i3");
        let i3_dir = runtime.join("i3");
        fs::create_dir_all(&i3_dir).unwrap();
        let sock_path = i3_dir.join("ipc-socket.77");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let srv = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut hdr = [0u8; HEADER_SIZE];
            recv_exact(&mut conn, &mut hdr).unwrap();
            let (size, kind) = unpack_header(&hdr).unwrap();
            assert_eq!(kind, SUBSCRIBE);
            let mut body = vec![0u8; size];
            recv_exact(&mut conn, &mut body).unwrap();
            conn.write_all(&pack(SUBSCRIBE, br#"{"success":true}"#))
                .unwrap();
            thread::sleep(Duration::from_millis(20));
        });

        let mut backend = I3::connect_with_socket(runtime.to_str().unwrap(), None)
            .unwrap()
            .expect("should connect to i3");
        assert_eq!(backend.name(), "i3");
        assert!(backend.raw_fd().is_some());
        backend.close();
        assert!(backend.raw_fd().is_none());

        srv.join().unwrap();
        let _ = fs::remove_dir_all(&runtime);
    }

    #[test]
    fn i3_resolves_x11_pids_via_display() {
        let runtime = temp_dir("i3-x11");
        let i3_dir = runtime.join("i3");
        fs::create_dir_all(&i3_dir).unwrap();
        let i3_sock = i3_dir.join("ipc-socket.77");
        let x11_sock = runtime.join("X99");

        let i3_listener = UnixListener::bind(&i3_sock).unwrap();
        let x11_listener = UnixListener::bind(&x11_sock).unwrap();

        let i3_srv = thread::spawn(move || {
            for stream in i3_listener.incoming().flatten() {
                let mut conn = stream;
                let mut hdr = [0u8; HEADER_SIZE];
                if recv_exact(&mut conn, &mut hdr).is_err() {
                    break;
                }
                let (size, kind) = unpack_header(&hdr).unwrap();
                let mut body = vec![0u8; size];
                if size > 0 {
                    recv_exact(&mut conn, &mut body).unwrap();
                }
                if kind == SUBSCRIBE {
                    conn.write_all(&pack(SUBSCRIBE, br#"{"success":true}"#))
                        .unwrap();
                } else if kind == GET_TREE {
                    let tree = br#"{"id":1,"type":"root","nodes":[{"id":2,"type":"output","name":"eDP-1","nodes":[{"id":3,"type":"con","focus":[4,6],"nodes":[{"id":4,"type":"workspace","nodes":[{"id":5,"type":"con","window":1001}]},{"id":6,"type":"workspace","nodes":[{"id":7,"type":"con","window":1002}]}]}]}]}"#;
                    conn.write_all(&pack(GET_TREE, tree)).unwrap();
                    break;
                }
            }
        });

        let x11_srv = thread::spawn(move || {
            use super::super::x11::*;
            let (mut conn, _) = x11_listener.accept().unwrap();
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
                match opcode {
                    QUERY_EXTENSION => {
                        let nlen = u16::from_ne_bytes([body[0], body[1]]) as usize;
                        let name = std::str::from_utf8(&body[4..4 + nlen]).unwrap();
                        let mut r = vec![0u8; 32];
                        r[0] = REPLY;
                        if name == "X-Resource" {
                            r[8] = 1;
                            r[9] = 140;
                        }
                        conn.write_all(&r).unwrap();
                    }
                    INTERN_ATOM => {
                        let mut r = vec![0u8; 32];
                        r[0] = REPLY;
                        r[8..12].copy_from_slice(&1u32.to_ne_bytes());
                        conn.write_all(&r).unwrap();
                    }
                    140 if minor == XRES_QUERY_VERSION => {
                        let mut r = vec![0u8; 32];
                        r[0] = REPLY;
                        r[8..10].copy_from_slice(&1u16.to_ne_bytes());
                        r[10..12].copy_from_slice(&2u16.to_ne_bytes());
                        conn.write_all(&r).unwrap();
                    }
                    140 if minor == XRES_QUERY_CLIENT_IDS => {
                        let win = u32::from_ne_bytes([body[4], body[5], body[6], body[7]]);
                        let pid: u32 = if win == 1001 { 501 } else { 502 };
                        let mut r = vec![0u8; 48];
                        r[0] = REPLY;
                        r[4..8].copy_from_slice(&4u32.to_ne_bytes());
                        r[44..48].copy_from_slice(&pid.to_ne_bytes());
                        conn.write_all(&r).unwrap();
                    }
                    _ => panic!("unexpected opcode {opcode}"),
                }
            }
        });

        let mut backend = I3::connect_with_socket(runtime.to_str().unwrap(), None)
            .unwrap()
            .expect("should connect to i3");
        backend.0.x11_socket_override = Some(x11_sock.to_str().unwrap().to_string());

        let snap = backend.snapshot().unwrap().unwrap();
        assert_eq!(snap.window_pids, [501, 502].into());
        assert_eq!(snap.visible_pids, [501].into());
        assert_eq!(snap.visible_ids, ["5".to_string()].into());

        backend.close();
        i3_srv.join().unwrap();
        x11_srv.join().unwrap();
        let _ = fs::remove_dir_all(&runtime);
    }
}
