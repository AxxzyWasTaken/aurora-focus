"""Runs the real daemon process against a private bus, a fake pw-dump and a fake
cgroup tree. The scheduler counters prove when it sleeps."""
import glob
import os
import subprocess
import sys
import time
import unittest

from fakes import (CAP, HELIUM, PREFIX, SCRIPT, SPOTIFY, TERM, World, pw_bytes, pw_client,
                   pw_node, write)

ORIG, SHOWN, HIDDEN, LIFTED = ("max", "100"), ("max", "200"), (CAP, "25"), ("max", "25")

BUS_CONF = """<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig><type>session</type><listen>unix:path=%s</listen><auth>EXTERNAL</auth>
<policy context="default"><allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/>
<allow own="*"/></policy></busconfig>
"""

# Stands in for power-profiles-daemon: one profile name per input line.
PPD = r"""
import sys
from gi.repository import Gio, GLib
N, P = "org.freedesktop.UPower.PowerProfiles", "/org/freedesktop/UPower/PowerProfiles"
xml = f'<node><interface name="{N}"><property name="ActiveProfile" type="s" access="read"/></interface></node>'
cur = [sys.argv[1]]
bus = Gio.bus_get_sync(Gio.BusType.SYSTEM, None)
bus.register_object(P, Gio.DBusNodeInfo.new_for_xml(xml).interfaces[0], None,
                    lambda *a: GLib.Variant("s", cur[0]), None)
def line(*_):
    s = sys.stdin.readline().strip()
    if not s:
        loop.quit(); return False
    cur[0] = s
    bus.emit_signal(None, P, "org.freedesktop.DBus.Properties", "PropertiesChanged",
                    GLib.Variant("(sa{sv}as)", (N, {"ActiveProfile": GLib.Variant("s", s)}, [])))
    return True
Gio.bus_own_name_on_connection(bus, N, 0, lambda *a: print("up", flush=True), None)
GLib.io_add_watch(0, GLib.IOCondition.IN | GLib.IOCondition.HUP, line)
loop = GLib.MainLoop(); loop.run()
"""


class DaemonCase(unittest.TestCase):
    def setUp(self):
        self.w = World()
        os.chmod(self.w.runtime, 0o700)
        self.addCleanup(self.w.cleanup)
        self.profile_file = self.w.tmp + "/platform/profile"
        write(self.profile_file, "performance\n")

        # fake pw-dump: prints whatever arrives on a fifo, counts its starts
        self.fifo = self.w.tmp + "/pw.fifo"
        self.starts = self.w.tmp + "/pw.starts"
        write(self.w.tmp + "/bin/pw-dump",
              f"#!/bin/sh\necho x >> {self.starts}\nexec cat {self.fifo}\n")
        os.chmod(self.w.tmp + "/bin/pw-dump", 0o755)
        os.mkfifo(self.fifo)
        self.pw = os.open(self.fifo, os.O_RDWR)     # never blocks, never EOF
        self.addCleanup(os.close, self.pw)

        self.env = {**os.environ, "PATH": f"{self.w.tmp}/bin:{os.environ['PATH']}",
                    "XDG_RUNTIME_DIR": self.w.runtime,
                    "DBUS_SYSTEM_BUS_ADDRESS": f"unix:path={self.w.tmp}/bus",
                    "DBUS_SESSION_BUS_ADDRESS": f"unix:path={self.w.tmp}/bus"}
        for name in ("HYPRLAND_INSTANCE_SIGNATURE", "SWAYSOCK", "I3SOCK", "NIRI_SOCKET",
                     "DISPLAY", "WAYLAND_DISPLAY", "XDG_CURRENT_DESKTOP", "XDG_SESSION_TYPE"):
            self.env.pop(name, None)
        self.ppd = self.daemon = None
        self.log = open(self.w.tmp + "/log", "w+")
        self.addCleanup(self.log.close)

    def spawn(self, *cmd, **kw):
        p = subprocess.Popen(cmd, env=self.env, **kw)

        def end():
            if p.poll() is None:
                p.kill()
            p.wait()
            for f in (p.stdin, p.stdout):
                if f:
                    f.close()
        self.addCleanup(end)
        return p

    def start_bus(self):
        write(self.w.tmp + "/bus.conf", BUS_CONF % (self.w.tmp + "/bus"))
        self.spawn("dbus-daemon", f"--config-file={self.w.tmp}/bus.conf", "--nofork",
                   stderr=subprocess.DEVNULL)
        self.until(lambda: os.path.exists(self.w.tmp + "/bus"), "bus")

    def start_ppd(self, profile):
        self.ppd = self.spawn(sys.executable, "-c", PPD, profile, text=True,
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.assertEqual(self.ppd.stdout.readline(), "up\n")

    def profile(self, name):
        self.ppd.stdin.write(name + "\n")
        self.ppd.stdin.flush()

    def args(self, command):
        bin_path = os.environ.get("AURORA_FOCUS_BIN")
        prefix = (bin_path,) if bin_path else (sys.executable, "-B", SCRIPT)
        return (*prefix, command, "--app-slice", self.w.app_root,
                "--app-prefix", PREFIX, "--proc-root", self.w.proc_root,
                "--cpu-root", self.w.cpu_root, "--runtime-dir", self.w.runtime,
                "--platform-profile", self.profile_file)

    def start(self, profile="balanced", audio=True, *options):
        if not os.path.exists(self.w.tmp + "/bus"):
            self.start_bus()
        self.start_ppd(profile)
        self.daemon = self.spawn(*self.args("run"), *options, stderr=self.log)
        if audio:
            self.audio("idle")

    def audio(self, state):
        os.write(self.pw, pw_bytes(pw_client(1, pipewire_sec_pid=200), pw_node(2, 1, state)))

    def until(self, cond, what, timeout=5.0):
        end = time.monotonic() + timeout
        while not cond():
            if time.monotonic() > end:
                self.log.flush()
                with open(self.log.name) as f:
                    self.fail(f"timeout: {what}\n{f.read()}")
            time.sleep(0.005)

    def expect(self, timeout=5.0, **units):
        want = {"term": TERM, "helium": HELIUM, "spotify": SPOTIFY}
        for name, knobs in units.items():
            self.until(lambda: self.w.knobs(want[name]) == knobs, f"{name} {knobs}", timeout)

    def wakeups(self, seconds):
        """Context switches of all threads of the daemon over some seconds."""
        def count():
            total = 0
            for path in glob.glob(f"/proc/{self.daemon.pid}/task/*/status"):
                with open(path) as f:
                    total += sum(int(l.split()[1]) for l in f if "ctxt_switches" in l)
            return total
        before = count()
        time.sleep(seconds)
        return count() - before

    def running_pw_dumps(self):
        with open(f"/proc/{self.daemon.pid}/task/{self.daemon.pid}/children") as f:
            return len(f.read().split())
