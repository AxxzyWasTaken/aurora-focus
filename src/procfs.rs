//! Lightweight `/proc` reader for process lineage (`stat`) and cgroup v2 membership.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::cgroups::Cgroups;

pub const DEFAULT_PROC_ROOT: &str = "/proc";

/// Reader for `/proc/<pid>/stat` and `/proc/<pid>/cgroup`.
#[derive(Debug, Clone)]
pub struct Proc {
    root: PathBuf,
}

impl Proc {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn system() -> Self {
        Self::new(DEFAULT_PROC_ROOT)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Return `(ppid, starttime)` for `pid`, or `None` when the process is gone.
    pub fn stat(&self, pid: i32) -> Option<(i32, u64)> {
        if pid <= 0 {
            return None;
        }
        let path = self.pid_file(pid, "stat");
        let mut file = File::open(&path).ok()?;
        let mut stack = [0u8; 512];
        let mut filled = 0usize;
        loop {
            match file.read(&mut stack[filled..]) {
                Ok(0) => return parse_stat(&stack[..filled]),
                Ok(n) => {
                    filled += n;
                    if filled == stack.len() {
                        let mut buf = Vec::with_capacity(1024);
                        buf.extend_from_slice(&stack);
                        file.read_to_end(&mut buf).ok()?;
                        return parse_stat(&buf);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
    }

    /// Return the cgroup v2 path (after `0::`) for `pid`, or `None`.
    pub fn cgroup(&self, pid: i32) -> Option<String> {
        if pid <= 0 {
            return None;
        }
        let path = self.pid_file(pid, "cgroup");
        let mut file = File::open(&path).ok()?;
        let mut stack = [0u8; 512];
        let mut filled = 0usize;
        loop {
            match file.read(&mut stack[filled..]) {
                Ok(0) => return parse_cgroup(&stack[..filled]),
                Ok(n) => {
                    filled += n;
                    if filled == stack.len() {
                        let mut buf = Vec::with_capacity(1024);
                        buf.extend_from_slice(&stack);
                        file.read_to_end(&mut buf).ok()?;
                        return parse_cgroup(&buf);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
    }

    /// Convenience helper: resolve `pid`'s cgroup path directly to its steerable app unit.
    pub fn pid_unit(&self, pid: i32, cgroups: &Cgroups) -> Option<String> {
        let cg = self.cgroup(pid)?;
        cgroups.unit_of(&cg).map(str::to_owned)
    }

    fn pid_file(&self, pid: i32, leaf: &str) -> PathBuf {
        let mut p = PathBuf::with_capacity(self.root.as_os_str().len() + 24);
        p.push(&self.root);
        p.push(pid.to_string());
        p.push(leaf);
        p
    }
}

fn parse_stat(data: &[u8]) -> Option<(i32, u64)> {
    let close = data.iter().rposition(|&b| b == b')')?;
    let mut fields = data[close + 1..]
        .split(|b| b.is_ascii_whitespace())
        .filter(|s| !s.is_empty());
    // Index 0 = state, index 1 = ppid, index 19 = starttime.
    let _state = fields.next()?;
    let ppid_bytes = fields.next()?;
    let ppid = std::str::from_utf8(ppid_bytes).ok()?.parse::<i32>().ok()?;
    let start_bytes = fields.nth(17)?; // 1 + 1 + 17 = index 19
    let start = std::str::from_utf8(start_bytes).ok()?.parse::<u64>().ok()?;
    Some((ppid, start))
}

fn parse_cgroup(data: &[u8]) -> Option<String> {
    for line in data.split(|&b| b == b'\n') {
        if let Some(rest) = line.strip_prefix(b"0::") {
            let s = std::str::from_utf8(rest).ok()?;
            return Some(s.trim_end_matches('\n').to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_stat_with_nested_parens() {
        let line = format!("200 (a (b) c) S 1 {}9999 0 0\n", "0 ".repeat(17));
        assert_eq!(parse_stat(line.as_bytes()), Some((1, 9999)));
    }

    #[test]
    fn parse_cgroup_v2_line() {
        let content = b"1:name=systemd:/foo\n0::/user.slice/user-1001.slice/app.slice/app-x.scope\n";
        assert_eq!(
            parse_cgroup(content).as_deref(),
            Some("/user.slice/user-1001.slice/app.slice/app-x.scope")
        );
    }
}
