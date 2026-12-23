"""The daemon against real compositors, running headless. Needs them installed;
the ones that are missing are skipped. Not part of run.sh: use tests/live.sh."""
import json
import os
import shutil
import signal
import subprocess
import time
import unittest

from fakes import HELIUM, SCRIPT, SPOTIFY, TERM, write
from harness import HIDDEN, ORIG, SHOWN, DaemonCase

EXTENSION = "aurora-focus@axxzywastaken.github.io"


def needs(*programs):
    missing = [p for p in programs if not shutil.which(p)]
    return unittest.skipIf(missing, f"not installed: {', '.join(missing)}")


class Live:
    """One scenario for all. Subclasses start a compositor and steer it."""
    backend = ""
    terminal = "foot"
    can_minimize = True

    def setUp(self):
        super().setUp()
        self.env |= {"HOME": self.w.tmp, "LIBGL_ALWAYS_SOFTWARE": "1", "LANG": "C.UTF-8",
                     "WLR_BACKENDS": "headless", "WLR_LIBINPUT_NO_DEVICES": "1",
                     "NO_AT_BRIDGE": "1", "GSETTINGS_BACKEND": "keyfile"}
        self.clog = open(self.w.tmp + "/compositor.log", "w")
        self.addCleanup(self.clog.close)
        self.start_bus()

    def program(self, *cmd, **kw):
        return self.spawn(*cmd, stdout=self.clog, stderr=self.clog, **kw)

    def sh(self, *cmd):
        out = subprocess.run(cmd, env=self.env, capture_output=True, text=True, timeout=10)
        self.assertEqual(out.returncode, 0, f"{cmd}: {out.stderr}")
        return out.stdout

    def socket(self, pattern):
        import glob
        path = f"{self.w.runtime}/{pattern}"
        self.until(lambda: glob.glob(path), pattern, 20)
        time.sleep(0.3)
        return glob.glob(path)[0]

    def window(self, unit, name):
        """Open a window whose process belongs to a unit of the fake tree."""
        cmd = {"foot": ["foot", "-a", name, "-T", name, "sleep", "1000"],
               "xterm": ["xterm", "-class", name, "-T", name, "-e", "sleep", "1000"]}
        p = self.program(*cmd[self.terminal])
        self.w.unit(unit, p.pid)
        self.until(lambda: name in self.titles(), f"window {name}", 10)
        return p

    # steering: subclasses

    def titles(self):
        raise NotImplementedError

    def move(self, name, workspace):
        raise NotImplementedError

    def view(self, workspace):
        raise NotImplementedError

    def minimize(self, name, on):
        raise NotImplementedError

    def test_scenario(self):
        self.window(TERM, "aa")
        self.window(HELIUM, "bb")
        self.start("power-saver", True, "--backend", self.backend)
        self.expect(term=SHOWN, helium=SHOWN)
        self.move("bb", 2)
        self.expect(term=SHOWN, helium=HIDDEN)
        self.view(2)
        self.expect(term=HIDDEN, helium=SHOWN)
        self.view(1)
        self.expect(term=SHOWN, helium=HIDDEN)
        late = self.window(SPOTIFY, "cc")      # opened while the daemon runs
        self.expect(spotify=SHOWN)
        self.move("cc", 2)
        self.expect(spotify=HIDDEN)
        self.move("cc", 1)
        self.expect(spotify=SHOWN)
        if self.can_minimize:
            self.minimize("aa", True)
            self.expect(term=HIDDEN, spotify=SHOWN)
            self.minimize("aa", False)
            self.expect(term=SHOWN)
        late.send_signal(signal.SIGTERM)
        late.wait()
        self.until(lambda: "cc" not in self.titles(), "cc closed")
        self.extra()
        self.expect(term=SHOWN, helium=HIDDEN)
        time.sleep(1)
        self.assertEqual(self.wakeups(3), 0)
        plan = subprocess.run([*self.args("plan"), "--backend", self.backend], env={
            **self.env, "PATH": self.fake_pw_dump()}, capture_output=True, text=True)
        self.assertIn("2 processes with windows, 1 of them on screen", plan.stdout, plan.stderr)
        self.finish()
        self.expect(term=ORIG, helium=ORIG)

    def fake_pw_dump(self):
        write(self.w.tmp + "/bin2/pw-dump", "#!/bin/sh\nprintf '[\\n]\\n'\n")
        os.chmod(self.w.tmp + "/bin2/pw-dump", 0o755)
        return f"{self.w.tmp}/bin2:{os.environ['PATH']}"

    def extra(self):
        """More steps for one compositor. Leaves aa shown and bb hidden."""

    def finish(self):
        """The compositor dies: nothing may stay capped."""
        self.compositor.kill()
        self.compositor.wait()


@needs("sway", "foot")
class Sway(Live, DaemonCase):
    backend = "sway"
    can_minimize = False

    def setUp(self):
        super().setUp()
        write(self.w.tmp + "/sway.conf", "xwayland disable\n")
        self.compositor = self.program("sway", "-c", self.w.tmp + "/sway.conf")
        self.env["SWAYSOCK"] = self.socket("sway-ipc.*.sock")
        self.env["WAYLAND_DISPLAY"] = os.path.basename(self.socket("wayland-?"))

    def msg(self, command):
        self.sh("swaymsg", command)

    def titles(self):
        return self.sh("swaymsg", "-t", "get_tree")

    def move(self, name, workspace):
        self.msg(f"[app_id={name}] move container to workspace {workspace}")

    def view(self, workspace):
        self.msg(f"workspace {workspace}")

    def extra(self):
        # a background tab
        self.move("bb", 1)
        self.expect(helium=SHOWN)
        self.msg("[app_id=aa] focus")
        self.msg("layout tabbed")
        self.msg("[app_id=bb] focus")
        self.expect(term=HIDDEN, helium=SHOWN)
        self.msg("[app_id=aa] focus")
        self.expect(term=SHOWN, helium=HIDDEN)
        self.msg("layout splith")
        # the scratchpad
        self.msg("[app_id=bb] focus")
        self.expect(helium=SHOWN)
        self.msg("[app_id=bb] move scratchpad")
        self.expect(helium=HIDDEN)
        self.msg("[app_id=bb] scratchpad show")
        self.expect(helium=SHOWN)
        self.msg("[app_id=bb] scratchpad show")
        self.expect(helium=HIDDEN)
        # a second monitor shows its own workspace
        self.msg("[app_id=bb] scratchpad show")
        self.msg("[app_id=bb] floating disable")
        self.msg("create_output")
        self.msg("workspace 7 output HEADLESS-2")
        self.move("bb", 7)
        self.msg("focus output HEADLESS-2")
        self.msg("workspace 7")
        self.expect(term=SHOWN, helium=SHOWN)
        self.msg("workspace 8")
        self.msg("focus output HEADLESS-1")
        self.expect(term=SHOWN, helium=HIDDEN)


@needs("niri", "sway", "foot")
class Niri(Live, DaemonCase):
    backend = "niri"
    can_minimize = False

    def setUp(self):
        super().setUp()
        # niri has no headless mode, so it runs in a window of a headless sway.
        write(self.w.tmp + "/sway.conf", "xwayland disable\n")
        self.program("sway", "-c", self.w.tmp + "/sway.conf")
        self.env["WAYLAND_DISPLAY"] = os.path.basename(self.socket("wayland-?"))
        write(self.w.tmp + "/niri.kdl", "hotkey-overlay { skip-at-startup; }\n")
        self.compositor = self.program("niri", "-c", self.w.tmp + "/niri.kdl")
        self.env["NIRI_SOCKET"] = self.socket("niri.*.sock")
        self.env["WAYLAND_DISPLAY"] = os.path.basename(self.env["NIRI_SOCKET"]).split(".")[1]

    def windows(self):
        return json.loads(self.sh("niri", "msg", "-j", "windows"))

    def titles(self):
        return [w["app_id"] for w in self.windows()]

    def action(self, *args):
        self.sh("niri", "msg", "action", *args)

    def move(self, name, workspace):
        wid = next(w["id"] for w in self.windows() if w["app_id"] == name)
        self.action("move-window-to-workspace", "--window-id", str(wid),
                    "--focus", "false", str(workspace))

    def view(self, workspace):
        self.action("focus-workspace", str(workspace))


class OnX11(Live):
    terminal = "xterm"

    def setUp(self):
        super().setUp()
        r, w = os.pipe()
        self.xserver = self.program("Xvfb", "-displayfd", str(w), "-screen", "0", "1600x600x24",
                                    "-nolisten", "tcp", "-noreset", pass_fds=(w,))
        os.close(w)
        with os.fdopen(r) as f:
            self.env["DISPLAY"] = ":" + f.readline().strip()
        self.compositor = self.program(*self.command())
        self.until(lambda: "window id" in self.sh("xprop", "-root", "_NET_SUPPORTING_WM_CHECK"),
                   "window manager", 10)
        time.sleep(0.5)

    def command(self):
        raise NotImplementedError

    def titles(self):
        return subprocess.run(["wmctrl", "-l"], env=self.env, capture_output=True,
                              text=True).stdout    # fails while there is no window yet

    def move(self, name, workspace):
        self.sh("wmctrl", "-r", name, "-t", str(workspace - 1))

    def view(self, workspace):
        self.sh("wmctrl", "-s", str(workspace - 1))

    def minimize(self, name, on):
        window = self.sh("xdotool", "search", "--name", f"^{name}$").split()[0]
        self.sh("xdotool", "windowminimize" if on else "windowactivate", window)

    def finish(self):
        self.xserver.kill()
        self.xserver.wait()


@needs("Xvfb", "openbox", "wmctrl", "xdotool", "xterm")
class Openbox(OnX11, DaemonCase):
    backend = "x11"

    def command(self):
        return ["openbox"]


@needs("Xvfb", "xfwm4", "wmctrl", "xdotool", "xterm")
class Xfwm4(OnX11, DaemonCase):
    backend = "x11"

    def command(self):
        return ["xfwm4", "--compositor=on"]


@needs("Xvfb", "bspwm", "bspc", "wmctrl", "xterm")
class Bspwm(OnX11, DaemonCase):
    backend = "x11"
    can_minimize = False

    def command(self):
        write(self.w.tmp + "/bspwmrc", "#!/bin/sh\nbspc monitor -d 1 2 3\n")
        os.chmod(self.w.tmp + "/bspwmrc", 0o755)
        return ["bspwm", "-c", self.w.tmp + "/bspwmrc"]

    def move(self, name, workspace):
        window = self.sh("xdotool", "search", "--name", f"^{name}$").split()[0]
        self.sh("bspc", "node", window, "-d", str(workspace))


class I3Base(OnX11):
    can_minimize = False

    def setUp(self):
        super().setUp()
        self.view(1)

    def command(self):
        write(self.w.tmp + "/i3.conf", "fake-outputs 800x600+0+0,800x600+800+0\n"
              "workspace 1 output fake-0\nworkspace 2 output fake-0\n"
              "workspace 7 output fake-1\nworkspace 8 output fake-1\nfocus_on_window_activation none\n")
        return ["i3", "-c", self.w.tmp + "/i3.conf"]

    def msg(self, command):
        self.sh("i3-msg", command)

    def move(self, name, workspace):
        self.msg(f"[class={name}] move container to workspace {workspace}")

    def view(self, workspace):
        self.msg(f"workspace {workspace}")

    def extra(self):
        self.move("bb", 1)
        self.expect(helium=SHOWN)
        self.msg("[class=aa] focus")
        self.msg("layout tabbed")
        self.msg("[class=bb] focus")
        self.expect(term=HIDDEN, helium=SHOWN)
        self.msg("[class=aa] focus")
        self.expect(term=SHOWN, helium=HIDDEN)
        self.msg("[class=bb] move scratchpad")
        self.msg("[class=bb] scratchpad show")
        self.expect(helium=SHOWN)
        self.msg("[class=bb] scratchpad show")
        self.expect(helium=HIDDEN)
        self.msg("[class=bb] scratchpad show")
        self.msg("[class=bb] floating disable")
        self.view(7)
        self.view(1)
        self.move("bb", 7)                     # on the other monitor
        self.expect(term=SHOWN, helium=SHOWN)
        self.view(8)
        self.view(1)
        self.expect(term=SHOWN, helium=HIDDEN)


@needs("Xvfb", "i3", "wmctrl", "xterm")
class I3(I3Base, DaemonCase):
    backend = "i3"


@needs("Xvfb", "i3", "wmctrl", "xterm")
class I3OverX11(I3Base, DaemonCase):
    backend = "x11"


@needs("kwin_wayland", "gdbus", "foot")
class KWin(Live, DaemonCase):
    backend = "kwin"

    def setUp(self):
        super().setUp()
        self.runs = 0
        self.compositor = self.program("kwin_wayland", "--virtual", "--no-lockscreen",
                                       "--socket", "wayland-k")
        self.socket("wayland-k")
        self.env["WAYLAND_DISPLAY"] = "wayland-k"
        self.until(lambda: subprocess.run(
            ["gdbus", "introspect", "--session", "-d", "org.kde.KWin", "-o", "/Scripting"],
            env=self.env, capture_output=True).returncode == 0, "KWin on the bus", 15)
        self.js("workspace.createDesktop(1, 'two');")

    def js(self, code):
        self.runs += 1
        path = f"{self.w.tmp}/steer{self.runs}.js"
        write(path, "const find = n => workspace.windowList().find(w => w.caption === n);\n" + code)
        self.call("/Scripting", "org.kde.kwin.Scripting.loadScript", path, f"s{self.runs}")
        self.call("/Scripting", "org.kde.kwin.Scripting.start")

    def call(self, path, method, *args):
        return self.sh("gdbus", "call", "--session", "-d", "org.kde.KWin", "-o", path,
                       "-m", method, *args)

    def titles(self):
        return self.expected    # KWin has no plain way to list windows

    def window(self, unit, name):
        self.expected = name
        p = super().window(unit, name)
        self.expected = ""
        time.sleep(1)
        return p

    def move(self, name, workspace):
        self.js(f"find('{name}').desktops = [workspace.desktops[{workspace - 1}]];")

    def view(self, workspace):
        self.js(f"workspace.currentDesktop = workspace.desktops[{workspace - 1}];")

    def minimize(self, name, on):
        self.js(f"find('{name}').minimized = {json.dumps(on)};")

    def extra(self):
        self.js("find('bb').onAllDesktops = true;")
        self.expect(helium=SHOWN)
        self.js("find('bb').onAllDesktops = false; find('bb').desktops = [workspace.desktops[1]];")
        self.expect(helium=HIDDEN)
        # A killed daemon leaves its script behind; reset takes it out again.
        with open(f"/proc/{self.daemon.pid}/task/{self.daemon.pid}/children") as f:
            pw_dump = int(f.read())
        self.daemon.kill()
        self.daemon.wait()
        os.kill(pw_dump, signal.SIGKILL)       # systemd would do that
        scripts = f"{self.w.runtime}/aurora-focus"
        left = [f for f in os.listdir(scripts) if f.endswith(".js")]
        self.assertEqual(len(left), 1)
        name = "aurora-" + left[0].removesuffix(".js")
        loaded = lambda: "true" in self.call(
            "/Scripting", "org.kde.kwin.Scripting.isScriptLoaded", name)
        self.assertTrue(loaded())
        self.assertEqual(subprocess.run(self.args("reset"), env=self.env).returncode, 0)
        self.assertFalse(loaded())
        self.assertEqual(self.w.knobs(HELIUM), ORIG)
        self.daemon = self.spawn(*self.args("run"), stderr=self.log)    # finds KWin by itself
        self.audio("idle")


@needs("gnome-shell", "gdbus", "foot")
class Gnome(Live, DaemonCase):
    backend = "gnome"

    def setUp(self):
        super().setUp()
        shutil.copytree(os.path.dirname(SCRIPT) + "/gnome-extension",
                        f"{self.w.tmp}/.local/share/gnome-shell/extensions/{EXTENSION}")
        write(self.w.tmp + "/.config/glib-2.0/settings/keyfile",
              f"[org/gnome/shell]\nenabled-extensions=['{EXTENSION}']\n"
              "welcome-dialog-last-shown-version='99'\n"
              "[org/gnome/mutter]\ndynamic-workspaces=false\n"
              "[org/gnome/desktop/wm/preferences]\nnum-workspaces=3\n")
        self.env.pop("XDG_CONFIG_HOME", None)
        self.env.pop("XDG_DATA_HOME", None)
        self.compositor = self.program(
            "gnome-shell", "--headless", "--unsafe-mode", "--virtual-monitor", "800x600",
            "--wayland-display", "wayland-g")
        self.socket("wayland-g")
        self.env["WAYLAND_DISPLAY"] = "wayland-g"
        self.until(lambda: "GnomeShell" in self.sh(
            "gdbus", "call", "--session", "-d", "org.freedesktop.DBus", "-o",
            "/org/freedesktop/DBus", "-m", "org.freedesktop.DBus.ListNames"), "extension", 20)
        self.js("Main.overview.hide()")
        time.sleep(1)

    def js(self, code):
        out = self.sh("gdbus", "call", "--session", "-d", "org.gnome.Shell", "-o",
                      "/org/gnome/Shell", "-m", "org.gnome.Shell.Eval",
                      "const find = n => global.get_window_actors().map(a => a.meta_window)"
                      ".find(w => w.title === n); " + code)
        self.assertTrue(out.startswith("(true"), out)
        return out

    def titles(self):
        return self.js("global.get_window_actors().map(a => a.meta_window.title).join()")

    def move(self, name, workspace):
        self.js(f"find('{name}').change_workspace_by_index({workspace - 1}, false)")

    def view(self, workspace):
        self.js("global.workspace_manager.get_workspace_by_index"
                f"({workspace - 1}).activate(global.get_current_time())")

    def minimize(self, name, on):
        self.js(f"find('{name}').{'minimize' if on else 'unminimize'}()")

    def extra(self):
        self.js("find('bb').stick()")
        self.expect(helium=SHOWN)
        self.js("find('bb').unstick()")
        self.move("bb", 2)
        self.expect(helium=HIDDEN)
        # Without the extension nothing is known, so nothing is capped.
        self.js(f"Main.extensionManager.disableExtension('{EXTENSION}')")
        self.expect(term=ORIG, helium=ORIG)
        self.js(f"Main.extensionManager.enableExtension('{EXTENSION}')")


if __name__ == "__main__":
    unittest.main()
