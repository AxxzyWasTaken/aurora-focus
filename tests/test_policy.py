"""Policy, visibility, audio, load tracking and restore, without an event loop."""
import json
import os
import random
import unittest
from unittest import mock

from fakes import (CAP, SCRIPT, DAEMON, DISCORD, HELIUM, HELIUM_KIDS, PREFIX, SESSION, SPOTIFY,
                   TERM, Rig, World, afu, hyprland, pw_bytes, pw_client, pw_node, write)

ORIG, SHOWN, HIDDEN, LIFTED = ("max", "100"), ("max", "200"), (CAP, "25"), ("max", "25")
player = lambda pid: afu.AudioClient(pid, None, None)


class Base(unittest.TestCase):
    def setUp(self):
        self.w = World()
        self.addCleanup(self.w.cleanup)
        self.w.unit(TERM, 100)
        self.w.unit(HELIUM, 200)
        self.term = self.w.window(100, 1)
        self.web = self.w.window(200, 2)
        self.rig = Rig(self.w)
        self.ctl = self.rig.ctl
        patcher = mock.patch.object(afu, "log")
        patcher.start()
        self.addCleanup(patcher.stop)

    def on(self, profile="balanced"):
        self.ctl.set_profile(profile)
        self.rig.look()

    def expect(self, **units):
        names = {"term": TERM, "helium": HELIUM, "kids": HELIUM_KIDS,
                 "spotify": SPOTIFY, "discord": DISCORD}
        for name, knobs in units.items():
            self.assertEqual(self.w.knobs(names[name]), knobs, name)


class Topology(Base):
    def test_cap_is_just_below_an_e_core(self):
        t = self.ctl.topology
        self.assertEqual((t.e_capacity, t.p_capacity, t.cap), (383, 1024, CAP))

    def test_cap_fits_the_e_core_on_any_chip(self):
        for ecap in range(100, 1000):
            util = ecap * afu.CAP_NUM // afu.CAP_DEN
            # what the kernel makes of the percentage (capacity_from_percent)
            pct = int(f"{util * 100 / 1024:.2f}".replace(".", ""))
            kernel = (pct * 1024 + 5000) // 10000
            self.assertLessEqual(kernel, ecap)
            self.assertGreater(kernel, ecap * 0.9)

    def test_symmetric_chip_is_left_alone(self):
        w = World(ecaps=(), pcaps=(1024,) * 4)
        self.addCleanup(w.cleanup)
        self.assertIsNone(afu.read_topology(w.cpu_root))
        rig = Rig(w)
        rig.ctl.set_profile("balanced")
        self.assertFalse(rig.ctl.enforcing)

    def test_eas_blockers(self):
        self.assertEqual(afu.eas_blockers(self.w.cpu_root), [])
        write(self.w.cpu_root + "/cpufreq/policy9/scaling_governor", "performance\n")
        self.assertEqual(afu.eas_blockers(self.w.cpu_root), ["performance"])


class UnitGuard(unittest.TestCase):
    def test_apps(self):
        for name in (TERM, HELIUM, HELIUM_KIDS, SPOTIFY, DISCORD,
                     "app-com.mitchellh.ghostty.service",
                     r"app-dbus\x2d:1.2\x2dorg.gnome.Nautilus.slice/dbus-:1.2-org.gnome.Nautilus@0.service"):
            self.assertEqual(afu.app_unit(name), name)

    def test_never(self):
        for name in (
                "podsd.service", "speakerguardd-v2-session.service", "dconf.service",
                "omarchy-fcitx5.service", "xdg-desktop-portal-gtk.service",
                r"app-graphical.slice/app-Hyprland-omarchy\x2dhyprland\x2dmonitor\x2dwatch-f03c67de.scope",
                "app-graphical.slice/app-Hyprland-waybar-1234.scope",
                "app-Hyprland-hyprlock-1.scope", "app-hypridle@autostart.service",
                "app-pipewire-1.scope", "app-wireplumber-1.scope", "app-aurora-settings-1.scope",
                r"app-xdg\x2ddesktop\x2dportal\x2dhyprland-1.scope",
                r"app-dbus\x2d:1.2\x2dx.slice/dbus-:1.2-org.freedesktop.impl.portal.desktop.folio@0.service",
                r"app-dbus\x2d:1.29\x2dx.slice/dbus-:1.29-org.a11y.atspi.Registry@0.service",
                "app-other.slice/app-x.scope", "app-models.slice/app-x.scope", "app-graphical.slice", ""):
            self.assertIsNone(afu.app_unit(name), name)

    def test_other_desktops(self):
        for name in (
                "app-sway-firefox-1234.scope", "app-niri-foot-1234.scope", "app-i3-gimp-12ab.scope",
                r"app-gnome-org.gnome.Nautilus-1234.scope", r"app-gnome-gnome\x2dterminal-1.scope",
                "app-org.kde.dolphin@0123abcd.service",
                r"app-app\x2dfoo.slice/app-foo@1.service", "app-org.kde.konsole-1234.scope",
                "app-KDE-steam-1.scope", r"app-graphical.slice/app-sway-swayimg-1.scope",
                r"app-xfce4\x2dterminal-1.scope", "app-shellcheck-1.scope"):
            self.assertEqual(afu.app_unit(name), name)
        for name in (
                "kwin_wayland-1.scope", "kwin_x11", "plasmashell", "org.kde.plasmashell",
                "org.kde.kded6", "kded5", "org.kde.krunner", "ksmserver", "gnome-shell", "mutter",
                "org.gnome.Shell", "gnome-session-binary", "gsd-power", "sway", "swaybar", "swayidle",
                "swaync", "swaylock", "niri", "xwayland-satellite", "i3", "i3bar", "i3status-rs",
                "waybar", "mako", "dunst", "polybar", "picom", "bspwm", "sxhkd", "openbox", "xfwm4",
                "xfce4-panel", "pipewire-pulse", "wireplumber", "xdg-desktop-portal-kde",
                "omarchy-menu", "aurora-focus", "cinnamon", "awesome"):
            for desktop in ("", "sway-", "niri-", "i3-", "KDE-", "gnome-", "Hyprland-"):
                for tail in ("-1234.scope", "@autostart.service", ".service"):
                    unit = "app-" + (desktop + name).replace("-", r"\x2d") + tail
                    self.assertIsNone(afu.app_unit(unit), unit)

    def test_outside_app_slice(self):
        cg = afu.Cgroups("/nowhere", PREFIX)
        for path in (SESSION + "/session.slice/wayland-wm@hyprland.desktop.service",
                     SESSION + "/session.slice/app-fake.scope", SESSION, "/", None,
                     SESSION + "/app.slice", SESSION + "/app.slice-evil/app-x.scope"):
            self.assertIsNone(cg.unit_of(path), path)

    def test_delegated_subcgroup_maps_to_its_unit(self):
        self.assertEqual(afu.app_unit(HELIUM + "/surfaces/1.scope"), HELIUM)


class Profiles(Base):
    def test_balanced(self):
        self.on()
        self.expect(term=SHOWN, helium=HIDDEN)
        self.assertTrue(self.ctl.wants_tick)

    def test_power_saver_and_alias(self):
        for name in ("power-saver", "low-power\n"):
            self.ctl.set_profile("performance")
            self.on(name)
            self.expect(term=SHOWN, helium=HIDDEN)
            self.assertFalse(self.ctl.wants_tick)

    def test_performance_restores_everything(self):
        self.on()
        self.ctl.set_profile("performance")
        self.expect(term=ORIG, helium=ORIG)
        self.assertEqual(self.w.knobs("app-graphical.slice"), ORIG)
        self.assertFalse(self.ctl.enforcing or self.ctl.wants_tick or self.ctl.wants_audio)

    def test_performance_never_writes(self):
        with mock.patch.object(self.w.cg, "write") as wr:
            self.ctl.set_profile("performance")
            self.ctl.set_profile("unknown-profile")
            self.ctl.set_profile(None)
            wr.assert_not_called()

    def test_direct_switch_between_enforcing_profiles(self):
        self.on()
        self.rig.run(HELIUM, 1.0, 3)
        self.expect(helium=LIFTED)
        self.ctl.set_profile("power-saver")
        self.expect(term=SHOWN, helium=HIDDEN)
        self.ctl.set_profile("balanced")
        self.expect(helium=HIDDEN)
        self.assertTrue(self.ctl.wants_tick)

    def test_source_never_looks_at_the_power_supply(self):
        with open(SCRIPT) as f:
            self.assertNotIn("power_supply", f.read())


class Visibility(Base):
    def test_workspace_switch(self):
        self.on()
        self.w.monitors = [self.w.monitor("2")]
        self.rig.look(rescan=False)
        self.expect(term=HIDDEN, helium=SHOWN)

    def test_one_visible_window_is_enough(self):
        self.w.window(200, 1)     # second Helium window next to the terminal
        self.on()
        self.expect(helium=SHOWN)

    def test_shared_cgroup_of_two_processes(self):
        self.w.add_to(HELIUM, 201, 1)
        self.w.window(201, 1)     # another process with its own window
        self.on()
        self.expect(helium=SHOWN)

    def test_children_in_another_unit(self):
        # Helium's main process moves to its own scope, its children stay behind.
        self.w.unit(HELIUM_KIDS, 210, ppid=200)
        self.w.add_to(HELIUM_KIDS, 211, 210)
        self.on()
        self.expect(helium=HIDDEN, kids=HIDDEN)
        self.w.monitors = [self.w.monitor("2")]
        self.rig.look(rescan=False)
        self.expect(helium=SHOWN, kids=SHOWN)

    def test_app_started_from_a_terminal_in_its_own_scope(self):
        self.w.unit(SPOTIFY, 300, ppid=100)
        self.w.window(300, 5)
        self.on()
        self.expect(term=SHOWN, spotify=HIDDEN)

    def test_special_workspace(self):
        self.web["workspace"] = {"address": "special:term", "type": "special", "name": "special:term"}
        self.on()
        self.expect(helium=HIDDEN)
        self.w.monitors = [self.w.monitor("1", special="special:term")]
        self.rig.look(rescan=False)
        self.expect(term=SHOWN, helium=SHOWN)
        self.w.monitors = [self.w.monitor("1")]
        self.rig.look(rescan=False)
        self.expect(helium=HIDDEN)

    def test_special_workspace_by_id(self):
        self.web["workspace"] = {"id": -98, "name": "special:x"}
        self.w.monitors[0]["specialWorkspace"] = {"id": -98, "name": "special:x"}
        self.on()
        self.expect(helium=SHOWN)

    def test_no_special_workspace_matches_nothing(self):
        self.web["workspace"] = {"id": 0, "name": ""}
        self.w.monitors[0]["specialWorkspace"] = {"id": 0, "name": ""}
        self.on()
        self.expect(helium=HIDDEN)

    def test_second_monitor(self):
        self.w.monitors.append(self.w.monitor("2", mid=1))
        self.on()
        self.expect(term=SHOWN, helium=SHOWN)
        self.w.monitors[1]["disabled"] = True
        self.rig.look()
        self.expect(helium=HIDDEN)

    def test_pinned_window(self):
        self.web["pinned"] = True
        self.on()
        self.expect(helium=SHOWN)

    def test_background_tab_of_a_group(self):
        self.web["workspace"] = self.term["workspace"]
        self.web["hidden"] = True
        self.on()
        self.expect(term=SHOWN, helium=HIDDEN)

    def test_hyprland_visible_field_is_not_trusted(self):
        self.assertTrue(self.web["visible"])
        self.on()
        self.expect(helium=HIDDEN)

    def test_window_in_the_compositor_cgroup_is_never_touched(self):
        self.w.process(500, 1, SESSION + "/session.slice/wayland-wm@hyprland.desktop.service")
        self.w.window(500, 7)
        self.on()
        self.assertEqual(set(self.ctl.classes), {TERM, HELIUM})

    def test_units_without_windows_are_never_touched(self):
        self.w.unit("app-quiet-1.scope", 901)
        self.on()
        self.assertEqual(self.w.knobs(DAEMON), ORIG)
        self.assertEqual(self.w.knobs("app-quiet-1.scope"), ORIG)

    def test_visible_app_in_a_slice_lifts_the_slice(self):
        self.on()
        self.assertEqual(self.w.knobs("app-graphical.slice"), ("max", "200"))
        self.w.monitors = [self.w.monitor("2")]
        self.rig.look()
        self.assertEqual(self.w.knobs("app-graphical.slice"), ORIG)


class Lifecycle(Base):
    def test_closed_to_tray_stays_hidden(self):
        self.on()
        self.w.clients.remove(self.web)
        self.rig.look()
        self.expect(helium=HIDDEN)

    def test_window_process_gone_but_unit_alive(self):
        self.w.add_to(HELIUM, 201, 1)
        self.on()
        self.w.clients.remove(self.web)
        self.w.kill(200)
        self.rig.look()
        self.expect(helium=HIDDEN)

    def test_app_exits(self):
        self.on()
        self.w.clients.remove(self.web)
        self.w.kill(200)
        self.w.remove_unit(HELIUM)
        self.rig.look()
        self.assertEqual(set(self.ctl.classes), {TERM})
        self.assertNotIn(HELIUM, self.rig.enf.touched)
        self.assertFalse(self.ctl.wants_tick)

    def test_process_moves_to_another_unit_without_a_window_event(self):
        self.on()
        self.w.unit(SPOTIFY, 200)
        self.rig.look(rescan=False)
        self.expect(spotify=HIDDEN)

    def test_recreated_unit_gets_fresh_originals(self):
        self.on()
        self.w.remove_unit(HELIUM)
        self.w.unit(HELIUM, 200, weight=70)
        self.rig.look()
        self.expect(helium=HIDDEN)
        self.ctl.release()
        self.expect(helium=("max", "70"))

    def test_pid_reuse(self):
        self.on()
        self.w.process(200, 1, f"{PREFIX}/{SPOTIFY}", start=9999)
        self.w.unit(SPOTIFY)
        write(f"{self.w.app_root}/{SPOTIFY}/cgroup.procs", "200\n")
        self.w.clients.remove(self.web)
        self.rig.look()
        self.assertNotIn(SPOTIFY, [u for a in self.ctl.apps.apps.values()
                                   if a.start == 200 for u in a.units])

    def test_unit_vanishes_during_apply(self):
        self.on("performance")
        self.ctl.set_profile("balanced")
        real = self.w.cg.write

        def racing(rel, knob, value):
            if rel == HELIUM and os.path.exists(f"{self.w.app_root}/{rel}"):
                self.w.remove_unit(HELIUM)
            real(rel, knob, value)
        with mock.patch.object(self.w.cg, "write", racing):
            self.rig.look()
        self.expect(term=SHOWN)


class Audio(Base):
    def test_unknown_audio_state_means_no_caps(self):
        self.ctl.audio = None
        self.on()
        self.expect(term=SHOWN, helium=ORIG)
        self.assertTrue(self.ctl.wants_audio)
        self.assertFalse(self.ctl.wants_tick)
        self.ctl.set_audio(frozenset())
        self.expect(helium=HIDDEN)

    def test_playing_app_is_left_alone(self):
        self.on()
        self.ctl.set_audio(frozenset({player(200)}))
        self.expect(helium=ORIG)
        self.assertFalse(self.ctl.wants_tick)
        self.ctl.set_audio(frozenset())
        self.expect(helium=HIDDEN)

    def test_exempt_in_power_saver_too(self):
        self.on("power-saver")
        self.ctl.set_audio(frozenset({player(200)}))
        self.expect(helium=ORIG)

    def test_audio_child_exempts_every_unit_of_the_app(self):
        self.w.unit(HELIUM_KIDS, 210, ppid=200)
        self.on()
        self.ctl.set_audio(frozenset({player(210)}))
        self.expect(helium=ORIG, kids=ORIG)

    def test_audio_of_another_app_changes_nothing(self):
        self.on()
        self.ctl.set_audio(frozenset({player(900), player(424242), player(None)}))
        self.expect(helium=HIDDEN)

    def test_flatpak_by_instance(self):
        self.w.unit(DISCORD, 300)
        self.w.window(300, 4)
        self.on()
        self.expect(discord=HIDDEN)
        write(self.w.runtime + "/.flatpak/777/pid", "300")
        self.ctl.set_audio(frozenset({afu.AudioClient(None, "777", "com.discordapp.Discord")}))
        self.expect(discord=ORIG, helium=HIDDEN)

    def test_flatpak_by_name(self):
        self.w.unit(DISCORD, 300)
        self.w.window(300, 4)
        self.on()
        self.ctl.set_audio(frozenset({afu.AudioClient(None, None, "com.discordapp.Discord")}))
        self.expect(discord=ORIG, helium=HIDDEN)


class Graph(unittest.TestCase):
    NATIVE = pw_client(1, pipewire_sec_pid=11, application_process_id=99)
    PULSE = pw_client(2, client_api="pipewire-pulse", pipewire_sec_pid=5,
                      application_process_id="22")

    def test_pids(self):
        flatpak = {"id": 3, "type": "PipeWire:Interface:Client", "info": {"props": {
            "client.api": "pipewire-pulse", "application.process.id": 2,
            "pipewire.access.portal.app_id": "org.x.Y",
            "pipewire.access.portal.instance_id": "777"}}}
        g = afu.AudioGraph()
        self.assertTrue(g.feed(pw_bytes(self.NATIVE, self.PULSE, flatpak, pw_node(10, 1),
                                        pw_node(11, 2, cls="Stream/Input/Audio"), pw_node(12, 3))))
        self.assertEqual(g.active(), {player(11), player(22),
                                      afu.AudioClient(None, "777", "org.x.Y")})

    def test_state_changes_and_removal(self):
        g = afu.AudioGraph()
        g.feed(pw_bytes(self.NATIVE, pw_node(10, 1, "idle")))
        self.assertEqual(g.active(), frozenset())
        g.feed(pw_bytes(pw_node(10, 1, "running")))
        self.assertEqual(g.active(), {player(11)})
        g.feed(pw_bytes({"id": 10, "info": None}))
        self.assertEqual(g.active(), frozenset())

    def test_sinks_and_video_do_not_count(self):
        g = afu.AudioGraph()
        g.feed(pw_bytes(self.NATIVE, pw_node(10, 1, cls="Audio/Sink"),
                        pw_node(11, 1, cls="Stream/Input/Video"),
                        {"id": 12, "type": "PipeWire:Interface:Node", "info": {"props": None}}))
        self.assertEqual(g.active(), frozenset())

    def test_any_chunking(self):
        data = (pw_bytes(self.NATIVE, pw_node(10, 1)) + b"[\n]\n" +
                pw_bytes(self.PULSE) + pw_bytes(pw_node(11, 2)))
        rnd = random.Random(1)
        for size in (1, 2, 3, 7, 64, len(data)):
            for _ in range(5):
                g, i, updates = afu.AudioGraph(), 0, 0
                while i < len(data):
                    n = size if size < 4 else rnd.randint(1, size)
                    updates += g.feed(data[i:i + n])
                    i += n
                self.assertGreaterEqual(updates, 1)
                self.assertEqual(g.active(), {player(11), player(22)})
                self.assertEqual(g.buf, b"")

    def test_bare_empty_update(self):
        g = afu.AudioGraph()
        g.feed(b"[]\n" + pw_bytes(self.NATIVE, pw_node(10, 1)))
        self.assertEqual(g.active(), {player(11)})


class SustainedLoad(Base):
    def test_pegged_thread_is_lifted_within_three_seconds(self):
        self.on()
        self.rig.run(HELIUM, 1.0, 1)
        self.expect(helium=HIDDEN)
        self.rig.run(HELIUM, 1.0, 1)
        self.expect(helium=LIFTED, term=SHOWN)

    def test_parallel_compile(self):
        self.on()
        self.rig.run(HELIUM, 4.0, 2)
        self.expect(helium=LIFTED)

    def test_chatter_and_short_bursts_stay_capped(self):
        self.on()
        for cores in (0.05, 0.2, 0.5, 0.8):
            self.rig.run(HELIUM, cores, 20)
            self.expect(helium=HIDDEN)
        for _ in range(10):
            self.rig.run(HELIUM, 2.0, 1)
            self.rig.run(HELIUM, 0.1, 1)
            self.expect(helium=HIDDEN)

    def test_cooldown(self):
        self.on()
        self.rig.run(HELIUM, 2.0, 3)
        self.rig.run(HELIUM, 0.05, 2)
        self.expect(helium=LIFTED)
        self.rig.run(HELIUM, 0.05, 1)
        self.expect(helium=HIDDEN)

    def test_gap_in_a_build_does_not_end_it(self):
        self.on()
        self.rig.run(HELIUM, 4.0, 3)
        for _ in range(5):
            self.rig.run(HELIUM, 0.0, 2)
            self.rig.run(HELIUM, 1.0, 1)
        self.expect(helium=LIFTED)

    def test_no_flapping_for_any_constant_demand(self):
        # A fixed demand uses fewer core-seconds once it runs on a P core.
        ratio = 383 / 1024
        for percent in range(5, 200, 5):
            with self.subTest(percent=percent):
                demand = percent / 100      # in E cores
                self.ctl.set_profile("performance")
                self.on()
                flips, last = 0, False
                for _ in range(60):
                    lifted = self.ctl.classes[HELIUM] == afu.PROMOTED
                    flips += lifted != last
                    last = lifted
                    self.rig.run(HELIUM, demand * ratio if lifted else min(demand, 4), 1)
                self.assertLessEqual(flips, 1)

    def test_power_saver_never_lifts(self):
        self.on("power-saver")
        self.rig.run(HELIUM, 4.0, 10)
        self.expect(helium=HIDDEN)

    def test_becoming_visible_forgets_the_load(self):
        self.on()
        self.rig.run(HELIUM, 1.0, 3)
        self.w.monitors = [self.w.monitor("2")]
        self.rig.look()
        self.expect(helium=SHOWN)
        self.w.monitors = [self.w.monitor("1")]
        self.rig.look()
        self.expect(helium=HIDDEN)

    def test_usage_before_hiding_does_not_count(self):
        self.w.monitors = [self.w.monitor("2")]
        self.on()
        self.w.burn(HELIUM, 10, 100)
        self.w.monitors = [self.w.monitor("1")]
        self.rig.look()
        self.rig.run(HELIUM, 0.1, 3)
        self.expect(helium=HIDDEN)

    def test_one_long_sample_is_not_enough(self):
        self.on()
        self.w.burn(HELIUM, 1.0, 60)
        self.rig.clock.now += 60
        self.ctl.tick()
        self.expect(helium=HIDDEN)

    def test_units_are_judged_one_by_one(self):
        self.w.unit(SPOTIFY, 300)
        self.w.window(300, 4)
        self.on()
        self.rig.run(HELIUM, 1.0, 3)
        self.expect(helium=LIFTED, spotify=HIDDEN)

    def test_unreadable_counter(self):
        self.on()
        os.unlink(f"{self.w.app_root}/{HELIUM}/cpu.stat")
        self.rig.clock.now += 1
        self.ctl.tick()
        self.expect(helium=HIDDEN)


class Timer(Base):
    def test_only_runs_with_a_capped_or_lifted_unit(self):
        self.assertFalse(self.ctl.wants_tick)
        self.on()
        self.assertTrue(self.ctl.wants_tick)
        self.rig.run(HELIUM, 1.0, 3)
        self.assertTrue(self.ctl.wants_tick)      # waiting for the cooldown
        self.web["workspace"] = self.term["workspace"]
        self.rig.look()
        self.assertFalse(self.ctl.wants_tick)     # nothing hidden

    def test_quiet_tick_writes_nothing(self):
        self.on()
        with mock.patch.object(self.w.cg, "write") as wr, \
                mock.patch.object(self.rig.enf, "_save") as save:
            self.rig.run(HELIUM, 0.1, 10)
            wr.assert_not_called()
            save.assert_not_called()


class Events(unittest.TestCase):
    def test_kinds(self):
        for line, need in (("workspace>>2", "refresh"), ("workspacev2>>2,2", "refresh"),
                           ("movewindow>>a,2", "refresh"), ("movewindowv2>>a,2,2", "refresh"),
                           ("activespecial>>special:term,eDP-1", "refresh"),
                           ("activespecialv2>>,,eDP-1", "refresh"),
                           ("monitoradded>>HDMI-A-1", "refresh"),
                           ("monitorremoved>>HDMI-A-1", "refresh"),
                           ("openwindow>>a,2,foot,foot", "rescan"), ("closewindow>>a", "rescan"),
                           ("activewindowv2>>aa", None), ("activewindowv2>>", None),
                           ("activewindowv2>>bb", "refresh"),
                           ("windowtitlev2>>a,workspace>>2", None), ("activelayout>>k,x", None)):
            self.assertEqual(hyprland.EventParser().feed(line.encode() + b"\n", {"aa"}), need, line)

    def test_split_reads(self):
        p = hyprland.EventParser()
        self.assertIsNone(p.feed(b"works", set()))
        self.assertEqual(p.feed(b"pace>>2\nopenwin", set()), "refresh")
        self.assertEqual(p.feed(b"dow>>a,b\n", set()), "rescan")


class Restore(Base):
    def crash(self):
        """A fresh process with nothing but the state file."""
        return afu.Enforcer(self.w.cg, self.w.state)

    def test_release_puts_back_original_values(self):
        self.w.unit(SPOTIFY, 300, weight=42, uclamp="80.00")
        self.w.window(300, 4)
        self.on()
        self.expect(spotify=HIDDEN)
        self.ctl.release()
        self.expect(term=ORIG, helium=ORIG, spotify=("80.00", "42"))

    def test_recover_after_a_crash(self):
        self.w.unit(SPOTIFY, 300, weight=42)
        self.w.window(300, 4)
        self.on()
        self.assertTrue(self.crash().recover())
        self.expect(term=ORIG, helium=ORIG, spotify=("max", "42"))
        self.assertEqual(self.w.knobs("app-graphical.slice"), ORIG)
        self.assertFalse(os.path.exists(self.w.state))

    def test_recover_without_a_usable_state_file(self):
        for text in (None, "", "{", "[]", '{"touched": 3}', '{"x": 1}'):
            with self.subTest(text=text):
                self.on("power-saver")
                os.unlink(self.w.state)
                if text is not None:
                    write(self.w.state, text)
                self.assertTrue(self.crash().recover())
                self.expect(term=ORIG, helium=ORIG)
                self.assertEqual(self.w.knobs("app-graphical.slice"), ORIG)
                self.ctl.set_profile("performance")
                self.rig.enf._saved = None

    def test_crash_at_every_write(self):
        """Die before the n-th write, for every n, and recover."""
        real = self.w.cg.write
        n = 0
        while True:
            left = [n]

            def dying(*args):
                if left[0] == 0:
                    raise KeyboardInterrupt
                left[0] -= 1
                real(*args)
            rig = Rig(self.w)
            rig.ctl.set_profile("balanced")
            died = False
            with mock.patch.object(self.w.cg, "write", dying):
                try:
                    rig.look()
                except KeyboardInterrupt:
                    died = True
            self.assertTrue(self.crash().recover())
            self.expect(term=ORIG, helium=ORIG)
            self.assertEqual(self.w.knobs("app-graphical.slice"), ORIG)
            if not died:
                break
            n += 1
        self.assertEqual(n, 4)     # slice, terminal, Helium twice

    def test_recover_skips_a_recreated_unit(self):
        self.on()
        with open(self.w.state) as f:
            state = json.load(f)
        state["touched"][HELIUM]["ino"] += 1
        state["touched"][HELIUM]["cpu.weight"] = "7"
        write(self.w.state, json.dumps(state))
        self.w.unit(HELIUM, 200, weight=60)
        self.crash().recover()
        self.expect(helium=("max", "60"))

    def test_refused_write_is_reported_and_retried(self):
        self.on()
        real = self.w.cg.write

        def refuse(rel, knob, value):
            if rel == HELIUM:
                raise PermissionError(1, "no")
            real(rel, knob, value)
        with mock.patch.object(self.w.cg, "write", refuse):
            self.assertFalse(self.crash().recover())
            self.rig.look()
            self.ctl.release()
        self.assertIn(HELIUM, self.rig.enf.touched)
        self.ctl.release()
        self.expect(helium=ORIG)

    def test_unit_gone_before_its_originals_were_read(self):
        self.rig.enf.apply({"app-gone-1.scope": {"cpu.uclamp.max": CAP, "cpu.weight": "25"}})
        self.assertEqual(self.rig.enf.touched, {})
        self.assertTrue(self.crash().recover())

    def test_visible_first(self):
        self.on()
        self.w.monitors = [self.w.monitor("2")]
        order = []
        with mock.patch.object(self.w.cg, "write", lambda *a: order.append(a)):
            self.rig.look()
        self.assertEqual(order[0][0], "app-graphical.slice")   # restore
        self.assertLess(order.index((HELIUM, "cpu.uclamp.max", "max")),
                        order.index((TERM, "cpu.uclamp.max", CAP)))

    def test_weight_rewritten_by_systemd_is_corrected(self):
        self.on()
        self.w.cg.write(HELIUM, "cpu.weight", "100")
        self.rig.look()
        self.expect(helium=HIDDEN)


if __name__ == "__main__":
    unittest.main()
