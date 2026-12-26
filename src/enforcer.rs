//! Crash-safe cgroup knob applicator, atomic state persistence, and recovery.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::backend_api::log;
use crate::cgroups::{CgroupOps, Cgroups};
use crate::topology::{NO_CAP, WEIGHT_DEFAULT, WEIGHT_HIDDEN, WEIGHT_VISIBLE};

pub const KNOB_UCLAMP_MAX: &str = "cpu.uclamp.max";
pub const KNOB_WEIGHT: &str = "cpu.weight";

/// Desired cgroup knob values for a single unit or parent sub-slice.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DesiredKnobs {
    pub uclamp_max: Option<String>,
    pub weight: Option<String>,
}

impl DesiredKnobs {
    pub fn both(uclamp_max: impl Into<String>, weight: impl Into<String>) -> Self {
        Self {
            uclamp_max: Some(uclamp_max.into()),
            weight: Some(weight.into()),
        }
    }

    pub fn weight_only(weight: impl Into<String>) -> Self {
        Self {
            uclamp_max: None,
            weight: Some(weight.into()),
        }
    }

    /// Iterate configured `(knob_name, value)` pairs in canonical order (`cpu.uclamp.max`, `cpu.weight`).
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &str)> {
        self.uclamp_max
            .as_deref()
            .map(|v| (KNOB_UCLAMP_MAX, v))
            .into_iter()
            .chain(self.weight.as_deref().map(|v| (KNOB_WEIGHT, v)))
    }
}

impl fmt::Display for DesiredKnobs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("{")?;
        let mut first = true;
        for (k, v) in self.iter() {
            if !first {
                f.write_str(", ")?;
            }
            write!(f, "'{k}': '{v}'")?;
            first = false;
        }
        f.write_str("}")
    }
}

/// Snapshot of daemon status fields persisted alongside `touched` in `state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateInfo {
    pub backend: Option<String>,
    pub cap: Option<String>,
    pub classes: BTreeMap<String, String>,
    pub profile: String,
    pub unmanaged: usize,
}

/// Original cgroup knob values recorded before first modifying a unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TouchedUnit {
    #[serde(rename = "cpu.uclamp.max", skip_serializing_if = "Option::is_none")]
    pub uclamp_max: Option<String>,
    #[serde(rename = "cpu.weight", skip_serializing_if = "Option::is_none")]
    pub weight: Option<String>,
    pub ino: u64,
}

impl TouchedUnit {
    fn iter_knobs(&self) -> impl Iterator<Item = (&'static str, &str)> {
        self.uclamp_max
            .as_deref()
            .map(|v| (KNOB_UCLAMP_MAX, v))
            .into_iter()
            .chain(self.weight.as_deref().map(|v| (KNOB_WEIGHT, v)))
    }
}

/// Full `state.json` schema readable by `aurora-focus status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateFile {
    pub backend: Option<String>,
    pub cap: Option<String>,
    pub classes: BTreeMap<String, String>,
    pub profile: String,
    pub touched: BTreeMap<String, TouchedUnit>,
    pub unmanaged: usize,
}

#[derive(Serialize)]
struct StateDocWithInfo<'a> {
    backend: &'a Option<String>,
    cap: &'a Option<String>,
    classes: &'a BTreeMap<String, String>,
    profile: &'a str,
    touched: &'a BTreeMap<String, TouchedUnit>,
    unmanaged: usize,
}

#[derive(Serialize)]
struct StateDocTouchedOnly<'a> {
    touched: &'a BTreeMap<String, TouchedUnit>,
}

#[derive(Deserialize)]
struct RecoverStateDoc {
    touched: BTreeMap<String, TouchedUnit>,
}

/// Sink for policy decisions emitted by [`crate::controller::Controller`].
pub trait EnforcerSink {
    fn apply(&mut self, desired: &BTreeMap<String, DesiredKnobs>, info: Option<&StateInfo>);
    fn release(&mut self, info: Option<&StateInfo>);
    fn take_fatal_error(&mut self) -> Option<String> {
        None
    }
}

/// Writes cgroup knobs and always persists original values first so `reset` can undo
/// everything after a crash or `SIGKILL`.
#[derive(Debug)]
pub struct Enforcer<C: CgroupOps = Cgroups> {
    cg: C,
    state_path: PathBuf,
    touched: BTreeMap<String, TouchedUnit>,
    info: Option<StateInfo>,
    saved: Option<String>,
    fatal_error: Option<String>,
    #[cfg(test)]
    save_count: usize,
}

impl<C: CgroupOps> Enforcer<C> {
    pub fn new(cgroups: C, state_path: impl Into<PathBuf>) -> Self {
        Self {
            cg: cgroups,
            state_path: state_path.into(),
            touched: BTreeMap::new(),
            info: None,
            saved: None,
            fatal_error: None,
            #[cfg(test)]
            save_count: 0,
        }
    }

    pub fn take_fatal_error(&mut self) -> Option<String> {
        self.fatal_error.take()
    }

    pub fn cgroups(&self) -> &C {
        &self.cg
    }

    pub fn state_path(&self) -> &Path {
        &self.state_path
    }

    pub fn touched(&self) -> &BTreeMap<String, TouchedUnit> {
        &self.touched
    }

    pub fn info(&self) -> Option<&StateInfo> {
        self.info.as_ref()
    }

    #[cfg(test)]
    pub fn clear_saved_cache(&mut self) {
        self.saved = None;
    }

    #[cfg(test)]
    pub fn save_count(&self) -> usize {
        self.save_count
    }

    fn save(&mut self) -> io::Result<()> {
        let doc = match &self.info {
            Some(info) => serde_json::to_string(&StateDocWithInfo {
                backend: &info.backend,
                cap: &info.cap,
                classes: &info.classes,
                profile: &info.profile,
                touched: &self.touched,
                unmanaged: info.unmanaged,
            }),
            None => serde_json::to_string(&StateDocTouchedOnly {
                touched: &self.touched,
            }),
        }
        .map_err(io::Error::other)?;

        if self.saved.as_deref() == Some(doc.as_str()) {
            return Ok(());
        }

        let mut tmp_os = self.state_path.as_os_str().to_os_string();
        tmp_os.push(".tmp");
        let tmp = PathBuf::from(tmp_os);

        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(doc.as_bytes())?;
        drop(file);
        fs::rename(&tmp, &self.state_path)?;
        self.saved = Some(doc);
        #[cfg(test)]
        {
            self.save_count += 1;
        }
        Ok(())
    }

    /// Write `value` if different. Returns `false` only when the unit exists but refused.
    fn set_knob(&self, unit: &str, knob: &str, value: &str) -> bool {
        if self.cg.read(unit, knob).as_deref() == Some(value) {
            return true;
        }
        match self.cg.write(unit, knob, value) {
            Ok(()) => true,
            Err(e) => {
                if self.cg.ident(unit).is_none() {
                    return true;
                }
                log(&format!("{unit}: cannot set {knob}={value}: {e}"));
                false
            }
        }
    }

    fn restore_unit(&self, unit: &str, orig: &TouchedUnit) -> bool {
        if self.cg.ident(unit) != Some(orig.ino) {
            return true;
        }
        let mut ok = true;
        for (knob, value) in orig.iter_knobs() {
            ok &= self.set_knob(unit, knob, value);
        }
        ok
    }

    /// Apply desired knob values for every listed unit and restore all others.
    pub fn apply(&mut self, desired: &BTreeMap<String, DesiredKnobs>, info: Option<&StateInfo>) {
        // Drop stale entries whose cgroup was recreated with a new inode.
        self.touched
            .retain(|unit, orig| self.cg.ident(unit) == Some(orig.ino));

        // Restore units no longer in `desired` first (speed-ups before caps).
        let to_restore: Vec<String> = self
            .touched
            .keys()
            .filter(|u| !desired.contains_key(*u))
            .cloned()
            .collect();
        for unit in to_restore {
            if let Some(orig) = self.touched.get(&unit)
                && self.restore_unit(&unit, orig)
            {
                self.touched.remove(&unit);
            }
        }

        // Speed-ups for already-touched units have their originals on disk already,
        // so lift their caps BEFORE writing state.json (faster uncap + safe if save fails).
        let mut uncapped_early = std::collections::HashSet::new();
        for (unit, knobs) in desired {
            if self.touched.contains_key(unit)
                && knobs.uclamp_max.as_deref().unwrap_or(NO_CAP) == NO_CAP
            {
                for (knob, value) in knobs.iter() {
                    self.set_knob(unit, knob, value);
                }
                uncapped_early.insert(unit.as_str());
            }
        }

        // Snapshot original values for newly touched units before any write.
        for (unit, knobs) in desired {
            if self.touched.contains_key(unit) {
                continue;
            }
            let orig_uclamp = match knobs.uclamp_max {
                Some(_) => match self.cg.read(unit, KNOB_UCLAMP_MAX) {
                    Some(v) => Some(v),
                    None => continue,
                },
                None => None,
            };
            let orig_weight = match knobs.weight {
                Some(_) => match self.cg.read(unit, KNOB_WEIGHT) {
                    Some(v) => Some(v),
                    None => continue,
                },
                None => None,
            };
            let Some(ino) = self.cg.ident(unit) else {
                continue;
            };
            self.touched.insert(
                unit.clone(),
                TouchedUnit {
                    uclamp_max: orig_uclamp,
                    weight: orig_weight,
                    ino,
                },
            );
        }

        self.info = info.cloned();
        if let Err(e) = self.save() {
            let msg = format!("cannot write state file {}: {e}", self.state_path.display());
            log(&msg);
            // Restore every touched unit so nothing remains capped when state cannot persist.
            let all_touched: Vec<String> = self.touched.keys().cloned().collect();
            for unit in all_touched {
                if let Some(orig) = self.touched.get(&unit)
                    && self.restore_unit(&unit, orig)
                {
                    self.touched.remove(&unit);
                }
            }
            self.fatal_error = Some(msg);
            return;
        }

        // Speed-ups first: a window that just appeared should not wait behind caps.
        let mut order: Vec<&str> = desired
            .keys()
            .filter(|u| self.touched.contains_key(*u) && !uncapped_early.contains(u.as_str()))
            .map(String::as_str)
            .collect();
        order.sort_by_key(|&u| desired[u].uclamp_max.as_deref().unwrap_or(NO_CAP) != NO_CAP);

        for unit in order {
            for (knob, value) in desired[unit].iter() {
                self.set_knob(unit, knob, value);
            }
        }
    }

    /// Restore every touched unit to its original values.
    pub fn release(&mut self, info: Option<&StateInfo>) {
        let empty = BTreeMap::new();
        self.apply(&empty, info);
    }

    /// Undo whatever an earlier instance left behind. Returns `false` if any write failed.
    pub fn recover(&mut self) -> bool {
        self.touched = match fs::read_to_string(&self.state_path) {
            Ok(text) => match serde_json::from_str::<RecoverStateDoc>(&text) {
                Ok(doc) => doc.touched,
                Err(e) => {
                    log(&format!(
                        "unreadable state file ({e}); sweeping app.slice instead"
                    ));
                    BTreeMap::new()
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => {
                log(&format!(
                    "unreadable state file ({e}); sweeping app.slice instead"
                ));
                BTreeMap::new()
            }
        };

        let mut ok = true;
        for (unit, orig) in &self.touched {
            ok &= self.restore_unit(unit, orig);
        }

        // Nothing else in the session caps these units, so this catches anything
        // that a lost or corrupt state file would have hidden.
        for unit in self.cg.units(true) {
            if self.touched.contains_key(&unit) {
                continue;
            }
            if let Some(uclamp) = self.cg.read(&unit, KNOB_UCLAMP_MAX)
                && uclamp != NO_CAP
            {
                ok &= self.set_knob(&unit, KNOB_UCLAMP_MAX, NO_CAP);
            }
            if let Some(weight) = self.cg.read(&unit, KNOB_WEIGHT)
                && (weight == WEIGHT_VISIBLE || weight == WEIGHT_HIDDEN)
            {
                ok &= self.set_knob(&unit, KNOB_WEIGHT, WEIGHT_DEFAULT);
            }
        }

        self.touched.clear();
        self.saved = None;
        if let Err(e) = fs::remove_file(&self.state_path)
            && e.kind() != io::ErrorKind::NotFound
        {
            log(&format!(
                "cannot remove state file {}: {e}",
                self.state_path.display()
            ));
        }
        ok
    }
}

impl<C: CgroupOps> EnforcerSink for Enforcer<C> {
    fn apply(&mut self, desired: &BTreeMap<String, DesiredKnobs>, info: Option<&StateInfo>) {
        Enforcer::apply(self, desired, info);
    }

    fn release(&mut self, info: Option<&StateInfo>) {
        Enforcer::release(self, info);
    }

    fn take_fatal_error(&mut self) -> Option<String> {
        Enforcer::take_fatal_error(self)
    }
}

/// No-op enforcer that records desired knob settings without touching cgroups (for `plan`).
#[derive(Debug, Default, Clone)]
pub struct ReadOnlyEnforcer {
    pub desired: BTreeMap<String, DesiredKnobs>,
    pub info: Option<StateInfo>,
}

impl ReadOnlyEnforcer {
    pub fn new() -> Self {
        Self::default()
    }
}

impl EnforcerSink for ReadOnlyEnforcer {
    fn apply(&mut self, desired: &BTreeMap<String, DesiredKnobs>, info: Option<&StateInfo>) {
        self.desired = desired.clone();
        self.info = info.cloned();
    }

    fn release(&mut self, info: Option<&StateInfo>) {
        self.desired.clear();
        self.info = info.cloned();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn failed_state_save_restores_all_touched_units_and_flags_fatal() {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("af-enf-{}-{n}", std::process::id()));
        let cg_root = root.join("cg");
        let state_dir = root.join("state");
        let u1 = cg_root.join("app-one.scope");
        let u2 = cg_root.join("app-two.scope");
        fs::create_dir_all(&u1).unwrap();
        fs::create_dir_all(&u2).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        for u in [&u1, &u2] {
            fs::write(u.join("cpu.uclamp.max"), "max\n").unwrap();
            fs::write(u.join("cpu.weight"), "100\n").unwrap();
        }

        let cg = Cgroups::new(&cg_root, "/app.slice");
        let state_path = state_dir.join("state.json");
        let mut enf = Enforcer::new(cg.clone(), &state_path);

        // Cap app-one, boost app-two.
        let mut desired = BTreeMap::new();
        desired.insert("app-one.scope".to_string(), DesiredKnobs::both("35.06", "25"));
        desired.insert("app-two.scope".to_string(), DesiredKnobs::both("max", "200"));
        enf.apply(&desired, None);
        assert_eq!(cg.read("app-one.scope", KNOB_UCLAMP_MAX).as_deref(), Some("35.06"));
        assert!(enf.take_fatal_error().is_none());

        // Make state_dir unwritable so creating state.json.tmp fails on next save.
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o500)).unwrap();

        // Switch app-one onto screen (speed-up) and cap a brand-new unit -> triggers save failure.
        let u3 = cg_root.join("app-three.scope");
        fs::create_dir_all(&u3).unwrap();
        fs::write(u3.join("cpu.uclamp.max"), "max\n").unwrap();
        fs::write(u3.join("cpu.weight"), "100\n").unwrap();

        let mut next = BTreeMap::new();
        next.insert("app-one.scope".to_string(), DesiredKnobs::both("max", "200"));
        next.insert("app-two.scope".to_string(), DesiredKnobs::both("35.06", "25"));
        next.insert("app-three.scope".to_string(), DesiredKnobs::both("35.06", "25"));
        enf.apply(&next, None);

        // Restore permissions for cleanup before assertions.
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();

        assert!(enf.take_fatal_error().is_some(), "expected fatal_error on failed save");
        // Every unit must be restored to original ("max", "100") — nothing left capped!
        for name in ["app-one.scope", "app-two.scope", "app-three.scope"] {
            assert_eq!(cg.read(name, KNOB_UCLAMP_MAX).as_deref(), Some("max"), "{name}");
            assert_eq!(cg.read(name, KNOB_WEIGHT).as_deref(), Some("100"), "{name}");
        }

        let _ = fs::remove_dir_all(&root);
    }
}
