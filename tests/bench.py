#!/usr/bin/env python3
"""What the daemon itself costs, measured from outside on the real process.

    tests/bench.py             about 30 s; compositors are fakes, no root needed

Per workspace switch: the time from the compositor's event until the last cgroup
file has its new value (median and 95th percentile), and the CPU time used (all
threads, from /proc/PID/task/*/schedstat). Then context switches while nothing
happens. This says nothing about battery life; see power-ab.sh for that.
"""
import glob
import statistics
import sys
import time

from fake_compositors import FakeIpc, FakeNiri, con, niri_window, niri_workspace
from fakes import CAP, HELIUM, TERM, FakeHyprland
from harness import DaemonCase

SWITCHES = 300
APPS = 10


class Bench(DaemonCase):
    """Ten apps with two windows each, spread over two workspaces."""

    def runTest(self):
        pass

    def prepare(self):
        self.setUp()
        self.units = [TERM, HELIUM] + [f"app-bench-{i}.scope" for i in range(2, APPS)]
        for i, unit in enumerate(self.units):
            self.w.unit(unit, 100 + i)
        self.pids = [(100 + i, 1 + i % 2) for i in range(APPS) for _ in range(2)]

    def hyprland(self):
        for pid, ws in self.pids:
            self.w.window(pid, ws)
        fake = FakeHyprland(self.w)
        self.env["HYPRLAND_INSTANCE_SIGNATURE"] = "sig"

        def switch(ws):
            self.w.monitors = [self.w.monitor(str(ws))]
            fake.emit(f"workspace>>{ws}", f"workspacev2>>{ws},{ws}")
        return fake, switch

    def sway(self):
        def tree(shown):
            return con(1, "root", [con(2, "output", [con(ws, "workspace", [
                con(10 + n, pid=pid, visible=ws == shown)
                for n, (pid, on) in enumerate(self.pids) if on == ws]) for ws in (1, 2)])])
        fake = FakeIpc(self.w.runtime + "/sway-ipc.1.1.sock", tree(1))

        def switch(ws):
            fake.tree = tree(ws)
            fake.event("workspace", "focus")
        return fake, switch

    def niri(self):
        fake = FakeNiri(self.w.runtime + "/niri.wayland-1.1.sock",
                        [niri_workspace(1, active=True), niri_workspace(2)],
                        [niri_window(n, pid, ws) for n, (pid, ws) in enumerate(self.pids)])
        return fake, lambda ws: fake.event("WorkspaceActivated", id=ws, focused=True)

    def cpu_ns(self):
        total = 0
        for path in glob.glob(f"/proc/{self.daemon.pid}/task/*/schedstat"):
            with open(path) as f:
                total += int(f.read().split()[0])
        return total

    def rss_mb(self):
        with open(f"/proc/{self.daemon.pid}/status") as f:
            return next(int(line.split()[1]) for line in f if line.startswith("VmRSS")) / 1024

    def settled(self, shown):
        for i, unit in enumerate(self.units):
            weight = "200" if 1 + i % 2 == shown else "25"
            if self.w.cg.read(unit, "cpu.weight") != weight or (
                    self.w.cg.read(unit, "cpu.uclamp.max") != ("max" if weight == "200" else CAP)):
                return False
        return True

    def switching(self, name):
        self.prepare()
        fake, switch = getattr(self, name)()
        self.start("power-saver")
        self.until(lambda: self.settled(1), "first state")
        times, before = [], self.cpu_ns()
        for n in range(SWITCHES):
            shown = 2 - n % 2
            began = time.perf_counter()
            switch(shown)
            while not self.settled(shown):
                pass
            times.append((time.perf_counter() - began) * 1e3)
            time.sleep(0.005)
        cpu = (self.cpu_ns() - before) / 1e6 / SWITCHES
        print(f"{name:9} {statistics.median(times):5.2f} ms  "
              f"{statistics.quantiles(times, n=20)[18]:5.2f} ms  {cpu:5.2f} ms CPU  "
              f"{self.rss_mb():.0f} MB", flush=True)
        fake.close()
        self.doCleanups()

    def idle(self, label, profile, hidden, seconds=5):
        self.prepare()
        if not hidden:
            self.pids = [(pid, 1) for pid, _ in self.pids]
        fake, _ = self.hyprland()
        self.start(profile, audio=False)
        if profile != "performance":
            self.until(lambda: self.w.knobs(TERM)[1] == "200", "started")
            if hidden:
                self.audio("idle")
                self.until(lambda: self.w.knobs(HELIUM)[1] == "25", "capped")
        time.sleep(1)
        cpu, switches = self.cpu_ns(), self.wakeups(seconds)
        print(f"{label:34} {switches / seconds:4.1f} wakeups/s  "
              f"{(self.cpu_ns() - cpu) / 1e6 / seconds:.3f} ms CPU/s", flush=True)
        fake.close()
        self.doCleanups()


if __name__ == "__main__":
    print("workspace switch, 10 apps, 20 windows: median, p95, CPU, resident memory")
    for which in sys.argv[1:] or ("hyprland", "sway", "niri"):
        Bench().switching(which)
    print("\nnothing happening")
    Bench().idle("performance", "performance", True)
    Bench().idle("balanced, everything on screen", "balanced", False)
    Bench().idle("power-saver, 5 apps capped", "power-saver", True)
    Bench().idle("balanced, 5 apps capped", "balanced", True)
