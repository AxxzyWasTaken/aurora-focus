//! Pure policy state machine: combines profile, visibility, audio, and sustained load.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::apps::Apps;
use crate::audio::AudioClient;
use crate::backend_api::{Snapshot, log};
use crate::cgroups::{Cgroups, unescape_unit};
use crate::enforcer::{DesiredKnobs, Enforcer, EnforcerSink, StateInfo};
use crate::load::LoadTracker;
use crate::procfs::Proc;
use crate::topology::{
    AUDIO, BALANCED, CAPPED, ENTER_CORES, EXIT_MARGIN, NO_CAP, PERFORMANCE, PROMOTED, Topology,
    VISIBLE, WEIGHT_HIDDEN, WEIGHT_VISIBLE, normalize_profile,
};

pub type ClockFn = Box<dyn Fn() -> f64 + Send>;

/// All scheduling policy decisions, decoupled from any event loop.
///
/// The caller feeds in profile, window visibility, audio, and 1 s ticks, and queries
/// [`Controller::enforcing`], [`Controller::wants_audio`], and [`Controller::wants_tick`]
/// to know what watchers to keep running.
pub struct Controller<E: EnforcerSink = Enforcer> {
    cg: Cgroups,
    enforcer: E,
    apps: Apps,
    proc: Proc,
    topology: Option<Topology>,
    runtime_dir: PathBuf,
    clock: ClockFn,
    profile: &'static str,
    backend: Option<String>,
    snap: Option<Snapshot>,
    audio: Option<HashSet<AudioClient>>,
    classes: BTreeMap<String, &'static str>,
    load: LoadTracker,
}

impl<E: EnforcerSink> Controller<E> {
    /// Create a controller driven by a monotonic clock starting at creation time.
    pub fn new(
        cgroups: Cgroups,
        proc: Proc,
        enforcer: E,
        topology: Option<Topology>,
        runtime_dir: impl Into<PathBuf>,
    ) -> Self {
        let epoch = Instant::now();
        Self::with_clock(
            cgroups,
            proc,
            enforcer,
            topology,
            runtime_dir,
            Box::new(move || epoch.elapsed().as_secs_f64()),
        )
    }

    /// Create a controller with a caller-supplied clock (e.g. deterministic tests).
    pub fn with_clock(
        cgroups: Cgroups,
        proc: Proc,
        enforcer: E,
        topology: Option<Topology>,
        runtime_dir: impl Into<PathBuf>,
        clock: ClockFn,
    ) -> Self {
        let exit_cores = topology.as_ref().map_or(0.0, |t| {
            ENTER_CORES * EXIT_MARGIN * f64::from(t.e_capacity) / f64::from(t.p_capacity)
        });
        let apps = Apps::new(cgroups.clone(), proc.clone());
        Self {
            cg: cgroups,
            enforcer,
            apps,
            proc,
            topology,
            runtime_dir: runtime_dir.into(),
            clock,
            profile: PERFORMANCE,
            backend: None,
            snap: None,
            audio: None,
            classes: BTreeMap::new(),
            load: LoadTracker::new(exit_cores),
        }
    }

    pub fn cgroups(&self) -> &Cgroups {
        &self.cg
    }

    pub fn enforcer(&self) -> &E {
        &self.enforcer
    }

    pub fn enforcer_mut(&mut self) -> &mut E {
        &mut self.enforcer
    }

    pub fn apps(&self) -> &Apps {
        &self.apps
    }

    pub fn topology(&self) -> Option<&Topology> {
        self.topology.as_ref()
    }

    pub fn runtime_dir(&self) -> &Path {
        &self.runtime_dir
    }

    pub fn profile(&self) -> &'static str {
        self.profile
    }

    pub fn backend(&self) -> Option<&str> {
        self.backend.as_deref()
    }

    pub fn set_backend(&mut self, name: Option<String>) {
        self.backend = name;
    }

    pub fn audio(&self) -> Option<&HashSet<AudioClient>> {
        self.audio.as_ref()
    }

    pub fn classes(&self) -> &BTreeMap<String, &'static str> {
        &self.classes
    }

    pub fn load(&self) -> &LoadTracker {
        &self.load
    }

    pub fn enforcing(&self) -> bool {
        self.topology.is_some() && self.profile != PERFORMANCE
    }

    pub fn wants_audio(&self) -> bool {
        self.enforcing() && self.classes.values().any(|&c| c != VISIBLE)
    }

    pub fn wants_tick(&self) -> bool {
        self.profile == BALANCED
            && self.classes.values().any(|&c| c == CAPPED || c == PROMOTED)
    }

    /// Update the active power profile. Returns `true` when the normalized profile changed.
    pub fn set_profile(&mut self, name: Option<&str>) -> bool {
        let profile = normalize_profile(name);
        if profile == self.profile {
            return false;
        }
        self.profile = profile;
        if !self.enforcing() {
            self.release();
        } else if self.snap.is_some() {
            self.reconcile();
        }
        true
    }

    /// Update the set of clients with running audio streams (`None` = audio state unknown).
    pub fn set_audio(&mut self, clients: Option<HashSet<AudioClient>>) {
        if clients != self.audio {
            self.audio = clients;
            if self.enforcing() && self.snap.is_some() {
                self.reconcile();
            }
        }
    }

    /// Apply a new window visibility snapshot from the active compositor backend.
    pub fn set_snapshot(&mut self, snap: Snapshot, rescan: bool) {
        if rescan || self.apps.is_stale(&snap.window_pids) {
            self.apps.rescan(&snap.window_pids);
        }
        self.snap = Some(snap);
        self.reconcile();
    }

    /// Restore everything until the next snapshot.
    pub fn release(&mut self) {
        self.snap = None;
        self.classes.clear();
        self.load.clear();
        let info = self.info();
        self.enforcer.release(Some(&info));
    }

    /// Sample sustained CPU usage on tracked hidden units and reconcile on state flips.
    pub fn tick(&mut self) {
        let now = (self.clock)();
        let cg = &self.cg;
        let changed = self.load.sample(now, |unit| cg.cpu_usage_us(unit));
        if !changed.is_empty() {
            for unit in &changed {
                let msg = if self.load.is_promoted(unit) {
                    "sustained load, cap lifted"
                } else {
                    "cooled down, capped again"
                };
                log(&format!("{unit}: {msg}"));
            }
            self.reconcile();
        }
    }

    /// Units that hold a playing audio client, plus every unit of its app.
    fn audio_units(&self, clients: &HashSet<AudioClient>) -> HashSet<String> {
        let mut units = HashSet::new();
        for client in clients {
            let mut pid = client.pid;
            if let Some(app_id) = client.flatpak_app.as_deref().filter(|s| !s.is_empty()) {
                pid = self.flatpak_pid(client.flatpak_instance.as_deref());
                if pid.is_none() {
                    let tag = format!("-{app_id}-");
                    for app in self.apps.apps().values() {
                        for u in app.units.keys() {
                            if unescape_unit(u).contains(&tag) {
                                units.insert(u.clone());
                            }
                        }
                    }
                }
            }
            let Some(pid) = pid else {
                continue;
            };
            if let Some(unit) = self.proc.pid_unit(pid, &self.cg) {
                units.insert(unit);
            }
            if let Some(owner) = self.apps.owner_of_app(pid)
                && let Some(app) = self.apps.apps().get(&owner)
            {
                units.extend(app.units.keys().cloned());
            }
        }
        units
    }

    fn flatpak_pid(&self, instance: Option<&str>) -> Option<i32> {
        let inst: i64 = instance?.trim().parse().ok()?;
        let path = self
            .runtime_dir
            .join(".flatpak")
            .join(inst.to_string())
            .join("pid");
        let text = fs::read_to_string(path).ok()?;
        text.trim().parse::<i32>().ok()
    }

    /// Classify every tracked app unit as `visible`, `audio`, `promoted`, or `capped`.
    pub fn classify(&mut self) -> BTreeMap<String, &'static str> {
        let mut visible: HashSet<String> = HashSet::new();
        let mut hidden: HashSet<String> = HashSet::new();

        if let Some(snap) = &self.snap {
            for (pid, app) in self.apps.apps() {
                let target = if snap.visible_pids.contains(pid) {
                    &mut visible
                } else {
                    &mut hidden
                };
                target.extend(app.units.keys().cloned());
            }
        }
        for u in &visible {
            hidden.remove(u);
        }

        let audio: HashSet<String> = match &self.audio {
            None => hidden.clone(), // do not cap before we know who is playing
            Some(clients) => {
                let playing = self.audio_units(clients);
                let mut exempted = HashSet::new();
                for app in self.apps.apps().values() {
                    if app.units.keys().any(|u| playing.contains(u)) {
                        exempted.extend(app.units.keys().cloned());
                    }
                }
                exempted.retain(|u| hidden.contains(u));
                exempted
            }
        };

        let quiet: Vec<String> = hidden
            .iter()
            .filter(|u| !audio.contains(*u))
            .cloned()
            .collect();

        // Only balanced follows the load; power-saver never lifts a cap.
        let now = (self.clock)();
        let cg = &self.cg;
        if self.profile == BALANCED {
            self.load
                .track(quiet.iter().map(String::as_str), now, |u| cg.cpu_usage_us(u));
        } else {
            self.load
                .track(std::iter::empty(), now, |u| cg.cpu_usage_us(u));
        }

        let mut classes = BTreeMap::new();
        for u in visible {
            classes.insert(u, VISIBLE);
        }
        for u in audio {
            classes.insert(u, AUDIO);
        }
        for u in quiet {
            let cls = if self.load.is_promoted(&u) {
                PROMOTED
            } else {
                CAPPED
            };
            classes.insert(u, cls);
        }
        classes
    }

    /// Compute desired cgroup knob settings for a classification map.
    pub fn desired(
        &self,
        classes: &BTreeMap<String, &'static str>,
    ) -> BTreeMap<String, DesiredKnobs> {
        let cap = self.topology.as_ref().map_or(NO_CAP, |t| t.cap.as_str());
        let mut out = BTreeMap::new();
        for (unit, &cls) in classes {
            if cls == AUDIO {
                continue; // leave at original values
            }
            let uclamp = if cls == CAPPED { cap } else { NO_CAP };
            let weight = if cls == VISIBLE {
                WEIGHT_VISIBLE
            } else {
                WEIGHT_HIDDEN
            };
            out.insert(unit.clone(), DesiredKnobs::both(uclamp, weight));
            // Weights only compare siblings: a visible app inside a sub-slice
            // competes with the rest of app.slice through the slice's weight.
            if cls == VISIBLE
                && let Some((slice, _)) = unit.split_once('/')
            {
                out.insert(slice.to_owned(), DesiredKnobs::weight_only(WEIGHT_VISIBLE));
            }
        }
        out
    }

    /// How many window processes live outside `app.slice` where nothing can be set.
    pub fn unmanaged(&self) -> usize {
        let Some(snap) = &self.snap else {
            return 0;
        };
        self.apps
            .apps()
            .iter()
            .filter(|(pid, app)| app.home.is_none() && snap.window_pids.contains(pid))
            .count()
    }

    fn info(&self) -> StateInfo {
        StateInfo {
            backend: self.backend.clone(),
            cap: self.topology.as_ref().map(|t| t.cap.clone()),
            classes: self
                .classes
                .iter()
                .map(|(k, &v)| (k.clone(), v.to_owned()))
                .collect(),
            profile: self.profile.to_owned(),
            unmanaged: self.unmanaged(),
        }
    }

    pub fn reconcile(&mut self) {
        self.classes = self.classify();
        let desired = self.desired(&self.classes);
        let info = self.info();
        self.enforcer.apply(&desired, Some(&info));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend_api::make_snapshot;
    use crate::cgroups::CgroupOps;
    use crate::enforcer::ReadOnlyEnforcer;
    use crate::topology::{eas_blockers, read_topology};
    use std::cell::{Cell, RefCell};
    use std::io;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    const SESSION: &str = "/user.slice/user-1001.slice/user@1001.service";
    const PREFIX: &str = "/user.slice/user-1001.slice/user@1001.service/app.slice";
    const CAP: &str = "35.06";

    const TERM: &str = "app-graphical.slice/app-Hyprland-com.mitchellh.ghostty-1a2b.scope";
    const HELIUM: &str = "app-org.chromium.Chromium-7059.scope";
    const HELIUM_KIDS: &str = "app-launcher-gio-1797980601266569484.service";
    const SPOTIFY: &str = "app-launcher-gio-1797980892399466527.service";
    const DISCORD: &str = "app-flatpak-com.discordapp.Discord-4242.scope";
    const DAEMON: &str = "podsd.service";

    const ORIG: (&str, &str) = ("max", "100");
    const SHOWN: (&str, &str) = ("max", "200");
    const HIDDEN: (&str, &str) = (CAP, "25");
    const LIFTED: (&str, &str) = ("max", "25");

    fn player(pid: Option<i32>) -> AudioClient {
        AudioClient::from_pid(pid)
    }

    fn write_file(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, text).unwrap();
    }

    static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(0);

    #[derive(Clone)]
    struct FakeMonitor {
        disabled: bool,
        active_ws_id: i64,
        active_ws_name: String,
        special_ws_id: Option<i64>,
        special_ws_name: String,
    }

    #[derive(Clone)]
    struct FakeWindow {
        address: String,
        pid: i32,
        mapped: bool,
        hidden: bool,
        pinned: bool,
        ws_id: Option<i64>,
        ws_name: String,
    }

    struct World {
        tmp: PathBuf,
        app_root: PathBuf,
        proc_root: PathBuf,
        cpu_root: PathBuf,
        runtime: PathBuf,
        state: PathBuf,
        cg: Cgroups,
        monitors: Vec<FakeMonitor>,
        clients: Vec<FakeWindow>,
        usage: BTreeMap<String, u64>,
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.tmp);
        }
    }

    impl World {
        fn new() -> Self {
            Self::with_caps(&[383; 4], &[1024; 10], "schedutil")
        }

        fn with_caps(ecaps: &[u32], pcaps: &[u32], governor: &str) -> Self {
            let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
            let tmp = std::env::temp_dir().join(format!(
                "afu-rust-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&tmp);
            let app_root = tmp.join("cg").join(PREFIX.trim_start_matches('/'));
            let proc_root = tmp.join("proc");
            let cpu_root = tmp.join("cpu");
            let runtime = tmp.join("run");
            let state = runtime.join("aurora-focus").join("state.json");
            fs::create_dir_all(state.parent().unwrap()).unwrap();
            fs::create_dir_all(&proc_root).unwrap();
            write_file(&app_root.join("cpu.uclamp.max"), "max\n");

            for (i, cap) in ecaps.iter().chain(pcaps.iter()).enumerate() {
                write_file(
                    &cpu_root.join(format!("cpu{i}/cpu_capacity")),
                    &format!("{cap}\n"),
                );
            }
            write_file(
                &cpu_root.join("cpufreq/policy0/scaling_governor"),
                governor,
            );
            let cg = Cgroups::new(&app_root, PREFIX);
            let mut w = Self {
                tmp,
                app_root,
                proc_root,
                cpu_root,
                runtime,
                state,
                cg,
                monitors: vec![Self::monitor("1", "", false)],
                clients: Vec::new(),
                usage: BTreeMap::new(),
            };
            w.unit(DAEMON, &[900], 1, 100, "max");
            w
        }

        fn unit(&mut self, rel: &str, pids: &[i32], ppid: i32, weight: u32, uclamp: &str) {
            let base = self.app_root.join(rel);
            if let Some((parent, _)) = rel.rsplit_once('/') {
                let parent_dir = self.app_root.join(parent);
                if !parent_dir.join("cpu.weight").exists() {
                    Self::write_knobs(&parent_dir, 100, "max");
                }
            }
            Self::write_knobs(&base, weight, uclamp);
            self.usage.insert(rel.to_owned(), 0);
            let mut procs = String::new();
            for &pid in pids {
                procs.push_str(&format!("{pid}\n"));
            }
            write_file(&base.join("cgroup.procs"), &procs);
            for &pid in pids {
                self.process(pid, ppid, &format!("{PREFIX}/{rel}"), None);
            }
        }

        fn write_knobs(base: &Path, weight: u32, uclamp: &str) {
            write_file(&base.join("cpu.weight"), &format!("{weight}\n"));
            write_file(&base.join("cpu.uclamp.max"), &format!("{uclamp}\n"));
            write_file(&base.join("cpu.stat"), "usage_usec 0\nuser_usec 0\n");
        }

        fn process(&self, pid: i32, ppid: i32, cgroup: &str, start: Option<u64>) {
            let st = start.unwrap_or(pid as u64);
            let stat = format!("{pid} (a (b) c) S {ppid} {}{st} 0 0\n", "0 ".repeat(17));
            write_file(&self.proc_root.join(format!("{pid}/stat")), &stat);
            write_file(
                &self.proc_root.join(format!("{pid}/cgroup")),
                &format!("0::{cgroup}\n"),
            );
        }

        fn add_to(&self, rel: &str, pid: i32, ppid: i32) {
            let path = self.app_root.join(rel).join("cgroup.procs");
            let mut content = fs::read_to_string(&path).unwrap_or_default();
            content.push_str(&format!("{pid}\n"));
            write_file(&path, &content);
            self.process(pid, ppid, &format!("{PREFIX}/{rel}"), None);
        }

        fn kill(&self, pid: i32) {
            let _ = fs::remove_dir_all(self.proc_root.join(pid.to_string()));
        }

        fn remove_unit(&self, rel: &str) {
            let _ = fs::remove_dir_all(self.app_root.join(rel));
        }

        fn burn(&mut self, rel: &str, cores: f64, seconds: f64) {
            let entry = self.usage.entry(rel.to_owned()).or_insert(0);
            *entry += (cores * seconds * 1e6) as u64;
            let path = self.app_root.join(rel).join("cpu.stat");
            write_file(&path, &format!("usage_usec {}\nuser_usec 0\n", *entry));
        }

        fn knobs(&self, rel: &str) -> (String, String) {
            (
                self.cg.read(rel, "cpu.uclamp.max").unwrap(),
                self.cg.read(rel, "cpu.weight").unwrap(),
            )
        }

        fn monitor(ws: &str, special: &str, disabled: bool) -> FakeMonitor {
            let active_ws_id = ws.parse::<i64>().unwrap_or(-1337);
            FakeMonitor {
                disabled,
                active_ws_id,
                active_ws_name: ws.to_owned(),
                special_ws_id: None,
                special_ws_name: special.to_owned(),
            }
        }

        fn window(&mut self, pid: i32, ws: &str) -> usize {
            let idx = self.clients.len();
            self.clients.push(FakeWindow {
                address: format!("0x{:x}", 0xaaaa0000usize + idx),
                pid,
                mapped: true,
                hidden: false,
                pinned: false,
                ws_id: ws.parse::<i64>().ok(),
                ws_name: ws.to_owned(),
            });
            idx
        }

        /// Mirrors `backends/hyprland.py:take_snapshot` for unit-testing policy.
        fn snapshot(&self) -> Snapshot {
            let mut active_ids: HashSet<i64> = HashSet::new();
            let mut active_names: HashSet<String> = HashSet::new();
            for m in &self.monitors {
                if m.disabled {
                    continue;
                }
                if m.active_ws_id != 0 {
                    active_ids.insert(m.active_ws_id);
                }
                if !m.active_ws_name.is_empty() {
                    active_names.insert(m.active_ws_name.clone());
                }
                if let Some(sid) = m.special_ws_id
                    && sid != 0
                {
                    active_ids.insert(sid);
                }
                if !m.special_ws_name.is_empty() {
                    active_names.insert(m.special_ws_name.clone());
                }
            }

            let windows = self.clients.iter().filter(|w| w.mapped).map(|w| {
                let on_ws = w.ws_id.is_some_and(|id| id != 0 && active_ids.contains(&id))
                    || (!w.ws_name.is_empty() && active_names.contains(&w.ws_name));
                let visible = !w.hidden && (w.pinned || on_ws);
                (w.address.clone(), w.pid, visible)
            });
            make_snapshot(windows)
        }
    }

    type WriteHook = dyn Fn(&Cgroups, &str, &str, &str) -> io::Result<()>;

    #[derive(Clone)]
    struct SpyCgroups {
        inner: Cgroups,
        writes: Rc<RefCell<Vec<(String, String, String)>>>,
        hook: Rc<RefCell<Option<Box<WriteHook>>>>,
    }

    impl SpyCgroups {
        fn new(inner: Cgroups) -> Self {
            Self {
                inner,
                writes: Rc::new(RefCell::new(Vec::new())),
                hook: Rc::new(RefCell::new(None)),
            }
        }

        fn write_count(&self) -> usize {
            self.writes.borrow().len()
        }

        fn clear_writes(&self) {
            self.writes.borrow_mut().clear();
        }

        fn set_hook<F>(&self, f: F)
        where
            F: Fn(&Cgroups, &str, &str, &str) -> io::Result<()> + 'static,
        {
            *self.hook.borrow_mut() = Some(Box::new(f));
        }

        fn clear_hook(&self) {
            *self.hook.borrow_mut() = None;
        }
    }

    impl CgroupOps for SpyCgroups {
        fn ident(&self, rel: &str) -> Option<u64> {
            self.inner.ident(rel)
        }

        fn read(&self, rel: &str, knob: &str) -> Option<String> {
            self.inner.read(rel, knob)
        }

        fn write(&self, rel: &str, knob: &str, value: &str) -> io::Result<()> {
            self.writes
                .borrow_mut()
                .push((rel.to_owned(), knob.to_owned(), value.to_owned()));
            if let Some(hook) = self.hook.borrow().as_ref() {
                return hook(&self.inner, rel, knob, value);
            }
            self.inner.write(rel, knob, value)
        }

        fn units(&self, slices: bool) -> Vec<String> {
            self.inner.units(slices)
        }
    }

    struct Rig {
        w: World,
        spy: SpyCgroups,
        clock: Arc<Mutex<f64>>,
        ctl: Controller<Enforcer<SpyCgroups>>,
        term_idx: usize,
        web_idx: usize,
    }

    impl Rig {
        fn new() -> Self {
            let mut w = World::new();
            w.unit(TERM, &[100], 1, 100, "max");
            w.unit(HELIUM, &[200], 1, 100, "max");
            let term_idx = w.window(100, "1");
            let web_idx = w.window(200, "2");
            Self::from_world(w, term_idx, web_idx)
        }

        fn from_world(w: World, term_idx: usize, web_idx: usize) -> Self {
            let clock = Arc::new(Mutex::new(1000.0f64));
            let clock_clone = Arc::clone(&clock);
            let spy = SpyCgroups::new(w.cg.clone());
            let enf = Enforcer::new(spy.clone(), &w.state);
            let mut ctl = Controller::with_clock(
                w.cg.clone(),
                Proc::new(&w.proc_root),
                enf,
                read_topology(&w.cpu_root),
                &w.runtime,
                Box::new(move || *clock_clone.lock().unwrap()),
            );
            ctl.set_audio(Some(HashSet::new()));
            Self {
                w,
                spy,
                clock,
                ctl,
                term_idx,
                web_idx,
            }
        }

        fn on(&mut self, profile: &str) {
            self.ctl.set_profile(Some(profile));
            self.look(true);
        }

        fn look(&mut self, rescan: bool) {
            let snap = self.w.snapshot();
            self.ctl.set_snapshot(snap, rescan);
        }

        fn advance(&self, dt: f64) {
            *self.clock.lock().unwrap() += dt;
        }

        fn run(&mut self, rel: &str, cores: f64, seconds: usize) {
            for _ in 0..seconds {
                self.w.burn(rel, cores, 1.0);
                self.advance(1.0);
                self.ctl.tick();
            }
        }

        fn assert_knobs(&self, rel: &str, expected: (&str, &str)) {
            let got = self.w.knobs(rel);
            assert_eq!(
                (got.0.as_str(), got.1.as_str()),
                expected,
                "unit {rel}"
            );
        }

        fn crash_enforcer(&self) -> Enforcer<Cgroups> {
            Enforcer::new(self.w.cg.clone(), &self.w.state)
        }
    }

    // --- Topology tests ---

    #[test]
    fn topology_cap_is_just_below_e_core() {
        let rig = Rig::new();
        let t = rig.ctl.topology().unwrap();
        assert_eq!((t.e_capacity, t.p_capacity, t.cap.as_str()), (383, 1024, CAP));
    }

    #[test]
    fn topology_symmetric_chip_is_left_alone() {
        let w = World::with_caps(&[], &[1024; 4], "schedutil");
        assert!(read_topology(&w.cpu_root).is_none());
        let mut rig = Rig::from_world(w, 0, 0);
        rig.ctl.set_profile(Some("balanced"));
        assert!(!rig.ctl.enforcing());
    }

    #[test]
    fn topology_eas_blockers() {
        let rig = Rig::new();
        assert_eq!(eas_blockers(&rig.w.cpu_root), Vec::<String>::new());
        write_file(
            &rig.w.cpu_root.join("cpufreq/policy9/scaling_governor"),
            "performance\n",
        );
        assert_eq!(eas_blockers(&rig.w.cpu_root), vec!["performance"]);
    }

    // --- Profiles tests ---

    #[test]
    fn profile_balanced() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.assert_knobs(TERM, SHOWN);
        rig.assert_knobs(HELIUM, HIDDEN);
        assert!(rig.ctl.wants_tick());
    }

    #[test]
    fn profile_power_saver_and_alias() {
        let mut rig = Rig::new();
        for name in ["power-saver", "low-power\n"] {
            rig.ctl.set_profile(Some("performance"));
            rig.on(name);
            rig.assert_knobs(TERM, SHOWN);
            rig.assert_knobs(HELIUM, HIDDEN);
            assert!(!rig.ctl.wants_tick());
        }
    }

    #[test]
    fn profile_performance_restores_everything() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.ctl.set_profile(Some("performance"));
        rig.assert_knobs(TERM, ORIG);
        rig.assert_knobs(HELIUM, ORIG);
        rig.assert_knobs("app-graphical.slice", ORIG);
        assert!(!rig.ctl.enforcing() && !rig.ctl.wants_tick() && !rig.ctl.wants_audio());
    }

    #[test]
    fn profile_performance_never_writes() {
        let mut rig = Rig::new();
        rig.spy.clear_writes();
        rig.ctl.set_profile(Some("performance"));
        rig.ctl.set_profile(Some("unknown-profile"));
        rig.ctl.set_profile(None);
        assert_eq!(rig.spy.write_count(), 0);
    }

    #[test]
    fn profile_direct_switch_between_enforcing_profiles() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.run(HELIUM, 1.0, 3);
        rig.assert_knobs(HELIUM, LIFTED);
        rig.ctl.set_profile(Some("power-saver"));
        rig.assert_knobs(TERM, SHOWN);
        rig.assert_knobs(HELIUM, HIDDEN);
        rig.ctl.set_profile(Some("balanced"));
        rig.assert_knobs(HELIUM, HIDDEN);
        assert!(rig.ctl.wants_tick());
    }

    // --- Visibility tests ---

    #[test]
    fn visibility_workspace_switch() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.w.monitors = vec![World::monitor("2", "", false)];
        rig.look(false);
        rig.assert_knobs(TERM, HIDDEN);
        rig.assert_knobs(HELIUM, SHOWN);
    }

    #[test]
    fn visibility_one_visible_window_is_enough() {
        let mut rig = Rig::new();
        rig.w.window(200, "1");
        rig.on("balanced");
        rig.assert_knobs(HELIUM, SHOWN);
    }

    #[test]
    fn visibility_shared_cgroup_of_two_processes() {
        let mut rig = Rig::new();
        rig.w.add_to(HELIUM, 201, 1);
        rig.w.window(201, "1");
        rig.on("balanced");
        rig.assert_knobs(HELIUM, SHOWN);
    }

    #[test]
    fn visibility_children_in_another_unit() {
        let mut rig = Rig::new();
        rig.w.unit(HELIUM_KIDS, &[210], 200, 100, "max");
        rig.w.add_to(HELIUM_KIDS, 211, 210);
        rig.on("balanced");
        rig.assert_knobs(HELIUM, HIDDEN);
        rig.assert_knobs(HELIUM_KIDS, HIDDEN);
        rig.w.monitors = vec![World::monitor("2", "", false)];
        rig.look(false);
        rig.assert_knobs(HELIUM, SHOWN);
        rig.assert_knobs(HELIUM_KIDS, SHOWN);
    }

    #[test]
    fn visibility_app_started_from_terminal_in_own_scope() {
        let mut rig = Rig::new();
        rig.w.unit(SPOTIFY, &[300], 100, 100, "max");
        rig.w.window(300, "5");
        rig.on("balanced");
        rig.assert_knobs(TERM, SHOWN);
        rig.assert_knobs(SPOTIFY, HIDDEN);
    }

    #[test]
    fn visibility_special_workspace() {
        let mut rig = Rig::new();
        rig.w.clients[rig.web_idx].ws_id = None;
        rig.w.clients[rig.web_idx].ws_name = "special:term".into();
        rig.on("balanced");
        rig.assert_knobs(HELIUM, HIDDEN);
        rig.w.monitors = vec![World::monitor("1", "special:term", false)];
        rig.look(false);
        rig.assert_knobs(TERM, SHOWN);
        rig.assert_knobs(HELIUM, SHOWN);
        rig.w.monitors = vec![World::monitor("1", "", false)];
        rig.look(false);
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    #[test]
    fn visibility_special_workspace_by_id() {
        let mut rig = Rig::new();
        rig.w.clients[rig.web_idx].ws_id = Some(-98);
        rig.w.clients[rig.web_idx].ws_name = "special:x".into();
        rig.w.monitors[0].special_ws_id = Some(-98);
        rig.w.monitors[0].special_ws_name = "special:x".into();
        rig.on("balanced");
        rig.assert_knobs(HELIUM, SHOWN);
    }

    #[test]
    fn visibility_no_special_workspace_matches_nothing() {
        let mut rig = Rig::new();
        rig.w.clients[rig.web_idx].ws_id = Some(0);
        rig.w.clients[rig.web_idx].ws_name.clear();
        rig.w.monitors[0].special_ws_id = Some(0);
        rig.w.monitors[0].special_ws_name.clear();
        rig.on("balanced");
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    #[test]
    fn visibility_second_monitor() {
        let mut rig = Rig::new();
        rig.w.monitors.push(World::monitor("2", "", false));
        rig.on("balanced");
        rig.assert_knobs(TERM, SHOWN);
        rig.assert_knobs(HELIUM, SHOWN);
        rig.w.monitors[1].disabled = true;
        rig.look(true);
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    #[test]
    fn visibility_pinned_window() {
        let mut rig = Rig::new();
        rig.w.clients[rig.web_idx].pinned = true;
        rig.on("balanced");
        rig.assert_knobs(HELIUM, SHOWN);
    }

    #[test]
    fn visibility_background_tab_of_group() {
        let mut rig = Rig::new();
        let ws_id = rig.w.clients[rig.term_idx].ws_id;
        let ws_name = rig.w.clients[rig.term_idx].ws_name.clone();
        rig.w.clients[rig.web_idx].ws_id = ws_id;
        rig.w.clients[rig.web_idx].ws_name = ws_name;
        rig.w.clients[rig.web_idx].hidden = true;
        rig.on("balanced");
        rig.assert_knobs(TERM, SHOWN);
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    #[test]
    fn visibility_window_in_compositor_cgroup_never_touched() {
        let mut rig = Rig::new();
        rig.w.process(
            500,
            1,
            &format!("{SESSION}/session.slice/wayland-wm@hyprland.desktop.service"),
            None,
        );
        rig.w.window(500, "7");
        rig.on("balanced");
        let keys: HashSet<&str> = rig.ctl.classes().keys().map(String::as_str).collect();
        assert_eq!(keys, HashSet::from([TERM, HELIUM]));
        assert_eq!(rig.ctl.unmanaged(), 1);
    }

    #[test]
    fn visibility_units_without_windows_never_touched() {
        let mut rig = Rig::new();
        rig.w.unit("app-quiet-1.scope", &[901], 1, 100, "max");
        rig.on("balanced");
        rig.assert_knobs(DAEMON, ORIG);
        rig.assert_knobs("app-quiet-1.scope", ORIG);
    }

    #[test]
    fn visibility_visible_app_in_slice_lifts_slice() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.assert_knobs("app-graphical.slice", ("max", "200"));
        rig.w.monitors = vec![World::monitor("2", "", false)];
        rig.look(true);
        rig.assert_knobs("app-graphical.slice", ORIG);
    }

    // --- Lifecycle tests ---

    #[test]
    fn lifecycle_closed_to_tray_stays_hidden() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.w.clients.remove(rig.web_idx);
        rig.look(true);
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    #[test]
    fn lifecycle_window_process_gone_but_unit_alive() {
        let mut rig = Rig::new();
        rig.w.add_to(HELIUM, 201, 1);
        rig.on("balanced");
        rig.w.clients.remove(rig.web_idx);
        rig.w.kill(200);
        rig.look(true);
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    #[test]
    fn lifecycle_app_exits() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.w.clients.remove(rig.web_idx);
        rig.w.kill(200);
        rig.w.remove_unit(HELIUM);
        rig.look(true);
        let keys: HashSet<&str> = rig.ctl.classes().keys().map(String::as_str).collect();
        assert_eq!(keys, HashSet::from([TERM]));
        assert!(!rig.ctl.enforcer().touched().contains_key(HELIUM));
        assert!(!rig.ctl.wants_tick());
    }

    #[test]
    fn lifecycle_process_moves_without_window_event() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.w.unit(SPOTIFY, &[200], 1, 100, "max");
        rig.look(false);
        rig.assert_knobs(SPOTIFY, HIDDEN);
    }

    #[test]
    fn lifecycle_recreated_unit_gets_fresh_originals() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.w.remove_unit(HELIUM);
        rig.w.unit(HELIUM, &[200], 1, 70, "max");
        rig.look(true);
        rig.assert_knobs(HELIUM, HIDDEN);
        rig.ctl.release();
        rig.assert_knobs(HELIUM, ("max", "70"));
    }

    #[test]
    fn lifecycle_pid_reuse() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.w.process(200, 1, &format!("{PREFIX}/{SPOTIFY}"), Some(9999));
        rig.w.unit(SPOTIFY, &[], 1, 100, "max");
        write_file(&rig.w.app_root.join(SPOTIFY).join("cgroup.procs"), "200\n");
        rig.w.clients.remove(rig.web_idx);
        rig.look(true);
        let old_app_units: Vec<&String> = rig
            .ctl
            .apps()
            .apps()
            .values()
            .filter(|a| a.start == 200)
            .flat_map(|a| a.units.keys())
            .collect();
        assert!(!old_app_units.iter().any(|u| u.as_str() == SPOTIFY));
    }

    #[test]
    fn lifecycle_unit_vanishes_during_apply() {
        let mut rig = Rig::new();
        rig.on("performance");
        rig.ctl.set_profile(Some("balanced"));
        let app_root = rig.w.app_root.clone();
        rig.spy.set_hook(move |cg, rel, knob, val| {
            if rel == HELIUM {
                let p = app_root.join(rel);
                if p.exists() {
                    let _ = fs::remove_dir_all(&p);
                }
            }
            cg.write(rel, knob, val)
        });
        rig.look(true);
        rig.spy.clear_hook();
        rig.assert_knobs(TERM, SHOWN);
    }

    // --- Audio tests ---

    #[test]
    fn audio_unknown_state_means_no_caps() {
        let mut rig = Rig::new();
        rig.ctl.set_audio(None);
        rig.on("balanced");
        rig.assert_knobs(TERM, SHOWN);
        rig.assert_knobs(HELIUM, ORIG);
        assert!(rig.ctl.wants_audio());
        assert!(!rig.ctl.wants_tick());
        rig.ctl.set_audio(Some(HashSet::new()));
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    #[test]
    fn audio_playing_app_is_left_alone() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.ctl.set_audio(Some(HashSet::from([player(Some(200))])));
        rig.assert_knobs(HELIUM, ORIG);
        assert!(!rig.ctl.wants_tick());
        rig.ctl.set_audio(Some(HashSet::new()));
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    #[test]
    fn audio_exempt_in_power_saver_too() {
        let mut rig = Rig::new();
        rig.on("power-saver");
        rig.ctl.set_audio(Some(HashSet::from([player(Some(200))])));
        rig.assert_knobs(HELIUM, ORIG);
    }

    #[test]
    fn audio_child_exempts_every_unit_of_app() {
        let mut rig = Rig::new();
        rig.w.unit(HELIUM_KIDS, &[210], 200, 100, "max");
        rig.on("balanced");
        rig.ctl.set_audio(Some(HashSet::from([player(Some(210))])));
        rig.assert_knobs(HELIUM, ORIG);
        rig.assert_knobs(HELIUM_KIDS, ORIG);
    }

    #[test]
    fn audio_of_another_app_changes_nothing() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.ctl.set_audio(Some(HashSet::from([
            player(Some(900)),
            player(Some(424242)),
            player(None),
        ])));
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    #[test]
    fn audio_flatpak_by_instance() {
        let mut rig = Rig::new();
        rig.w.unit(DISCORD, &[300], 1, 100, "max");
        rig.w.window(300, "4");
        rig.on("balanced");
        rig.assert_knobs(DISCORD, HIDDEN);
        write_file(&rig.w.runtime.join(".flatpak/777/pid"), "300");
        rig.ctl.set_audio(Some(HashSet::from([AudioClient::new(
            None,
            Some("777".into()),
            Some("com.discordapp.Discord".into()),
        )])));
        rig.assert_knobs(DISCORD, ORIG);
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    #[test]
    fn audio_flatpak_by_name() {
        let mut rig = Rig::new();
        rig.w.unit(DISCORD, &[300], 1, 100, "max");
        rig.w.window(300, "4");
        rig.on("balanced");
        rig.ctl.set_audio(Some(HashSet::from([AudioClient::new(
            None,
            None,
            Some("com.discordapp.Discord".into()),
        )])));
        rig.assert_knobs(DISCORD, ORIG);
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    // --- SustainedLoad tests ---

    #[test]
    fn load_pegged_thread_lifted_within_three_seconds() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.run(HELIUM, 1.0, 1);
        rig.assert_knobs(HELIUM, HIDDEN);
        rig.run(HELIUM, 1.0, 1);
        rig.assert_knobs(HELIUM, LIFTED);
        rig.assert_knobs(TERM, SHOWN);
    }

    #[test]
    fn load_parallel_compile() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.run(HELIUM, 4.0, 2);
        rig.assert_knobs(HELIUM, LIFTED);
    }

    #[test]
    fn load_chatter_and_short_bursts_stay_capped() {
        let mut rig = Rig::new();
        rig.on("balanced");
        for cores in [0.05, 0.2, 0.5, 0.8] {
            rig.run(HELIUM, cores, 20);
            rig.assert_knobs(HELIUM, HIDDEN);
        }
        for _ in 0..10 {
            rig.run(HELIUM, 2.0, 1);
            rig.run(HELIUM, 0.1, 1);
            rig.assert_knobs(HELIUM, HIDDEN);
        }
    }

    #[test]
    fn load_cooldown() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.run(HELIUM, 2.0, 3);
        rig.run(HELIUM, 0.05, 2);
        rig.assert_knobs(HELIUM, LIFTED);
        rig.run(HELIUM, 0.05, 1);
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    #[test]
    fn load_gap_in_build_does_not_end_it() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.run(HELIUM, 4.0, 3);
        for _ in 0..5 {
            rig.run(HELIUM, 0.0, 2);
            rig.run(HELIUM, 1.0, 1);
        }
        rig.assert_knobs(HELIUM, LIFTED);
    }

    #[test]
    fn load_no_flapping_for_any_constant_demand() {
        let ratio = 383.0 / 1024.0;
        let mut rig = Rig::new();
        for percent in (5..200).step_by(5) {
            let demand = percent as f64 / 100.0;
            rig.ctl.set_profile(Some("performance"));
            rig.on("balanced");
            let mut flips = 0usize;
            let mut last = false;
            for _ in 0..60 {
                let lifted = rig.ctl.classes().get(HELIUM) == Some(&PROMOTED);
                if lifted != last {
                    flips += 1;
                }
                last = lifted;
                let burn_cores = if lifted {
                    demand * ratio
                } else {
                    demand.min(4.0)
                };
                rig.run(HELIUM, burn_cores, 1);
            }
            assert!(flips <= 1, "flapped {flips} times at percent={percent}");
        }
    }

    #[test]
    fn load_power_saver_never_lifts() {
        let mut rig = Rig::new();
        rig.on("power-saver");
        rig.run(HELIUM, 4.0, 10);
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    #[test]
    fn load_becoming_visible_forgets_load() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.run(HELIUM, 1.0, 3);
        rig.w.monitors = vec![World::monitor("2", "", false)];
        rig.look(true);
        rig.assert_knobs(HELIUM, SHOWN);
        rig.w.monitors = vec![World::monitor("1", "", false)];
        rig.look(true);
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    #[test]
    fn load_usage_before_hiding_does_not_count() {
        let mut rig = Rig::new();
        rig.w.monitors = vec![World::monitor("2", "", false)];
        rig.on("balanced");
        rig.w.burn(HELIUM, 10.0, 100.0);
        rig.w.monitors = vec![World::monitor("1", "", false)];
        rig.look(true);
        rig.run(HELIUM, 0.1, 3);
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    #[test]
    fn load_one_long_sample_is_not_enough() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.w.burn(HELIUM, 1.0, 60.0);
        rig.advance(60.0);
        rig.ctl.tick();
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    #[test]
    fn load_units_judged_one_by_one() {
        let mut rig = Rig::new();
        rig.w.unit(SPOTIFY, &[300], 1, 100, "max");
        rig.w.window(300, "4");
        rig.on("balanced");
        rig.run(HELIUM, 1.0, 3);
        rig.assert_knobs(HELIUM, LIFTED);
        rig.assert_knobs(SPOTIFY, HIDDEN);
    }

    #[test]
    fn load_unreadable_counter() {
        let mut rig = Rig::new();
        rig.on("balanced");
        fs::remove_file(rig.w.app_root.join(HELIUM).join("cpu.stat")).unwrap();
        rig.advance(1.0);
        rig.ctl.tick();
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    // --- Timer tests ---

    #[test]
    fn timer_only_runs_with_capped_or_lifted_unit() {
        let mut rig = Rig::new();
        assert!(!rig.ctl.wants_tick());
        rig.on("balanced");
        assert!(rig.ctl.wants_tick());
        rig.run(HELIUM, 1.0, 3);
        assert!(rig.ctl.wants_tick());
        let ws_id = rig.w.clients[rig.term_idx].ws_id;
        let ws_name = rig.w.clients[rig.term_idx].ws_name.clone();
        rig.w.clients[rig.web_idx].ws_id = ws_id;
        rig.w.clients[rig.web_idx].ws_name = ws_name;
        rig.look(true);
        assert!(!rig.ctl.wants_tick());
    }

    #[test]
    fn timer_quiet_tick_writes_nothing() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.spy.clear_writes();
        let saves_before = rig.ctl.enforcer().save_count();
        rig.run(HELIUM, 0.1, 10);
        assert_eq!(rig.spy.write_count(), 0);
        assert_eq!(rig.ctl.enforcer().save_count(), saves_before);
    }

    // --- Restore & Enforcer tests ---

    #[test]
    fn restore_release_puts_back_original_values() {
        let mut rig = Rig::new();
        rig.w.unit(SPOTIFY, &[300], 1, 42, "80.00");
        rig.w.window(300, "4");
        rig.on("balanced");
        rig.assert_knobs(SPOTIFY, HIDDEN);
        rig.ctl.release();
        rig.assert_knobs(TERM, ORIG);
        rig.assert_knobs(HELIUM, ORIG);
        rig.assert_knobs(SPOTIFY, ("80.00", "42"));
    }

    #[test]
    fn restore_recover_after_crash() {
        let mut rig = Rig::new();
        rig.w.unit(SPOTIFY, &[300], 1, 42, "max");
        rig.w.window(300, "4");
        rig.on("balanced");
        assert!(rig.crash_enforcer().recover());
        rig.assert_knobs(TERM, ORIG);
        rig.assert_knobs(HELIUM, ORIG);
        rig.assert_knobs(SPOTIFY, ("max", "42"));
        rig.assert_knobs("app-graphical.slice", ORIG);
        assert!(!rig.w.state.exists());
    }

    #[test]
    fn restore_recover_without_usable_state_file() {
        let mut rig = Rig::new();
        for text in [
            None,
            Some(""),
            Some("{"),
            Some("[]"),
            Some(r#"{"touched": 3}"#),
            Some(r#"{"x": 1}"#),
        ] {
            rig.on("power-saver");
            let _ = fs::remove_file(&rig.w.state);
            if let Some(t) = text {
                write_file(&rig.w.state, t);
            }
            assert!(rig.crash_enforcer().recover(), "text={text:?}");
            rig.assert_knobs(TERM, ORIG);
            rig.assert_knobs(HELIUM, ORIG);
            rig.assert_knobs("app-graphical.slice", ORIG);
            rig.ctl.set_profile(Some("performance"));
            rig.ctl.enforcer_mut().clear_saved_cache();
        }
    }

    #[test]
    fn restore_crash_at_every_write() {
        let mut w = World::new();
        w.unit(TERM, &[100], 1, 100, "max");
        w.unit(HELIUM, &[200], 1, 100, "max");
        w.window(100, "1");
        w.window(200, "2");

        let mut n = 0usize;
        loop {
            let left = Rc::new(Cell::new(n));
            let left_c = Rc::clone(&left);
            let spy = SpyCgroups::new(w.cg.clone());
            spy.set_hook(move |cg, rel, knob, val| {
                let rem = left_c.get();
                if rem == 0 {
                    panic!("simulated_crash");
                }
                left_c.set(rem - 1);
                cg.write(rel, knob, val)
            });

            let enf = Enforcer::new(spy, &w.state);
            let mut ctl = Controller::with_clock(
                w.cg.clone(),
                Proc::new(&w.proc_root),
                enf,
                read_topology(&w.cpu_root),
                &w.runtime,
                Box::new(|| 1000.0),
            );
            ctl.set_audio(Some(HashSet::new()));
            ctl.set_profile(Some("balanced"));
            let snap = w.snapshot();

            let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                ctl.set_snapshot(snap, true);
            }))
            .is_err();

            assert!(Enforcer::new(w.cg.clone(), &w.state).recover());
            assert_eq!(w.knobs(TERM), (ORIG.0.to_owned(), ORIG.1.to_owned()));
            assert_eq!(w.knobs(HELIUM), (ORIG.0.to_owned(), ORIG.1.to_owned()));
            assert_eq!(
                w.knobs("app-graphical.slice"),
                (ORIG.0.to_owned(), ORIG.1.to_owned())
            );
            if !died {
                break;
            }
            n += 1;
        }
        assert_eq!(n, 4); // slice, terminal, Helium twice
    }

    #[test]
    fn restore_recover_skips_recreated_unit() {
        let mut rig = Rig::new();
        rig.on("balanced");
        let text = fs::read_to_string(&rig.w.state).unwrap();
        let mut state: serde_json::Value = serde_json::from_str(&text).unwrap();
        let ino = state["touched"][HELIUM]["ino"].as_u64().unwrap();
        state["touched"][HELIUM]["ino"] = serde_json::json!(ino + 1);
        state["touched"][HELIUM]["cpu.weight"] = serde_json::json!("7");
        write_file(&rig.w.state, &serde_json::to_string(&state).unwrap());
        rig.w.unit(HELIUM, &[200], 1, 60, "max");
        rig.crash_enforcer().recover();
        rig.assert_knobs(HELIUM, ("max", "60"));
    }

    #[test]
    fn restore_refused_write_is_reported_and_retried() {
        let mut rig = Rig::new();
        rig.on("balanced");

        let spy_recover = SpyCgroups::new(rig.w.cg.clone());
        spy_recover.set_hook(|cg, rel, knob, val| {
            if rel == HELIUM {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "no"));
            }
            cg.write(rel, knob, val)
        });
        assert!(!Enforcer::new(spy_recover, &rig.w.state).recover());

        rig.spy.set_hook(|cg, rel, knob, val| {
            if rel == HELIUM {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "no"));
            }
            cg.write(rel, knob, val)
        });
        rig.look(true);
        rig.ctl.release();
        rig.spy.clear_hook();

        assert!(rig.ctl.enforcer().touched().contains_key(HELIUM));
        rig.ctl.release();
        rig.assert_knobs(HELIUM, ORIG);
    }

    #[test]
    fn restore_unit_gone_before_originals_read() {
        let mut rig = Rig::new();
        let mut desired = BTreeMap::new();
        desired.insert(
            "app-gone-1.scope".to_owned(),
            DesiredKnobs::both(CAP, "25"),
        );
        rig.ctl.enforcer_mut().apply(&desired, None);
        assert!(rig.ctl.enforcer().touched().is_empty());
        assert!(rig.crash_enforcer().recover());
    }

    #[test]
    fn restore_visible_first() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.w.monitors = vec![World::monitor("2", "", false)];
        rig.spy.clear_writes();
        rig.spy.set_hook(|_cg, _rel, _knob, _val| Ok(()));
        rig.look(true);
        rig.spy.clear_hook();

        let order = rig.spy.writes.borrow();
        assert_eq!(order[0].0, "app-graphical.slice"); // restore slice first
        let uncap_helium = order
            .iter()
            .position(|(u, k, v)| u == HELIUM && k == "cpu.uclamp.max" && v == "max")
            .unwrap();
        let cap_term = order
            .iter()
            .position(|(u, k, v)| u == TERM && k == "cpu.uclamp.max" && v == CAP)
            .unwrap();
        assert!(uncap_helium < cap_term);
    }

    #[test]
    fn restore_weight_rewritten_by_systemd_is_corrected() {
        let mut rig = Rig::new();
        rig.on("balanced");
        rig.w.cg.write(HELIUM, "cpu.weight", "100").unwrap();
        rig.look(true);
        rig.assert_knobs(HELIUM, HIDDEN);
    }

    #[test]
    fn state_json_matches_expected_schema_and_mode() {
        use std::os::unix::fs::PermissionsExt;
        let mut rig = Rig::new();
        rig.ctl.set_backend(Some("hyprland".into()));
        rig.on("balanced");

        let meta = fs::metadata(&rig.w.state).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        let text = fs::read_to_string(&rig.w.state).unwrap();
        let state: crate::enforcer::StateFile = serde_json::from_str(&text).unwrap();
        assert_eq!(state.profile, "balanced");
        assert_eq!(state.backend.as_deref(), Some("hyprland"));
        assert_eq!(state.cap.as_deref(), Some(CAP));
        assert_eq!(state.unmanaged, 0);
        assert_eq!(state.classes.get(TERM).map(String::as_str), Some("visible"));
        assert_eq!(state.classes.get(HELIUM).map(String::as_str), Some("capped"));
        // Sub-slice only records cpu.weight, not cpu.uclamp.max.
        let slice = state.touched.get("app-graphical.slice").unwrap();
        assert!(slice.uclamp_max.is_none());
        assert_eq!(slice.weight.as_deref(), Some("100"));
        let helium = state.touched.get(HELIUM).unwrap();
        assert_eq!(helium.uclamp_max.as_deref(), Some("max"));
        assert_eq!(helium.weight.as_deref(), Some("100"));
    }

    #[test]
    fn read_only_enforcer_captures_plan_without_writing() {
        let mut w = World::new();
        w.unit(TERM, &[100], 1, 100, "max");
        w.unit(HELIUM, &[200], 1, 100, "max");
        w.window(100, "1");
        w.window(200, "2");
        let mut ctl = Controller::new(
            w.cg.clone(),
            Proc::new(&w.proc_root),
            ReadOnlyEnforcer::new(),
            read_topology(&w.cpu_root),
            &w.runtime,
        );
        ctl.set_profile(Some("balanced"));
        ctl.set_audio(Some(HashSet::new()));
        ctl.set_snapshot(w.snapshot(), true);
        assert_eq!(
            ctl.enforcer().desired.get(HELIUM),
            Some(&DesiredKnobs::both(CAP, "25"))
        );
        assert_eq!(
            ctl.enforcer().desired.get("app-graphical.slice"),
            Some(&DesiredKnobs::weight_only("200"))
        );
        // Cgroup files untouched!
        assert_eq!(w.knobs(HELIUM), (ORIG.0.to_owned(), ORIG.1.to_owned()));
        assert_eq!(w.knobs(TERM), (ORIG.0.to_owned(), ORIG.1.to_owned()));
    }
}
