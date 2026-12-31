# aurora-focus

Makes your desktop feel snappier and last longer on battery by telling Linux which apps you are actually looking at.

The Linux kernel scheduler (**EEVDF / BORE + Energy-Aware Scheduling**) is great at balancing tasks, but it has no idea which windows are on screen and which ones are hidden on another workspace. Without that hint, hidden browser tabs, Electron apps, and background chat windows compete 1:1 with your active window and wake up power-hungry performance cores.

`aurora-focus` bridges that gap without replacing your kernel scheduler:

- **Smoother, faster active apps:** Visible windows get **8:1 CPU priority** over hidden ones and open access to the performance cores, so background apps stop causing micro-stutters when you scroll, type, or multitask.
- **Better battery life & cooler laptop:** Hidden background chatter gets steered onto the efficiency cores instead of waking P-core clusters.
- **Thread-level tuning for hybrid & dual P-cluster SoCs:** Confines Mesa background reoptimizer threads (`hk:reopt`, `hk:recover`) to efficiency cores and isolates dominant foreground game threads onto a dedicated P-core cluster with sibling worker `uclamp.min` boosting — guarded by strict non-game deny-lists, overload release, and clean restore on unfocus or exit.
- **Never gets in the way:** Hidden music/voice calls are untouched, heavy background compiles or exports automatically get full P-cores back after 2 seconds so they finish fast (race-to-idle), and **`performance`** mode steps completely out of the way for cgroup capping.
- **Zero fluff:** A single standalone [Blood](https://blood-lang.org) binary (~1.5 MiB) with zero Python, PyGObject, GLib, or libX11 runtime dependencies. Works across **Hyprland, Sway, i3, niri, KDE Plasma, GNOME, and X11** on any hybrid big.LITTLE Linux machine (built for Apple Silicon / [Aurora](https://github.com/aurora-silicon)). Keeps your in-kernel BORE + EAS scheduler, needs no `sched_ext`, no kernel patches, no root, sleeps in `epoll` with minimal wakeups when idle, and restores everything cleanly on exit or crash.

> **Note:** The previous Rust implementation is archived on the `legacy/rust` branch and the `v0.2.0` tag.

## Quick Install (Releases)

Prebuilt Linux binaries for **aarch64** (Apple Silicon) and **x86_64** are published on the [GitHub Releases](https://github.com/AxxzyWasTaken/aurora-focus/releases) tab — no Blood toolchain required.

### One-line install (any distro, no root)

Run as your desktop user:

```sh
curl -fsSL https://github.com/AxxzyWasTaken/aurora-focus/releases/latest/download/install-release.sh | bash
```

Pass `--no-start` to install without starting the service (`... | bash -s -- --no-start`), or `--version v0.3.0` to pin a release.

### Debian / Ubuntu (`.deb`)

Download the `.deb` for your architecture from [Releases](https://github.com/AxxzyWasTaken/aurora-focus/releases/latest) (`arm64` for Apple Silicon, `amd64` for x86_64):

```sh
sudo apt install ./aurora-focus_*_arm64.deb   # or amd64
systemctl --user daemon-reload && systemctl --user enable --now aurora-focus.service
```

### Manual tarball install

Download `aurora-focus-<tag>-linux-<arch>.tar.gz` (and optionally `SHA256SUMS.txt`) from [Releases](https://github.com/AxxzyWasTaken/aurora-focus/releases/latest):

```sh
tar -xzf aurora-focus-*-linux-$(uname -m).tar.gz
cd aurora-focus-*-linux-$(uname -m)
./install.sh
```

## Supported desktops

| Backend | Desktop | How it knows what is on screen | Tested with |
|---|---|---|---|
| `hyprland` | Hyprland | event and request sockets | **real hardware**: 0.57 on an Apple M4 Max |
| `sway` | Sway | i3 IPC | real compositor, headless: 1.12 |
| `i3` | i3 | i3 IPC, plus the X server for pids | real window manager, headless: 4.25 |
| `niri` | niri | JSON event stream | real compositor, nested: 26.04 |
| `kwin` | KDE Plasma 6 | a KWin script, loaded over D-Bus only while needed | real compositor, headless: KWin 6.8 (Wayland) |
| `gnome` | GNOME 48 – 51 | the small extension in [`gnome-extension/`](gnome-extension) | real compositor, headless: 51 (Wayland) |
| `x11` | Openbox, bspwm, xfwm4 and other EWMH window managers | X11 events and window properties | real window managers, headless: Openbox 3.6, bspwm 0.9, xfwm4 4.20, i3 |
| `x11` | Cinnamon, MATE, GNOME on X11 | the same, going by the desktop number | protocol only: a real X server with a simulated window manager |

"Headless" means [`tests/live.sh`](tests/live.sh) starts the real program, opens real windows, moves them around and checks what the daemon writes, but into a fake cgroup tree. Only Hyprland has had daily use on real hardware so far. Reports from the others are welcome.

The backend is picked at runtime: the one that matches `$XDG_CURRENT_DESKTOP` first, then whichever answers, with X11 last. `aurora-focus run --backend NAME` overrides it.

- **GNOME needs the extension.** `org.gnome.Shell.Introspect` turns ordinary programs away and reports no pids. The extension sends only window id, pid and on-screen yes/no; no titles. Without it nothing is touched.
- **Not supported:** COSMIC, river, labwc, Wayfire and other compositors whose window-list protocols do not say which process a window belongs to, and Plasma 5. Under Xwayland the X11 backend refuses to run, because it would see only some of the windows.

## How it works

```
 compositor event ──► which windows are on screen?        src/backend_*.blood
        │
        ▼
 window pid ──► systemd unit under app.slice ──► app      children in other units included
        │
        ▼
 on screen? ─── playing audio? ─── sustained load?        power profile, pw-dump, cpu.stat
        │
        ▼
 cpu.uclamp.max + cpu.weight ──► the kernel's EAS picks an E core
```

**1. Visibility.** A backend waits for its compositor to report a change, then answers two questions: which processes own windows, and which of those have one on a workspace that some monitor is showing. Background tabs, minimized windows and scratchpads are not on screen. A window that is merely covered by another one still counts as visible. In doubt the answer is "visible", which never slows anything down.

**2. Windows to apps.** Each pid is mapped to its systemd unit through `/proc/PID/cgroup`, and so are its descendants, since browsers and Electron apps often have helpers in another unit. An app is hidden only when *none* of its windows is on screen. An app closed to the tray is hidden too. Compositors, panels, portals, audio daemons and anything that never had a window are off limits.

**3. Audio.** A hidden app with a running playback or recording stream is left alone, so music and calls are never throttled. That comes from `pw-dump --monitor`, which runs only while something is hidden. Until the audio state is known, nothing is capped.

**4. Two knobs.**

| Power profile | On screen | Hidden | Hidden with audio |
|---|---|---|---|
| `performance` | untouched | untouched | untouched |
| `balanced` | `weight` 200 | capped, `weight` 25; cap lifted under sustained load | untouched |
| `power-saver` | `weight` 200 | capped, `weight` 25 | untouched |

`cpu.weight` decides who goes first when a core is contested. `cpu.uclamp.max` is what moves work: it limits how much CPU a task *appears* to need. When a task wakes up, energy-aware scheduling asks `util_fits_cpu()` which cores are big enough. With `uclamp.max` at or below the capacity of an E core, the answer includes the E cores however busy the task is, and EAS takes the most efficient core that fits. The cap is 15/16 of the smallest `cpu_capacity` in sysfs, so that rounding never lands above it: 359 of 1024, or 35.06 %, on an M4 Max with its E cores at 383. It is a hint and not a pin: on an overloaded machine a capped task may still get a P core.

**5. Racing to idle.** Holding a long compile on an E core costs time and often energy too. In `balanced`, the daemon therefore reads each hidden app's `cpu.stat` once a second:

```
            ≥ 0.85 cores for 2 s
  CAPPED ─────────────────────────► PROMOTED      cap lifted, weight stays 25
         ◄─────────────────────────
            < 0.19 cores for 3 s                  (on an M4 Max)
```

The two thresholds are far apart for a reason. Work that saturates an E core needs only `E_cap / P_cap` of the CPU time once it runs on a P core: 383/1024 = 0.37 on an M4 Max. With one threshold for both directions, the promoted app would look idle, be capped, saturate the E core again, and flip for ever. So the exit threshold is

```
0.85 × EXIT_MARGIN × (E_cap / P_cap)  =  0.85 × 0.6 × 0.37  =  0.19 cores
```

An app that saturates an E core stays above 0.85 × 0.37 = 0.32 cores on a P core, well clear of it. The margin of 0.6 covers noise and work that speeds up by more than the capacities suggest.

**6. Thread-level placement.** Across tracked window process trees, lightweight 2 s thread sweeps (in `src/threads.blood`) confine Mesa background reoptimizer threads (`hk:reopt`, `hk:recover`) onto E-cores at raised nice (`>= 10`). On multi-P-cluster topologies, strictly-eligible foreground games get dynamic dominant-thread isolation onto `P_primary` with active sibling workers pinned to `P_worker` and boosted above E-core capacity via `sched_setattr` (`uclamp.min`), automatically releasing on overload, idle cooldown, `power-saver`, unfocus, or exit.

**7. Undo.** Original values go to a state file before the first write. `ExecStopPost=` runs `aurora-focus reset` after every kind of exit, so even `SIGKILL` leaves nothing capped. Thread affinity and `uclamp.min` snapshots are restored on unfocus, overload, and shutdown. If the compositor goes away or gives an answer that makes no sense, all caps are lifted until it is back.

## Benchmarks & overhead

Single-threaded `epoll` binary, measured with [`tests/bench.py`](tests/bench.py) (10 apps, 20 windows, all changing on every workspace switch, simulated compositors; native baseline measured against the original Python implementation):

| Metric | Python | Native (`epoll`) | Improvement |
|---|---|---|---|
| Cold start | 94.14 ms | **1.29 ms** | **73× faster** |
| Resident memory (RSS) | 35 MB | **3 MB** | **11.7× less** |
| Sway switch (median) | 14.02 ms | **5.93 ms** | **-42% CPU** |
| niri switch (median) | 13.53 ms | **6.28 ms** | **-36% CPU** |
| Hyprland switch (median) | 6.81 ms | **5.76 ms** | **-36% p95** |
| Idle (`balanced`, 5 apps capped) | 0.570 ms/s | **0.377 ms/s** | **0.0 wakeups/s** quiet |

When nothing is capped (or in `performance` / `power-saver`), the daemon sleeps in `epoll` with minimal wakeups. In `balanced` with hidden apps capped, it wakes once per second for the `cpu.stat` load sample. If no supported compositor is running at all, it checks for one every 30 s.

**Power & E-core steering (measured on an Apple M4 Max J616C, `balanced` profile, `schedutil`, SMC `Total System Power`, alternating off/on rounds):**

| Hidden workload on another workspace | `aurora-focus` off | `aurora-focus` on | Delta | Hidden-app E-core residency |
|---|---|---|---|---|
| Light fixed-work periodic timer (identical work, 4 Hz bursts, 3 alternating rounds) | 3.256 W | 3.158 W | **-0.098 W (-3.0%)** | 2.2% → **97.8%** |
| Heavy bursty hidden loop (50%-duty JS/animation-style bursts, 4 alternating rounds) | 9.667 W | 3.713 W | **-5.954 W (-61.6%)** | P-core boost → **E-core capped** |

The fixed-work row measures pure energy efficiency for identical work (moving a light hidden timer from P-cores onto E-cores); the heavy bursty row shows what happens when a hidden web/Electron app spins a time-bounded loop that would otherwise ramp a P-cluster to high clocks. To measure your own laptop on battery with the apps you actually run:

```sh
tests/power-ab.sh        # alternates off and on for about 12 minutes, prints the average of each
```

## Requirements

- Two kinds of CPU cores, and a kernel with `CONFIG_UCLAMP_TASK_GROUP` and energy-aware scheduling. EAS needs the `schedutil` governor; `aurora-focus status` warns about any other.
- Standalone Blood binary with zero Python, PyGObject, GLib, or libX11 runtime dependencies. Building from source requires the [Blood](https://blood-lang.org) toolchain (`blood`) and Clang 16+ (or pass a prebuilt binary via `AURORA_FOCUS_BIN=/path/to/aurora-focus ./install.sh`).
- `pw-dump` from PipeWire and a systemd user session.
- **Apps in their own systemd units.** GNOME, Plasma and niri (started as a session) do that by themselves. On Hyprland and Sway, use [uwsm](https://github.com/Vladimir-csp/uwsm). Elsewhere, start apps with `systemd-run --user --scope --unit=app-NAME-$$ COMMAND`. Apps that share the login session's scope cannot be steered; `status` tells you how many there are.

## Install

### Quick user install (any distro, no root)

As your desktop user, not root:

```sh
./install.sh
```

### Arch Linux / ALARM

Requires the Blood toolchain (`blood`) on `PATH` and `clang`:

```sh
cd packaging/arch
makepkg -si
systemctl --user daemon-reload
systemctl --user enable --now aurora-focus.service
```

### Fedora

Requires the Blood toolchain (`blood`) on `PATH` and `clang`:

```sh
rpmbuild -bb packaging/fedora/aurora-focus.spec
sudo dnf install ~/rpmbuild/RPMS/*/aurora-focus-*.rpm
systemctl --user daemon-reload
systemctl --user enable --now aurora-focus.service
```

### Ubuntu / Debian

Requires the Blood toolchain (`blood`) on `PATH` and `clang`. Copy `packaging/debian/` to `debian/` in the repository root and build:

```sh
cp -a packaging/debian debian
dpkg-buildpackage -us -uc -b
sudo apt install ../aurora-focus_*.deb
systemctl --user daemon-reload
systemctl --user enable --now aurora-focus.service
```

### NixOS / Home Manager

Add this repository as a flake input (`inputs.aurora-focus.url = "github:AxxzyWasTaken/aurora-focus";`) and import either module:

```nix
# NixOS (system-wide)
imports = [ inputs.aurora-focus.nixosModules.default ];
services.aurora-focus.enable = true;
# services.aurora-focus.enableGnomeExtension = true; # optional on GNOME
```

```nix
# Home Manager (per-user)
imports = [ inputs.aurora-focus.homeManagerModules.default ];
services.aurora-focus.enable = true;
# services.aurora-focus.enableGnomeExtension = true; # optional on GNOME
```

### Usage & notes

Apps that are already running may have no `cpu.uclamp.max` yet. systemd adds it when the next app starts next to them, thanks to a drop-in that asks for CPU control at the default weight.

```sh
aurora-focus status                      # profile, backend and what is set on each app
aurora-focus plan                        # what it would do now; changes no app
aurora-focus plan --profile power-saver
~/.local/lib/aurora-focus/uninstall.sh
```

If your compositor does not start `graphical-session.target`, add `systemctl --user start aurora-focus` to its startup commands. On X11 the systemd user manager must know `DISPLAY` and `XAUTHORITY` (`systemctl --user import-environment DISPLAY XAUTHORITY`).

## Tests

```sh
blood test               # Blood unit tests
blood check && blood lint
tests/run.sh             # Blood unit tests + black-box daemon/backend tests (no compositor needed)
tests/live.sh            # the real compositors, headless; skips what is not installed
```

`run.sh` runs the Blood unit test suite (`blood test`) plus the black-box daemon and backend tests with fake compositors, wakeup counts and `SIGKILL` included. The black-box tests need Python 3, PyGObject, and `dbus-daemon`; the X11 and KWin script tests also want `Xvfb` and `node`, and are skipped without them.

A new backend implements the backend interface in [`src/backend_api.blood`](src/backend_api.blood) and registers in [`src/backends.blood`](src/backends.blood).

## Known limits

- `cpu.weight` only compares siblings, so apps in different slices do not compete exactly 8:1.
- Load is counted per app: five hidden tabs at 20 % each are one busy core.
- On Sway and i3, a layout changed by a script instead of a key binding is noticed at the next window event.
- On niri, columns scrolled out of view on the current workspace count as visible.

## Credits

The idea of placing apps by whether their window is visible comes from [Tachi Focus](https://github.com/valkyr-rs/tachi-packages) by [@valkyr-rs](https://github.com/valkyr-rs).

## License

MIT, see [LICENSE](LICENSE).
