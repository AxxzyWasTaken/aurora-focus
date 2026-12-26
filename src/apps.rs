//! Window-process to systemd-unit tracking across process trees and tray lifetimes.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::cgroups::Cgroups;
use crate::procfs::Proc;

/// A window-owning process and all steerable units occupied by it or its descendants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    pub pid: i32,
    pub start: u64,
    /// Unit of the window's own process, if inside `app.slice`.
    pub home: Option<String>,
    /// `unit -> cgroup inode`.
    pub units: BTreeMap<String, u64>,
}

impl App {
    pub fn new(pid: i32, start: u64) -> Self {
        Self {
            pid,
            start,
            home: None,
            units: BTreeMap::new(),
        }
    }
}

/// Tracks which units each window process and its descendants occupy.
///
/// An app is remembered after its last window closes, for as long as its units
/// exist: closed to the tray is hidden too. Units that never had a window are
/// never considered.
#[derive(Debug, Clone)]
pub struct Apps {
    cg: Cgroups,
    proc: Proc,
    apps: HashMap<i32, App>,
}

impl Apps {
    pub fn new(cgroups: Cgroups, proc: Proc) -> Self {
        Self {
            cg: cgroups,
            proc,
            apps: HashMap::new(),
        }
    }

    pub fn apps(&self) -> &HashMap<i32, App> {
        &self.apps
    }

    /// The nearest ancestor-or-self of `pid` matching `is_root`, caching `/proc/<pid>/stat` in `stats`.
    pub fn owner_of_with<F>(
        &self,
        mut pid: i32,
        is_root: F,
        stats: &mut HashMap<i32, Option<(i32, u64)>>,
    ) -> Option<i32>
    where
        F: Fn(i32) -> bool,
    {
        let mut seen = Vec::with_capacity(8);
        while pid > 1 && !seen.contains(&pid) {
            if is_root(pid) {
                return Some(pid);
            }
            seen.push(pid);
            let stat = *stats.entry(pid).or_insert_with(|| self.proc.stat(pid));
            pid = stat?.0;
        }
        None
    }

    /// The nearest ancestor-or-self of `pid` in `roots`, or `None`.
    pub fn owner_of(&self, pid: i32, roots: &HashSet<i32>) -> Option<i32> {
        let mut stats = HashMap::new();
        self.owner_of_with(pid, |p| roots.contains(&p), &mut stats)
    }

    /// The nearest ancestor-or-self of `pid` among tracked apps, or `None`.
    pub fn owner_of_app(&self, pid: i32) -> Option<i32> {
        let mut stats = HashMap::new();
        self.owner_of_with(pid, |p| self.apps.contains_key(&p), &mut stats)
    }

    /// `true` when a rescan is needed even though no window came or went.
    pub fn is_stale(&self, window_pids: &HashSet<i32>) -> bool {
        window_pids.iter().any(|&pid| {
            let Some(app) = self.apps.get(&pid) else {
                return true;
            };
            let current_home = self.proc.pid_unit(pid, &self.cg);
            app.home != current_home
        })
    }

    /// Rebuild `pid -> units` mappings from `/proc` and `app.slice`.
    pub fn rescan(&mut self, window_pids: &HashSet<i32>) {
        let mut stats: HashMap<i32, Option<(i32, u64)>> =
            HashMap::with_capacity(self.apps.len() + window_pids.len());
        let mut candidates: Vec<i32> = Vec::with_capacity(self.apps.len() + window_pids.len());
        candidates.extend(self.apps.keys().copied());
        for &pid in window_pids {
            if !self.apps.contains_key(&pid) {
                candidates.push(pid);
            }
        }

        let mut next_apps: HashMap<i32, App> = HashMap::with_capacity(candidates.len());
        let mut alive: HashSet<i32> = HashSet::with_capacity(candidates.len());

        for pid in candidates {
            let st = self.proc.stat(pid);
            stats.insert(pid, st);
            let old = self.apps.remove(&pid);
            let Some((_, start)) = st else {
                if let Some(old_app) = old {
                    next_apps.insert(pid, old_app);
                }
                continue;
            };
            let mut app = match old {
                Some(old_app) if old_app.start == start => old_app,
                _ => App::new(pid, start),
            };
            app.home = self.proc.pid_unit(pid, &self.cg);
            next_apps.insert(pid, app);
            alive.insert(pid);
        }

        let mut found: HashMap<i32, HashSet<String>> = HashMap::with_capacity(alive.len());
        for &pid in &alive {
            let mut set = HashSet::new();
            if let Some(home) = &next_apps[&pid].home {
                set.insert(home.clone());
            }
            found.insert(pid, set);
        }

        for unit in self.cg.units(false) {
            for pid in self.cg.pids(&unit) {
                if let Some(owner) = self.owner_of_with(pid, |p| alive.contains(&p), &mut stats)
                    && let Some(set) = found.get_mut(&owner)
                {
                    set.insert(unit.clone());
                }
            }
        }

        let mut final_apps = HashMap::with_capacity(next_apps.len());
        for (pid, mut app) in next_apps {
            let mut resolved = BTreeMap::new();
            // Keep units whose processes outlived the one that had the window.
            for (u, old_ino) in &app.units {
                if self.cg.ident(u) == Some(*old_ino) {
                    resolved.insert(u.clone(), *old_ino);
                }
            }
            for u in found.remove(&pid).unwrap_or_default() {
                if !resolved.contains_key(&u)
                    && let Some(ino) = self.cg.ident(&u)
                {
                    resolved.insert(u, ino);
                }
            }
            app.units = resolved;
            if !app.units.is_empty() || window_pids.contains(&pid) {
                final_apps.insert(pid, app);
            }
        }
        self.apps = final_apps;
    }
}
