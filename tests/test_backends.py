"""Every backend against a fake that speaks its protocol, and detection."""
import json
import os
import random
import struct
import subprocess
import sys
import time
import unittest
from unittest import mock

from fakes import HELIUM, SCRIPT, TERM, FakeHyprland  # first: it sets sys.path

import backends
from backends import i3ipc, kwin, x11
from backends.base import Snapshot, make_snapshot
from backends.niri import Niri
from fake_compositors import (GNOME, KWIN, XCLIENT, FakeIpc, FakeNiri, con, have,
                              niri_window, niri_workspace)
from harness import HIDDEN, ORIG, SHOWN, DaemonCase

ROOT = os.path.dirname(SCRIPT)


def seen(tree):
    return {cid for cid, _, shown in i3ipc.windows(tree) if shown}


class Detection(unittest.TestCase):
    def order(self, desktop):
        return backends.candidates("auto", {"XDG_CURRENT_DESKTOP": desktop})

    def test_own_desktop_first_x11_last(self):
        for desktop, first in (("Hyprland", "hyprland"), ("sway", "sway"), ("niri", "niri"),
                               ("i3", "i3"), ("KDE", "kwin"), ("GNOME", "gnome"),
                               ("ubuntu:GNOME", "gnome"), ("XFCE", "hyprland"), ("", "hyprland")):
            order = self.order(desktop)
            self.assertEqual((order[0], order[-1]), (first, "x11"), desktop)
            self.assertEqual(sorted(order), sorted(backends.BACKENDS))

    def test_explicit_choice_is_the_only_one(self):
        self.assertEqual(backends.candidates("sway", {"XDG_CURRENT_DESKTOP": "KDE"}), ["sway"])

    def test_nothing_running(self):
        with mock.patch.dict(os.environ, {"DBUS_SESSION_BUS_ADDRESS": "unix:path=/nowhere"},
                             clear=True):
            found, _ = backends.connect("auto", "/nowhere", lambda f: f, None, None)
        self.assertIsNone(found)


class MakeSnapshot(unittest.TestCase):
    def test_it(self):
        self.assertEqual(make_snapshot([(1, 10, True), (2, 10, False), (3, 11, False),
                                        (4, None, True), (5, 0, True), (6, -1, True), (7, 1, True)]),
                         Snapshot({10, 11}, {10}, {1}))


class SwayTree(unittest.TestCase):
    def test_sway_says_what_is_visible(self):
        tree = con(1, "root", [con(2, "output", [
            con(3, "workspace", [con(4, pid=10, visible=True), con(5, pid=11, visible=False)]),
            con(6, "workspace", [con(7, pid=12, visible=False)],
                [con(8, "floating_con", pid=13, visible=True)])])])
        self.assertEqual({c for c, _, _ in i3ipc.windows(tree)}, {4, 5, 7, 8})
        self.assertEqual(seen(tree), {4, 8})


class I3Tree(unittest.TestCase):
    """i3 has no "visible"; layout as in a real tree, dock areas included."""

    @staticmethod
    def tree(*workspaces, front=None, name="eDP-1"):
        content = con(90, nodes=workspaces, focus=[front] if front else None)
        return con(91, "output", [con(92, "dockarea", [con(93, window=93)], layout="dockarea"),
                                  content], focus=[90, 92], layout="output", name=name)

    def test_front_workspace(self):
        out = self.tree(con(10, "workspace", [con(11, window=1)]),
                        con(20, "workspace", [con(21, window=2)]), front=20)
        self.assertEqual(seen(con(1, "root", [out])), {93, 21})

    def test_every_output_shows_one(self):
        a = self.tree(con(10, "workspace", [con(11, window=1)]))
        b = self.tree(con(20, "workspace", [con(21, window=2)]))
        self.assertLessEqual({11, 21}, seen(con(1, "root", [a, b])))

    def test_tabs_and_nesting(self):
        for layout in ("tabbed", "stacked"):
            ws = con(10, "workspace", [
                con(11, window=1),
                con(12, nodes=[con(13, window=3), con(14, nodes=[con(15, window=5),
                                                                con(16, window=6)])],
                    layout=layout, focus=[14, 13])])
            self.assertEqual(seen(con(1, "root", [self.tree(ws)])), {93, 11, 15, 16})

    def test_focus_on_a_floating_window_hides_no_tab(self):
        ws = con(10, "workspace", [con(11, window=1), con(12, window=2)],
                 [con(13, "floating_con", [con(14, window=4)])], layout="tabbed",
                 focus=[13, 12, 11])
        self.assertEqual(seen(con(1, "root", [self.tree(ws)])), {93, 11, 12, 14})

    def test_scratchpad(self):
        ws = con(10, "workspace", floating=[con(11, "floating_con", [con(12, window=2)])])
        self.assertEqual(seen(con(1, "root", [self.tree(ws, name="__i3")])), set())


class IpcFraming(unittest.TestCase):
    MESSAGES = b"".join(i3ipc.pack(kind, json.dumps({"change": change}).encode())
                        for kind, change in ((i3ipc.WINDOW, "title"), (i3ipc.WORKSPACE, "focus"),
                                             (i3ipc.WINDOW, "new"), (i3ipc.WINDOW, "title")))

    def test_header(self):
        self.assertEqual(i3ipc.pack(4), b"i3-ipc" + struct.pack("=II", 0, 4))

    def test_any_chunking(self):
        rng = random.Random(1)
        for _ in range(200):
            b, data, got = i3ipc.Sway("/x"), self.MESSAGES, []
            while data:
                n = rng.randint(1, len(data))
                got.append(b.feed(data[:n]))
                data = data[n:]
            self.assertIn("rescan", got)
            self.assertEqual(b.rest, b"")

    def test_strongest_wins_within_one_read(self):
        ev = lambda kind, change: i3ipc.pack(kind, json.dumps({"change": change}).encode())
        b = i3ipc.Sway("/x")
        self.assertEqual(b.feed(ev(i3ipc.WINDOW, "move") + ev(i3ipc.WINDOW, "title")), "refresh")
        self.assertEqual(b.feed(self.MESSAGES), "rescan")

    def test_what_matters(self):
        b = i3ipc.Sway("/x")
        for kind, change, need in (
                (i3ipc.WINDOW, "new", "rescan"), (i3ipc.WINDOW, "close", "rescan"),
                (i3ipc.WINDOW, "move", "refresh"), (i3ipc.WINDOW, "focus", "refresh"),
                (i3ipc.WINDOW, "fullscreen_mode", "refresh"), (i3ipc.WINDOW, "floating", "refresh"),
                (i3ipc.WINDOW, "title", None), (i3ipc.WINDOW, "urgent", None),
                (i3ipc.WINDOW, "mark", None), (i3ipc.WORKSPACE, "focus", "refresh"),
                (i3ipc.WORKSPACE, "move", "refresh"), (i3ipc.WORKSPACE, "rename", None),
                (i3ipc.OUTPUT, "unspecified", "refresh"), (i3ipc.BINDING, "run", "refresh")):
            self.assertEqual(b.feed(i3ipc.pack(kind, json.dumps({"change": change}).encode())),
                             need, change)

    def test_garbage(self):
        with self.assertRaises(ValueError):
            i3ipc.Sway("/x").feed(b"HTTP/1.1 400 Bad Request")


class NiriEvents(unittest.TestCase):
    def setUp(self):
        self.b = Niri("/x")
        self.ev("WorkspacesChanged", workspaces=[
            niri_workspace(1, active=True), niri_workspace(2), niri_workspace(3, "DP-1", True),
            niri_workspace(4, None, True)])
        self.assertIsNone(self.b.snapshot())       # half the state is no state
        self.assertEqual(self.ev("WindowsChanged", windows=[
            niri_window(10, 100, 1), niri_window(20, 200, 2), niri_window(30, 300, 3),
            niri_window(40, 400, 4), niri_window(50, None, 1), niri_window(60, 600, None)]), "rescan")

    def ev(self, name, **body):
        return self.b.feed(FakeNiri.line(name, **body))

    def visible(self):
        return self.b.snapshot().visible_pids

    def test_initial_state(self):
        self.assertEqual(self.b.snapshot(),
                         Snapshot({100, 200, 300, 400, 600}, {100, 300}, {10, 30}))

    def test_workspace_switch_is_per_output(self):
        self.assertEqual(self.ev("WorkspaceActivated", id=2, focused=True), "refresh")
        self.assertEqual(self.visible(), {200, 300})

    def test_window_moves(self):
        self.assertEqual(self.ev("WindowOpenedOrChanged", window=niri_window(20, 200, 1)), "refresh")
        self.assertEqual(self.visible(), {100, 200, 300})

    def test_open_and_close(self):
        self.assertEqual(self.ev("WindowOpenedOrChanged", window=niri_window(70, 700, 1)), "rescan")
        self.assertIn(700, self.visible())
        self.assertEqual(self.ev("WindowClosed", id=70), "rescan")
        self.assertNotIn(700, self.b.snapshot().window_pids)

    def test_noise(self):
        self.assertIsNone(self.ev("WindowOpenedOrChanged", window=niri_window(10, 100, 1, "new title")))
        self.assertIsNone(self.ev("WindowFocusChanged", id=10))
        self.assertIsNone(self.ev("WorkspaceActiveWindowChanged", workspace_id=1, active_window_id=10))
        self.assertIsNone(self.ev("SomethingFromTheFuture", x=[1]))

    def test_split_reads_and_garbage(self):
        line = FakeNiri.line("WorkspaceActivated", id=2, focused=True)
        self.assertIsNone(self.b.feed(line[:9]))
        self.assertEqual(self.b.feed(line[9:]), "refresh")
        with self.assertRaises(ValueError):
            self.b.feed(b"nonsense\n")


class X11Pieces(unittest.TestCase):
    def test_on_screen(self):
        for args, want in (((True, False, 0, 0, False), True), ((False, False, 0, 0, False), False),
                           ((True, True, 0, 0, False), False),
                           # mapped on another desktop: the other monitor of a tiling WM,
                           ((True, False, 1, 0, False), True),
                           # but hidden under a compositor that never unmaps
                           ((True, False, 1, 0, True), False), ((True, False, 0, 0, True), True),
                           ((True, False, x11.ALL_DESKTOPS, 0, True), True),
                           ((True, False, None, 0, True), True), ((True, False, 1, None, True), True)):
            self.assertEqual(x11.on_screen(*args), want, args)

    def test_window_managers_that_keep_windows_mapped(self):
        for name in ("GNOME Shell", "Mutter (Muffin)", "KWin", "Marco", "compiz"):
            self.assertTrue(x11.KEEPS_MAPPED.search(name), name)
        for name in ("i3", "bspwm", "Openbox", "Xfwm4", "awesome", "LG3D", "qtile"):
            self.assertFalse(x11.KEEPS_MAPPED.search(name), name)

    def test_display_names(self):
        for name, want in ((":0", "0"), (":10.1", "10"), ("unix:3", "3"), ("host:0", None),
                           ("localhost:10.0", None), ("", None), (None, None)):
            self.assertEqual(x11.display_number(name), want, name)

    def test_cookies(self):
        def entry(host, number, cookie, name=b"MIT-MAGIC-COOKIE-1"):
            return struct.pack(">H", 256) + b"".join(
                struct.pack(">H", len(f)) + f for f in (host, number, name, cookie))
        data = (entry(b"other", b"0", b"A") + entry(b"me", b"1", b"B") + entry(b"me", b"0", b"C") +
                entry(b"me", b"0", b"D", b"XDM-AUTHORIZATION-1"))
        self.assertEqual(x11.find_cookie(data, "0", "me")[1], b"C")
        self.assertEqual(x11.find_cookie(data, "0", "renamed")[1], b"A")
        self.assertEqual(x11.find_cookie(data, "5", "me"), (b"", b""))
        self.assertEqual(x11.find_cookie(data[:-3], "0", "me")[1], b"C")

    def test_event_chunks(self):
        b = x11.X11("/x")
        b.display.atoms = {a: i + 1 for i, a in enumerate(x11.ATOMS)}
        prop = lambda atom: struct.pack("=BxHII16x", x11.PROPERTY, 0, 5, atom).ljust(32, b"\0")
        other = prop(99) + bytes([22]) + bytes(31)
        generic = struct.pack("=BxHI", x11.GENERIC, 0, 2) + bytes(24 + 8)
        self.assertIsNone(b.feed(other + generic + bytes(32)))
        self.assertEqual(b.feed(prop(2) + other), "refresh")
        self.assertEqual(b.feed(prop(1) + prop(2)), "rescan")
        self.assertIsNone(b.feed(prop(2)[:20]))
        self.assertEqual(b.feed(prop(2)[20:]), "refresh")
        self.assertEqual(b.rest, b"")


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
        self.assertEqual(self.wakeups(2), 0)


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
        self.assertEqual(self.ipc.subscribed, i3ipc.EVENTS)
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
        self.profile("performance")            # takes its script out again
        self.expect(term=ORIG, helium=ORIG)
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
        name = kwin.script_name(self.script_files()[0])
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
                              kwin.PATH, kwin.INTERFACE + ".Update", 'string:[["b", 200, true]]'],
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
        p = self.spawn(sys.executable, "-B", "-c", XCLIENT, ROOT, text=True,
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
        self.do(self.a, "set", "_NET_WM_DESKTOP", x11.ALL_DESKTOPS)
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
