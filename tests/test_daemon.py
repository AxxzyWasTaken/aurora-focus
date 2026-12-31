"""The whole daemon, from events to cgroup files, with a fake Hyprland."""
import os
import signal
import subprocess
import threading
import time
import unittest

from fakes import HELIUM, TERM, FakeHyprland
from harness import HIDDEN, LIFTED, ORIG, SHOWN, DaemonCase


class DaemonTest(DaemonCase):
    def setUp(self):
        super().setUp()
        self.env["HYPRLAND_INSTANCE_SIGNATURE"] = "stale"
        self.w.unit(TERM, 100)
        self.w.unit(HELIUM, 200)
        self.w.window(100, 1)
        self.web = self.w.window(200, 2)
        self.hypr = FakeHyprland(self.w)
        self.addCleanup(self.hypr.close)

    # policy end to end

    def test_profiles_and_workspaces(self):
        self.start("performance")
        time.sleep(0.5)
        self.expect(term=ORIG, helium=ORIG)
        self.assertFalse(os.path.exists(self.starts))
        self.profile("balanced")
        self.expect(term=SHOWN, helium=HIDDEN)
        self.w.monitors = [self.w.monitor("2")]
        self.hypr.emit("workspace>>2", "workspacev2>>2,2")
        self.expect(term=HIDDEN, helium=SHOWN)
        self.w.monitors = [self.w.monitor("2", special="special:x")]
        self.w.clients[0]["workspace"] = {"address": "special:x", "name": "special:x"}
        self.hypr.emit("activespecialv2>>special:x,special:x,eDP-1")
        self.expect(term=SHOWN, helium=SHOWN)
        self.profile("power-saver")
        self.w.monitors = [self.w.monitor("2")]
        self.hypr.emit("activespecialv2>>,,eDP-1")
        self.expect(term=HIDDEN, helium=SHOWN)
        self.profile("performance")
        self.expect(term=ORIG, helium=ORIG)
        self.until(lambda: self.running_pw_dumps() == 0, "pw-dump stopped")

    def test_sustained_load_and_cooldown(self):
        self.start()
        self.expect(helium=HIDDEN)
        cores = [1.0]
        done = threading.Event()

        def burn():
            last = time.monotonic()
            while not done.wait(0.05):
                now = time.monotonic()
                self.w.burn(HELIUM, cores[0], now - last)
                last = now
        t = threading.Thread(target=burn)
        t.start()
        try:
            began = time.monotonic()
            self.expect(helium=LIFTED)
            self.assertTrue(1.8 <= time.monotonic() - began <= 3.8)
            cores[0] = 0.02
            self.expect(helium=HIDDEN, timeout=6)
        finally:
            done.set()
            t.join()

    def test_audio(self):
        self.start(audio=False)
        self.expect(term=SHOWN)
        time.sleep(0.3)
        self.expect(helium=ORIG)           # not capped before audio is known
        self.audio("idle")
        self.expect(helium=HIDDEN)
        self.audio("running")
        self.expect(helium=ORIG)
        self.audio("suspended")
        self.expect(helium=HIDDEN)

    def test_audio_source_dies(self):
        self.start()
        self.expect(helium=HIDDEN)
        with open(f"/proc/{self.daemon.pid}/task/{self.daemon.pid}/children") as f:
            os.kill(int(f.read()), signal.SIGKILL)
        self.expect(helium=ORIG)           # unknown again: uncapped
        self.until(lambda: self.running_pw_dumps() == 1, "pw-dump restarted")
        self.audio("idle")
        self.expect(helium=HIDDEN)

    # sleeping

    def test_no_wakeups_on_performance(self):
        self.start("performance", audio=False)
        self.until(lambda: os.path.exists(self.w.state), "daemon up")
        time.sleep(0.7)
        # Only the 2 s thread-sweep timer wakes the daemon in performance mode;
        # cgroups stay untouched and pw-dump is never started.
        self.assertLessEqual(self.wakeups(3), 2)
        self.hypr.emit("workspacev2>>2,2")
        time.sleep(0.3)
        self.expect(term=ORIG, helium=ORIG)
        self.assertFalse(os.path.exists(self.starts))

    def test_no_wakeups_with_nothing_hidden(self):
        self.web["workspace"] = {"id": 1, "name": "1"}
        self.start(audio=False)
        self.expect(term=SHOWN, helium=SHOWN)
        time.sleep(0.7)
        self.assertLessEqual(self.wakeups(3), 2)
        self.assertFalse(os.path.exists(self.starts))

    def test_no_wakeups_on_power_saver_with_hidden_apps(self):
        self.start("power-saver")
        self.expect(helium=HIDDEN)
        time.sleep(0.7)
        self.assertLessEqual(self.wakeups(3), 2)

    def test_no_wakeups_when_only_a_playing_app_is_hidden(self):
        self.start()
        self.audio("running")
        self.expect(term=SHOWN, helium=ORIG)
        time.sleep(0.7)
        self.assertLessEqual(self.wakeups(3), 2)

    def test_one_wakeup_a_second_while_capped(self):
        self.start()
        self.expect(helium=HIDDEN)
        time.sleep(0.7)
        n = self.wakeups(4)
        self.assertTrue(3 <= n <= 10, n)

    def test_focus_changes_do_not_query_hyprland(self):
        self.start()
        self.expect(helium=HIDDEN)
        time.sleep(0.2)
        before = self.hypr.queries
        for _ in range(20):
            self.hypr.emit("activewindow>>a,b", "activewindowv2>>aaaa0000")
        time.sleep(0.3)
        self.assertEqual(self.hypr.queries, before)

    # failure and exit

    def test_sigterm_and_sigint(self):
        for sig in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(sig=sig):
                if self.daemon is None:
                    self.start()
                else:
                    self.daemon = self.spawn(*self.args("run"), stderr=self.log)
                    self.audio("idle")
                self.expect(term=SHOWN, helium=HIDDEN)
                self.daemon.send_signal(sig)
                self.assertEqual(self.daemon.wait(5), 0)
                self.assertEqual((self.w.knobs(TERM), self.w.knobs(HELIUM)), (ORIG, ORIG))

    def test_sigkill_then_reset(self):
        self.start()
        self.expect(term=SHOWN, helium=HIDDEN)
        busy = subprocess.run(self.args("reset"), stderr=subprocess.DEVNULL)
        self.assertEqual(busy.returncode, 1)          # refuses while running
        self.assertEqual(self.w.knobs(HELIUM), HIDDEN)
        self.daemon.kill()
        self.daemon.wait()
        self.assertEqual(self.w.knobs(HELIUM), HIDDEN)
        self.assertEqual(subprocess.run(self.args("reset")).returncode, 0)
        self.assertEqual((self.w.knobs(TERM), self.w.knobs(HELIUM)), (ORIG, ORIG))

    def test_start_recovers_from_an_earlier_crash(self):
        self.start()
        self.expect(helium=HIDDEN)
        self.daemon.kill()
        self.daemon.wait()
        self.profile("performance")
        self.daemon = self.spawn(*self.args("run"), stderr=self.log)
        self.expect(term=ORIG, helium=ORIG)

    def test_internal_error_restores_and_exits(self):
        self.start()
        self.expect(helium=HIDDEN)
        self.w.clients.append("not a window")
        self.hypr.emit("workspacev2>>1,1")
        self.assertEqual(self.daemon.wait(5), 1)
        self.assertEqual((self.w.knobs(TERM), self.w.knobs(HELIUM)), (ORIG, ORIG))

    def test_hyprland_restart(self):
        self.start()
        self.expect(helium=HIDDEN)
        self.hypr.close()
        self.expect(term=ORIG, helium=ORIG)
        self.hypr = FakeHyprland(self.w, "sig2")
        self.addCleanup(self.hypr.close)
        self.expect(term=SHOWN, helium=HIDDEN)

    def test_hyprland_gives_garbage(self):
        self.start()
        self.expect(helium=HIDDEN)
        self.hypr.broken = True
        self.hypr.emit("workspacev2>>1,1")
        self.expect(term=ORIG, helium=ORIG)
        self.hypr.broken = False
        self.expect(term=SHOWN, helium=HIDDEN)

    def test_second_instance_refuses(self):
        self.start()
        self.expect(helium=HIDDEN)
        self.assertEqual(subprocess.run(self.args("run"), env=self.env, timeout=5,
                                        stderr=subprocess.DEVNULL).returncode, 1)
        self.assertEqual(self.w.knobs(HELIUM), HIDDEN)

    def test_platform_profile_fallback(self):
        self.start_bus()                               # no power-profiles-daemon
        self.daemon = self.spawn(*self.args("run"), stderr=self.log)
        self.audio("idle")
        time.sleep(0.5)
        self.expect(helium=ORIG)
        with open(self.profile_file, "w") as f:
            f.write("low-power\n")
        self.expect(term=SHOWN, helium=HIDDEN)
        self.start_ppd("performance")                  # shows up: takes over
        self.expect(term=ORIG, helium=ORIG)


if __name__ == "__main__":
    unittest.main()
