//! CLI entry point for `aurora-focus`.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use aurora_focus::audio::AudioGraph;
use aurora_focus::backend_api::{BackendChange, Snapshot, log};
use aurora_focus::backends::{self, BACKEND_NAMES};
use aurora_focus::cgroups::{Cgroups, unescape_unit};
use aurora_focus::controller::Controller;
use aurora_focus::daemon::Daemon;
use aurora_focus::enforcer::{Enforcer, ReadOnlyEnforcer, StateFile};
use aurora_focus::epoll_loop::{EPOLLERR, EPOLLHUP, EPOLLIN, Epoll, EpollEvent, SignalFd};
use aurora_focus::procfs::Proc;
use aurora_focus::topology::{
    AUDIO, BALANCED, DEFAULT_CPU_ROOT, eas_blockers, read_topology,
};

const DEFAULT_PROC_ROOT: &str = "/proc";
const DEFAULT_PLATFORM_PROFILE: &str = "/sys/class/platform-profile/*/profile";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Subcommand {
    Run,
    Reset,
    Status,
    Plan,
}

#[derive(Debug, Clone)]
struct CliArgs {
    command: Subcommand,
    backend: String,
    profile: String,
    app_slice: Option<String>,
    app_prefix: Option<String>,
    proc_root: String,
    cpu_root: String,
    platform_profile: String,
    runtime_dir: String,
}

fn default_runtime_dir() -> String {
    if let Ok(dir) = env::var("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return dir;
    }
    let uid = unsafe { libc::getuid() };
    format!("/run/user/{uid}")
}

fn print_help() {
    let backend_list = std::iter::once("auto")
        .chain(BACKEND_NAMES.iter().copied())
        .collect::<Vec<_>>()
        .join(",");
    println!(
        "usage: aurora-focus [-h] [--backend {{{backend_list}}}] [--profile PROFILE]\n\
         \x20                   {{run,reset,status,plan}}\n\
         \n\
         Keep apps that are not on screen on the efficiency cores.\n\
         \n\
         positional arguments:\n\
         \x20 {{run,reset,status,plan}}\n\
         \n\
         options:\n\
         \x20 -h, --help            show this help message and exit\n\
         \x20 --backend {{{backend_list}}}\n\
         \x20                       where to learn which windows are on screen (default: detect)\n\
         \x20 --profile PROFILE     profile to assume (plan only)"
    );
}

enum ParseOutcome {
    Args(CliArgs),
    Help,
    Error(String),
}

fn parse_args<I, S>(iter: I) -> ParseOutcome
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let raw: Vec<String> = iter.into_iter().map(Into::into).collect();
    let mut command: Option<Subcommand> = None;
    let mut backend = "auto".to_string();
    let mut profile = BALANCED.to_string();
    let mut app_slice: Option<String> = None;
    let mut app_prefix: Option<String> = None;
    let mut proc_root = DEFAULT_PROC_ROOT.to_string();
    let mut cpu_root = DEFAULT_CPU_ROOT.to_string();
    let mut platform_profile = DEFAULT_PLATFORM_PROFILE.to_string();
    let mut runtime_dir = default_runtime_dir();

    let mut i = 0;
    while i < raw.len() {
        let arg = &raw[i];
        if arg == "-h" || arg == "--help" {
            return ParseOutcome::Help;
        }
        if let Some(rest) = arg.strip_prefix("--") {
            let (flag, val) = if let Some((k, v)) = rest.split_once('=') {
                (k, v.to_string())
            } else {
                i += 1;
                if i >= raw.len() {
                    return ParseOutcome::Error(format!("argument --{rest}: expected one argument"));
                }
                (rest, raw[i].clone())
            };
            match flag {
                "backend" => {
                    if val != "auto" && !BACKEND_NAMES.contains(&val.as_str()) {
                        return ParseOutcome::Error(format!(
                            "argument --backend: invalid choice: '{val}'"
                        ));
                    }
                    backend = val;
                }
                "profile" => profile = val,
                "app-slice" => app_slice = Some(val),
                "app-prefix" => app_prefix = Some(val),
                "proc-root" => proc_root = val,
                "cpu-root" => cpu_root = val,
                "platform-profile" => platform_profile = val,
                "runtime-dir" => runtime_dir = val,
                other => return ParseOutcome::Error(format!("unrecognized argument: --{other}")),
            }
        } else if arg.starts_with('-') {
            return ParseOutcome::Error(format!("unrecognized argument: {arg}"));
        } else if command.is_none() {
            command = match arg.as_str() {
                "run" => Some(Subcommand::Run),
                "reset" => Some(Subcommand::Reset),
                "status" => Some(Subcommand::Status),
                "plan" => Some(Subcommand::Plan),
                other => {
                    return ParseOutcome::Error(format!(
                        "argument command: invalid choice: '{other}' \
                         (choose from 'run', 'reset', 'status', 'plan')"
                    ));
                }
            };
        } else {
            return ParseOutcome::Error(format!("unrecognized argument: {arg}"));
        }
        i += 1;
    }

    let Some(command) = command else {
        return ParseOutcome::Error(
            "the following arguments are required: command".to_string(),
        );
    };

    ParseOutcome::Args(CliArgs {
        command,
        backend,
        profile,
        app_slice,
        app_prefix,
        proc_root,
        cpu_root,
        platform_profile,
        runtime_dir,
    })
}

/// Acquire an exclusive non-blocking `flock` on `<state_path>.lock`.
///
/// Returns `Ok(Some(file))` on lock acquisition, `Ok(None)` if another instance holds
/// the lock (`EWOULDBLOCK`), or `Err(e)` for actual filesystem errors (e.g. `EACCES`, `ENOSPC`).
fn lock_instance(state_path: &Path) -> io::Result<Option<File>> {
    let mut lock_os = state_path.as_os_str().to_os_string();
    lock_os.push(".lock");
    let lock_path = PathBuf::from(lock_os);

    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        drop(file);
        if err.kind() == io::ErrorKind::WouldBlock {
            return Ok(None);
        }
        return Err(err);
    }
    Ok(Some(file))
}

fn cmd_run(args: &CliArgs, cg: Cgroups, state_path: &Path) -> i32 {
    let _lock = match lock_instance(state_path) {
        Ok(Some(f)) => f,
        Ok(None) => {
            log("already running");
            return 1;
        }
        Err(e) => {
            log(&format!("cannot lock {}.lock: {e}", state_path.display()));
            return 1;
        }
    };
    if !cg.has_uclamp_max() {
        log(&format!(
            "{}: no cpu.uclamp.max (kernel needs CONFIG_UCLAMP_TASK_GROUP)",
            cg.root().display()
        ));
        return 1;
    }
    let topology = read_topology(&args.cpu_root);
    if topology.is_none() {
        log("all CPUs have the same capacity: nothing to do");
    }
    let mut enforcer = Enforcer::new(cg.clone(), state_path);
    enforcer.recover();
    backends::clean_up(&args.runtime_dir);
    let mut ctl = Controller::new(
        cg,
        Proc::new(&args.proc_root),
        enforcer,
        topology,
        &args.runtime_dir,
    );
    ctl.release(); // writes the state file, so status works from the start
    if ctl.enforcer_mut().take_fatal_error().is_some() {
        return 1;
    }
    match Daemon::new(ctl, &args.backend, &args.platform_profile, &args.cpu_root) {
        Ok(daemon) => daemon.run(),
        Err(e) => {
            log(&format!("failed to start daemon: {e}"));
            1
        }
    }
}

fn cmd_reset(args: &CliArgs, cg: Cgroups, state_path: &Path) -> i32 {
    let _lock = match lock_instance(state_path) {
        Ok(Some(f)) => f,
        Ok(None) => {
            log("the daemon is running; stop it instead");
            return 1;
        }
        Err(e) => {
            log(&format!("cannot lock {}.lock: {e}", state_path.display()));
            return 1;
        }
    };
    let ok = Enforcer::new(cg, state_path).recover();
    backends::clean_up(&args.runtime_dir);
    if ok { 0 } else { 1 }
}

fn print_unmanaged(cg: &Cgroups, count: usize, classes: &BTreeMap<String, String>) {
    if count > 0 {
        println!("{count} processes with windows are outside app.slice: left alone");
    }
    let bare = classes
        .keys()
        .filter(|u| cg.read(u, "cpu.uclamp.max").is_none())
        .count();
    if bare > 0 {
        println!("{bare} units have no cpu.uclamp.max yet: left alone until restarted");
    }
}

fn cmd_status(args: &CliArgs, cg: Cgroups, state_path: &Path) -> i32 {
    let text = match fs::read_to_string(state_path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            println!("not running");
            return 3;
        }
        Err(e) => {
            log(&format!("cannot read {}: {e}", state_path.display()));
            return 1;
        }
    };
    let state: StateFile = match serde_json::from_str(&text) {
        Ok(s) => s,
        Err(e) => {
            log(&format!("unreadable state file {}: {e}", state_path.display()));
            return 1;
        }
    };

    println!(
        "profile {}, backend {}, E-core cap {} %",
        state.profile,
        state.backend.as_deref().unwrap_or("None"),
        state.cap.as_deref().unwrap_or("None")
    );
    let bad = eas_blockers(&args.cpu_root);
    if !bad.is_empty() {
        println!(
            "governor {}: energy-aware scheduling is off",
            bad.join(", ")
        );
    }

    let mut entries: Vec<(&String, &String)> = state.classes.iter().collect();
    entries.sort_by(|a, b| a.1.cmp(b.1).then_with(|| a.0.cmp(b.0)));
    for (unit, cls) in entries {
        let uclamp = cg.read(unit, "cpu.uclamp.max");
        let weight = cg.read(unit, "cpu.weight");
        println!(
            "{:<9} uclamp.max={} weight={}  {}",
            cls,
            uclamp.as_deref().unwrap_or("None"),
            weight.as_deref().unwrap_or("None"),
            unescape_unit(unit)
        );
    }
    print_unmanaged(&cg, state.unmanaged, &state.classes);
    0
}

fn look_once(choice: &str, runtime_dir: &str) -> (Option<&'static str>, Option<Snapshot>) {
    // Mask termination signals during connect + wait so Ctrl-C always runs b.close()
    // (unloading any KWin script cleanly).
    let sigfd = SignalFd::daemon_signals().ok();

    let (backend, reasons) = backends::connect(choice, runtime_dir);
    let Some(mut b) = backend else {
        let mut msg = String::from("no supported compositor found");
        for r in reasons {
            msg.push_str("\n  ");
            msg.push_str(&r);
        }
        log(&msg);
        return (None, None);
    };

    let name = b.name();
    let mut snap = match b.snapshot() {
        Ok(s) => s,
        Err(e) => {
            log(&format!("{name}: {e}"));
            b.close();
            return (Some(name), None);
        }
    };

    if snap.is_none()
        && let (Ok(ep), Some(fd)) = (Epoll::new(), b.raw_fd())
        && ep.add(fd, 1, EPOLLIN | EPOLLHUP | EPOLLERR).is_ok()
    {
        if let Some(sfd) = &sigfd {
            let _ = ep.add(sfd.raw_fd(), 2, EPOLLIN);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut events: Vec<EpollEvent> = Vec::with_capacity(4);
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            match ep.wait(&mut events, Some(rem)) {
                Ok(0) => break,
                Ok(_) => {
                    if events.iter().any(|ev| ev.token == 2) {
                        break;
                    }
                    let change = b.on_readable();
                    if change == BackendChange::Lost {
                        break;
                    }
                    if matches!(change, BackendChange::Refresh | BackendChange::Rescan) {
                        match b.snapshot() {
                            Ok(Some(s)) => {
                                snap = Some(s);
                                break;
                            }
                            Ok(None) => {}
                            Err(e) => {
                                log(&format!("{name}: {e}"));
                                break;
                            }
                        }
                    }
                }
                Err(_) => break,
            }
        }
        if b.raw_fd() == Some(fd) {
            let _ = ep.del(fd);
        }
        if snap.is_none() {
            snap = b.snapshot().ok().flatten();
        }
    }

    if snap.is_none() {
        log(&format!("{name} does not say which windows are on screen"));
    }
    b.close();
    (Some(name), snap)
}

fn run_pw_dump_once(timeout: Duration) -> Result<Vec<u8>, String> {
    let mut child = Command::new("pw-dump")
        .arg("--no-colors")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("pw-dump: {e}"))?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "pw-dump: missing stdout".to_string())?;
    let fd = stdout.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags >= 0 {
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }

    let ep = Epoll::new().map_err(|e| format!("epoll: {e}"))?;
    ep.add(fd, 1, EPOLLIN | EPOLLHUP | EPOLLERR)
        .map_err(|e| format!("epoll: {e}"))?;

    let deadline = Instant::now() + timeout;
    let mut data = Vec::with_capacity(65536);
    let mut chunk = [0u8; 65536];
    let mut events = Vec::with_capacity(4);
    let mut timed_out = false;

    'read: loop {
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) => break 'read,
                Ok(n) => data.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => {
                    let _ = ep.del(fd);
                    drop(stdout);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("pw-dump read: {e}"));
                }
            }
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            timed_out = true;
            break;
        }
        match ep.wait(&mut events, Some(rem)) {
            Ok(0) => {
                timed_out = true;
                break;
            }
            Ok(_) => {}
            Err(e) => {
                let _ = ep.del(fd);
                drop(stdout);
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("pw-dump wait: {e}"));
            }
        }
    }

    let _ = ep.del(fd);
    drop(stdout);

    if timed_out {
        let _ = child.kill();
        let _ = child.wait();
        return Err("pw-dump timed out".to_string());
    }

    // Bound process exit wait to the remaining overall deadline too.
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("pw-dump timed out".to_string());
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(format!("pw-dump wait: {e}")),
        }
    };
    if !status.success() {
        return Err(format!("pw-dump exited with status {status}"));
    }
    Ok(data)
}

fn cmd_plan(args: &CliArgs, cg: Cgroups) -> i32 {
    let mut ctl = Controller::new(
        cg.clone(),
        Proc::new(&args.proc_root),
        ReadOnlyEnforcer::new(),
        read_topology(&args.cpu_root),
        &args.runtime_dir,
    );
    if ctl.topology().is_none() {
        log("all CPUs have the same capacity: nothing to do");
        return 1;
    }
    let (Some(name), Some(snap)) = look_once(&args.backend, &args.runtime_dir) else {
        return 1;
    };
    ctl.set_profile(Some(&args.profile));

    let pw_out = match run_pw_dump_once(Duration::from_secs(10)) {
        Ok(b) => b,
        Err(e) => {
            log(&e);
            return 1;
        }
    };
    let mut graph = AudioGraph::new();
    if let Err(e) = graph.feed(&pw_out) {
        log(&format!("pw-dump invalid JSON: {e}"));
        return 1;
    }
    ctl.set_audio(Some(graph.active()));

    if ctl.enforcing() {
        ctl.set_snapshot(snap.clone(), true);
    }

    let cap = &ctl.topology().unwrap().cap;
    println!(
        "backend {}: {} processes with windows, {} of them on screen",
        name,
        snap.window_pids.len(),
        snap.visible_pids.len()
    );
    println!(
        "profile {}, E-core cap {} %, exit threshold {:.2} cores, timer {}",
        ctl.profile(),
        cap,
        ctl.load().exit_cores,
        if ctl.wants_tick() { "on" } else { "off" }
    );
    for (unit, knobs) in &ctl.enforcer().desired {
        let cls = ctl.classes().get(unit).copied().unwrap_or("slice");
        println!("{:<9} {}  {}", cls, knobs, unescape_unit(unit));
    }
    for (unit, &cls) in ctl.classes() {
        if cls == AUDIO {
            println!("{:<9} left alone  {}", AUDIO, unescape_unit(unit));
        }
    }
    let classes_owned: BTreeMap<String, String> = ctl
        .classes()
        .iter()
        .map(|(k, &v)| (k.clone(), v.to_owned()))
        .collect();
    print_unmanaged(&cg, ctl.unmanaged(), &classes_owned);
    0
}

fn main() -> ExitCode {
    let args = match parse_args(env::args().skip(1)) {
        ParseOutcome::Help => {
            print_help();
            return ExitCode::SUCCESS;
        }
        ParseOutcome::Error(msg) => {
            eprintln!("aurora-focus: error: {msg}");
            return ExitCode::from(2);
        }
        ParseOutcome::Args(a) => a,
    };

    let cg = match &args.app_slice {
        Some(slice) => Cgroups::new(slice, args.app_prefix.as_deref().unwrap_or("")),
        None => Cgroups::for_user(unsafe { libc::getuid() }),
    };

    let state_dir = PathBuf::from(&args.runtime_dir).join("aurora-focus");
    if matches!(args.command, Subcommand::Run | Subcommand::Reset)
        && let Err(e) = DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&state_dir)
    {
        log(&format!("cannot create {}: {e}", state_dir.display()));
        return ExitCode::from(1);
    }

    let state_path = state_dir.join("state.json");
    let code = match args.command {
        Subcommand::Run => cmd_run(&args, cg, &state_path),
        Subcommand::Reset => cmd_reset(&args, cg, &state_path),
        Subcommand::Status => cmd_status(&args, cg, &state_path),
        Subcommand::Plan => cmd_plan(&args, cg),
    };
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cli_variants() {
        match parse_args(["run", "--backend", "sway", "--runtime-dir=/tmp/r"]) {
            ParseOutcome::Args(a) => {
                assert_eq!(a.command, Subcommand::Run);
                assert_eq!(a.backend, "sway");
                assert_eq!(a.runtime_dir, "/tmp/r");
            }
            _ => panic!("expected parsed args"),
        }
        assert!(matches!(parse_args(["--help"]), ParseOutcome::Help));
        assert!(matches!(parse_args(["-h"]), ParseOutcome::Help));
        assert!(matches!(
            parse_args(["run", "--backend", "nope"]),
            ParseOutcome::Error(_)
        ));
        assert!(matches!(parse_args(["bogus"]), ParseOutcome::Error(_)));
    }
}
