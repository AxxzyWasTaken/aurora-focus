"""Every backend against a fake that speaks its protocol, plus KWin script."""
import json
import os
import subprocess
import sys
import time
import unittest

from fakes import HELIUM, ROOT, TERM, FakeHyprland
from fake_compositors import (GNOME, KWIN, XCLIENT, FakeIpc, FakeNiri, con, have,
                              niri_window, niri_workspace)
from harness import HIDDEN, ORIG, SHOWN, DaemonCase

ALL_DESKTOPS = 0xFFFFFFFF
I3IPC_EVENTS = ["window", "workspace", "output", "binding"]
KWIN_PATH = "/io/github/axxzywastaken/AuroraFocus"
KWIN_INTERFACE = "io.github.axxzywastaken.AuroraFocus"


def kwin_script_name(path):
    return "aurora-" + os.path.splitext(os.path.basename(path))[0]


@unittest.skipUnless(have("node"), "node is not installed")
class KWinScript(unittest.TestCase):
    """What kwin.js sends, with a mock of KWin's scripting API."""
    MOCK = r"""
const fs = require("fs"), vm = require("vm");
const signal = () => { const f = []; return {connect: x => f.push(x), fire: a => f.forEach(x => x(a))}; };
const one = {id: "1"}, two = {id: "2"}, left = {name: "L"}, right = {name: "R"};
const win = (id, pid, o) => Object.assign({internalId: id, pid, minimized: false, deleted: false,
    onAllDesktops: false, desktops: [one], activities: [], output: left, minimizedChanged: signal(),
    desktopsChanged: signal(), activitiesChanged: signal(), outputChanged: signal()}, o);
const list = [win("a", 10), win("b", 20, {desktops: [two]}), win("c", 30, {onAllDesktops: true}),
    win("d", 40, {activities: ["work"]}), win("e", 50, {desktops: [two], output: right}), win("f", 0)];
const sent = [], perScreen = {L: one, R: one};
const workspace = {windowList: () => list, currentDesktop: one, currentActivity: "home",
    currentDesktopForScreen: s => perScreen[s.name]};
for (const s of ["windowAdded", "windowRemoved", "currentDesktopChanged", "desktopsChanged",
                 "currentActivityChanged", "screensChanged"]) workspace[s] = signal();
const show = () => JSON.parse(sent.at(-1)[4]).filter(w => w[2]).map(w => w[0]).join("");
const log = [];
vm.runInNewContext(fs.readFileSync(process.argv[2], "utf8"), {workspace, callDBus: (...a) => sent.push(a)});
log.push(show());
perScreen.R = two; workspace.currentDesktopChanged.fire(); log.push(show());
workspace.currentActivity = "work"; workspace.currentActivityChanged.fire(); log.push(show());
list[0].minimized = true; list[0].minimizedChanged.fire(); log.push(show());
const before = sent.length; workspace.desktopsChanged.fire(); log.push(sent.length - before);
const g = win("g", 60); list.push(g); workspace.windowAdded.fire(g); log.push(show());
g.desktops = [two]; g.desktopsChanged.fire(); log.push(show());
delete workspace.currentDesktopForScreen; workspace.currentDesktop = two;
workspace.currentDesktopChanged.fire(); log.push(show());
console.log(log.join(" "));
"""

    def test_it(self):
        out = subprocess.run(["node", "-", ROOT + "/backends/kwin.js"], input=self.MOCK,
                             capture_output=True, text=True)
        self.assertEqual(out.stdout.split(),
                         ["ac", "ace", "acde", "cde", "0", "cdeg", "cde", "bceg"], out.stderr)


class Fake(DaemonCase):
    """The daemon with one of the fakes; app 100 is on screen, 200 is not."""

    def setUp(self):
        super().setUp()
        self.w.unit(TERM, 100)
        self.w.unit(HELIUM, 200)

    def lines(self):
        self.log.flush()
        with open(self.log.name) as f:
            return f.read()

    def quiet(self):
        time.sleep(0.7)
        # Only the 2 s thread-sweep timer should wake the daemon while idle.
        self.assertLessEqual(self.wakeups(2), 2)


class SwayDaemon(Fake):
    def setUp(self):
        super().setUp()
        self.term, self.web = con(4, pid=100, visible=True), con(7, pid=200, visible=False)
        self.ipc = FakeIpc(self.w.runtime + "/sway-ipc.1001.77.sock", con(1, "root", [
            con(2, "output", [con(3, "workspace", [self.term]), con(6, "workspace", [self.web])])]))
        self.addCleanup(self.ipc.close)

    def swap(self):
        self.term["visible"], self.web["visible"] = self.web["visible"], self.term["visible"]

    def test_sway(self):
        self.start("power-saver")              # found without $SWAYSOCK
        self.expect(term=SHOWN, helium=HIDDEN)
        self.assertEqual(self.ipc.subscribed, I3IPC_EVENTS)
        self.assertIn("backend sway", self.lines())
        out = subprocess.run(self.args("status"), capture_output=True, text=True).stdout
        self.assertIn("profile power-saver, backend sway, E-core cap 35.06 %", out)
        self.assertNotIn("left alone", out)
        self.swap()
        self.ipc.event("workspace", "focus", cut=5)
        self.expect(term=HIDDEN, helium=SHOWN)
        n = self.ipc.queries
        for _ in range(10):
            self.ipc.event("window", "title")
        self.quiet()
        self.assertEqual(self.ipc.queries, n)
        self.profile("performance")
        self.expect(term=ORIG, helium=ORIG)

    def test_garbage_then_restart(self):
        self.start("power-saver")
        self.expect(helium=HIDDEN)
        self.ipc.garbage = True
        self.ipc.event("window", "move")
        self.expect(term=ORIG, helium=ORIG)
        self.ipc.garbage = False
        self.expect(helium=HIDDEN)
        self.ipc.send(b"this is not i3 IPC at all")
        self.expect(helium=ORIG)               # reconnects by itself
        self.expect(helium=HIDDEN)
        self.ipc.close()
        self.expect(term=ORIG, helium=ORIG)

    def test_status_names_what_cannot_be_steered(self):
        self.w.process(100, 1, "/user.slice/user-1001.slice/session-2.scope")
        os.unlink(f"{self.w.app_root}/{TERM}/cgroup.procs")
        os.unlink(f"{self.w.app_root}/{HELIUM}/cpu.uclamp.max")
        self.start("power-saver")
        out = lambda: subprocess.run(self.args("status"), capture_output=True, text=True).stdout
        self.until(lambda: "1 processes with windows are outside app.slice" in out(), "outside")
        self.until(lambda: "1 units have no cpu.uclamp.max" in out(), "no controller")

    def test_environment_names_the_socket(self):
        self.ipc.close()
        self.env["SWAYSOCK"] = self.w.tmp + "/elsewhere.sock"
        ipc = FakeIpc(self.env["SWAYSOCK"], self.ipc.tree)
        self.addCleanup(ipc.close)
        self.start("power-saver")
        self.expect(helium=HIDDEN)

    def test_the_sessions_own_compositor_wins(self):
        self.w.window(200, 1)                  # Hyprland would say the opposite
        self.w.window(100, 2)
        hypr = FakeHyprland(self.w)
        self.addCleanup(hypr.close)
        self.env["XDG_CURRENT_DESKTOP"] = "sway"
        self.start("power-saver")
        self.expect(term=SHOWN, helium=HIDDEN)
        self.assertEqual(hypr.queries, 0)

    def test_override(self):
        self.start("power-saver", True, "--backend", "niri")
        time.sleep(0.5)
        self.expect(term=ORIG, helium=ORIG)
        self.assertEqual(self.ipc.queries, 0)
        self.assertIn("no supported compositor", self.lines())


class NiriDaemon(Fake):
    def setUp(self):
        super().setUp()
        self.niri = FakeNiri(self.w.runtime + "/niri.wayland-1.77.sock",
                             [niri_workspace(1, active=True), niri_workspace(2)],
                             [niri_window(10, 100, 1), niri_window(20, 200, 2)])
        self.addCleanup(self.niri.close)

    def test_niri(self):
        self.start("power-saver")
        self.expect(term=SHOWN, helium=HIDDEN)
        self.niri.event("WorkspaceActivated", cut=7, id=2, focused=True)
        self.expect(term=HIDDEN, helium=SHOWN)
        self.niri.event("WindowOpenedOrChanged", window=niri_window(10, 100, 2))
        self.expect(term=SHOWN, helium=SHOWN)
        self.quiet()
        self.assertEqual(self.niri.queries, 1)
        self.niri.close()
        self.expect(term=ORIG, helium=ORIG)


class BusDaemon(Fake):
    fake = ""

    def setUp(self):
        super().setUp()
        self.start_bus()

    def compositor(self, windows, *args):
        p = self.spawn(sys.executable, "-c", self.fake, json.dumps(windows), *args, text=True,
                       stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.assertEqual(p.stdout.readline(), "up\n")
        self.peer = p

    def tell(self, value):
        self.peer.stdin.write(json.dumps(value) + "\n")
        self.peer.stdin.flush()


class KWinDaemon(BusDaemon):
    fake = KWIN

    def script_files(self):
        return [f for f in os.listdir(self.w.runtime + "/aurora-focus") if f.endswith(".js")]

    def test_kwin(self):
        self.compositor([["a", 100, True], ["b", 200, False]])
        self.start("power-saver")
        self.expect(term=SHOWN, helium=HIDDEN)
        self.tell([["a", 100, False], ["b", 200, True]])
        self.expect(term=HIDDEN, helium=SHOWN)
        self.quiet()
        self.profile("performance")
        self.expect(term=ORIG, helium=ORIG)
        self.daemon.terminate()
        self.daemon.wait(timeout=5)
        self.until(lambda: not self.script_files(), "script file removed")
        calls = [self.peer.stdout.readline().split()[0] for _ in range(3)]
        self.assertEqual(calls, ["loadScript", "start", "unloadScript"])

    def test_kwin_restart(self):
        self.compositor([["a", 100, True], ["b", 200, False]])
        self.start("power-saver")
        self.expect(helium=HIDDEN)
        self.peer.kill()
        self.expect(term=ORIG, helium=ORIG)
        self.compositor([["a", 100, True], ["b", 200, False]])
        self.expect(term=SHOWN, helium=HIDDEN)

    def test_reset_after_sigkill_unloads_the_script(self):
        self.compositor([["a", 100, True], ["b", 200, False]])
        self.start("power-saver")
        self.expect(helium=HIDDEN)
        self.daemon.kill()
        self.daemon.wait()
        name = kwin_script_name(self.script_files()[0])
        self.assertEqual(subprocess.run(self.args("reset"), env=self.env).returncode, 0)
        self.assertEqual(self.script_files(), [])
        self.assertEqual(self.w.knobs(HELIUM), ORIG)
        calls = [self.peer.stdout.readline().split() for _ in range(3)]
        self.assertEqual(calls[2], ["unloadScript", name])

    def test_only_kwin_may_report(self):
        self.compositor([["a", 100, True], ["b", 200, False]])
        self.start("power-saver")
        self.expect(helium=HIDDEN)
        with open(f"{self.w.runtime}/aurora-focus/{self.script_files()[0]}") as f:
            address = f.read().split('callDBus("')[1].split('"')[0]
        out = subprocess.run(["dbus-send", "--session", "--print-reply", f"--dest={address}",
                              KWIN_PATH, KWIN_INTERFACE + ".Update", 'string:[["b", 200, true]]'],
                             env=self.env, capture_output=True, text=True)
        self.assertEqual(out.returncode, 0, out.stderr)
        time.sleep(0.3)
        self.assertEqual(self.w.knobs(HELIUM), HIDDEN)


class GnomeDaemon(BusDaemon):
    fake = GNOME

    def test_gnome(self):
        self.compositor([[1, 100, True], [2, 200, False]])
        self.start("power-saver")
        self.expect(term=SHOWN, helium=HIDDEN)
        self.tell([[1, 100, False], [2, 200, True]])
        self.expect(term=HIDDEN, helium=SHOWN)
        self.quiet()
        self.tell("disable")
        self.expect(term=ORIG, helium=ORIG)
        self.tell("enable")
        self.expect(term=HIDDEN, helium=SHOWN)
        self.peer.kill()
        self.expect(term=ORIG, helium=ORIG)

    def test_waits_for_the_extension_without_polling(self):
        self.compositor([[1, 100, True], [2, 200, False]], "off")
        self.start("power-saver", audio=False)
        self.until(lambda: "extension is not enabled" in self.lines(), "hint")
        self.quiet()
        self.expect(term=ORIG, helium=ORIG)
        self.tell("enable")
        self.expect(term=SHOWN)


@unittest.skipUnless(have("Xvfb"), "Xvfb is not installed")
class X11Daemon(Fake):
    """A real X server, with the test as the window manager."""

    def setUp(self):
        super().setUp()
        r, w = os.pipe()
        self.xserver = self.spawn("Xvfb", "-displayfd", str(w), "-nolisten", "tcp", "-noreset",
                                  pass_fds=(w,), stderr=subprocess.DEVNULL)
        os.close(w)
        with os.fdopen(r) as f:
            self.env["DISPLAY"] = ":" + f.readline().strip()
        self.wm, self.a, self.b = self.client(), self.client(TERM), self.client(HELIUM)
        for c in (self.a, self.b):
            self.do(c, "map")

    def client(self, unit=None):
        p = self.spawn(sys.executable, "-B", "-c", XCLIENT, text=True,
                       stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        p.window = int(p.stdout.readline())
        if unit:
            self.w.unit(unit, p.pid)
        return p

    def do(self, client, *cmd):
        client.stdin.write(" ".join(map(str, cmd)) + "\n")
        client.stdin.flush()
        self.assertEqual(client.stdout.readline(), "ok\n")

    def manage(self, name):
        self.do(self.wm, "set", "_NET_WM_NAME", name)
        self.do(self.wm, "root", "_NET_SUPPORTING_WM_CHECK", self.wm.window)
        self.do(self.wm, "root", "_NET_CURRENT_DESKTOP", 0)
        self.do(self.wm, "root", "_NET_CLIENT_LIST", self.a.window, self.b.window)
        self.do(self.a, "set", "_NET_WM_DESKTOP", 0)
        self.do(self.b, "set", "_NET_WM_DESKTOP", 1)

    def test_window_manager_that_unmaps(self):
        self.manage("some tiling wm")
        self.start("power-saver")
        self.expect(term=SHOWN, helium=SHOWN)  # mapped: may be on another monitor
        self.do(self.b, "unmap")
        self.expect(term=SHOWN, helium=HIDDEN)
        self.do(self.a, "set", "_NET_WM_STATE", "_NET_WM_STATE_HIDDEN")
        self.do(self.b, "map")
        self.expect(term=HIDDEN, helium=SHOWN)
        self.quiet()
        self.xserver.kill()
        self.expect(term=ORIG, helium=ORIG)

    def test_window_manager_that_keeps_windows_mapped(self):
        self.manage("Mutter (Muffin)")
        self.start("power-saver")
        self.expect(term=SHOWN, helium=HIDDEN)
        self.do(self.wm, "root", "_NET_CURRENT_DESKTOP", 1)
        self.expect(term=HIDDEN, helium=SHOWN)
        self.do(self.a, "set", "_NET_WM_DESKTOP", ALL_DESKTOPS)
        self.expect(term=SHOWN, helium=SHOWN)

    def test_window_added_later(self):
        self.manage("Mutter")
        self.do(self.wm, "root", "_NET_CLIENT_LIST", self.a.window)
        self.start("power-saver")
        self.expect(term=SHOWN)
        self.do(self.wm, "root", "_NET_CLIENT_LIST", self.a.window, self.b.window)
        self.expect(helium=HIDDEN)
        self.do(self.b, "set", "_NET_WM_DESKTOP", 0)
        self.expect(helium=SHOWN)
        self.b.kill()                          # its id is still in the list
        self.do(self.wm, "root", "_NET_CURRENT_DESKTOP", 1)
        self.expect(term=HIDDEN)

    def test_i3_asks_the_x_server_for_pids(self):
        ipc = FakeIpc(self.w.runtime + "/i3/ipc-socket.77", con(1, "root", [con(2, "output", [
            con(3, nodes=[con(4, "workspace", [con(5, window=self.a.window)]),
                          con(6, "workspace", [con(7, window=self.b.window)])], focus=[4, 6])])]))
        self.addCleanup(ipc.close)
        self.start("power-saver")
        self.expect(term=SHOWN, helium=HIDDEN)
        self.assertIn("backend i3", self.lines())
        ipc.tree["nodes"][0]["nodes"][0]["focus"] = [6, 4]
        ipc.event("workspace", "focus")
        self.expect(term=HIDDEN, helium=SHOWN)
        self.quiet()

    def test_no_window_manager(self):
        self.start("power-saver")
        self.until(lambda: "no EWMH window manager" in self.lines(), "reason")
        self.expect(term=ORIG, helium=ORIG)


if __name__ == "__main__":
    unittest.main()
