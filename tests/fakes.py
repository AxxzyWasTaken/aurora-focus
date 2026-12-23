"""Fake cgroup tree, /proc, sysfs, Hyprland and PipeWire for the tests."""
import importlib.machinery
import importlib.util
import json
import os
import shutil
import socket
import sys
import tempfile
import threading

SCRIPT = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
                      "aurora-focus")
sys.dont_write_bytecode = True
sys.path.insert(0, os.path.dirname(SCRIPT))
_loader = importlib.machinery.SourceFileLoader("afu", SCRIPT)
afu = importlib.util.module_from_spec(importlib.util.spec_from_loader("afu", _loader))
_loader.exec_module(afu)
from backends import hyprland  # noqa: E402

SESSION = "/user.slice/user-1001.slice/user@1001.service"
PREFIX = SESSION + "/app.slice"
CAP = "35.06"

TERM = "app-graphical.slice/app-Hyprland-com.mitchellh.ghostty-1a2b.scope"
HELIUM = "app-org.chromium.Chromium-7059.scope"
HELIUM_KIDS = "app-launcher-gio-1797980601266569484.service"
SPOTIFY = "app-launcher-gio-1797980892399466527.service"
DISCORD = "app-flatpak-com.discordapp.Discord-4242.scope"
DAEMON = "podsd.service"


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(str(text))


class World:
    def __init__(self, ecaps=(383,) * 4, pcaps=(1024,) * 10, governor="schedutil"):
        self.tmp = tempfile.mkdtemp(prefix="afu-")
        self.app_root = self.tmp + "/cg" + PREFIX
        self.proc_root = self.tmp + "/proc"
        self.cpu_root = self.tmp + "/cpu"
        self.runtime = self.tmp + "/run"
        self.state = self.runtime + "/aurora-focus/state.json"
        os.makedirs(os.path.dirname(self.state))
        os.makedirs(self.proc_root)
        write(self.app_root + "/cpu.uclamp.max", "max\n")
        for i, cap in enumerate((*ecaps, *pcaps)):
            write(f"{self.cpu_root}/cpu{i}/cpu_capacity", f"{cap}\n")
        write(self.cpu_root + "/cpufreq/policy0/scaling_governor", governor)
        self.cg = afu.Cgroups(self.app_root, PREFIX)
        self.monitors = [self.monitor("1")]
        self.clients = []
        self.usage = {}
        self.unit(DAEMON, 900)

    def cleanup(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    # cgroups and processes

    def unit(self, rel, *pids, ppid=1, weight=100, uclamp="max"):
        base = f"{self.app_root}/{rel}"
        parent = os.path.dirname(rel)
        if parent and not os.path.exists(f"{self.app_root}/{parent}/cpu.weight"):
            self._knobs(f"{self.app_root}/{parent}", 100, "max")
        self._knobs(base, weight, uclamp)
        self.usage[rel] = 0
        write(base + "/cgroup.procs", "".join(f"{p}\n" for p in pids))
        for pid in pids:
            self.process(pid, ppid, f"{PREFIX}/{rel}")

    def _knobs(self, base, weight, uclamp):
        write(base + "/cpu.weight", f"{weight}\n")
        write(base + "/cpu.uclamp.max", f"{uclamp}\n")
        write(base + "/cpu.stat", "usage_usec 0\nuser_usec 0\n")

    def process(self, pid, ppid, cgroup, start=None):
        write(f"{self.proc_root}/{pid}/stat",
              f"{pid} (a (b) c) S {ppid} " + "0 " * 17 + f"{start or pid} 0 0\n")
        write(f"{self.proc_root}/{pid}/cgroup", f"0::{cgroup}\n")

    def add_to(self, rel, pid, ppid):
        with open(f"{self.app_root}/{rel}/cgroup.procs", "a") as f:
            f.write(f"{pid}\n")
        self.process(pid, ppid, f"{PREFIX}/{rel}")

    def kill(self, pid):
        shutil.rmtree(f"{self.proc_root}/{pid}")

    def remove_unit(self, rel):
        shutil.rmtree(f"{self.app_root}/{rel}")

    def burn(self, rel, cores, seconds):
        self.usage[rel] += int(cores * seconds * 1e6)
        # Atomic: the daemon under test reads this file at any moment.
        path = f"{self.app_root}/{rel}/cpu.stat"
        write(path + ".new", f"usage_usec {self.usage[rel]}\nuser_usec 0\n")
        os.replace(path + ".new", path)

    def knobs(self, rel):
        return self.cg.read(rel, "cpu.uclamp.max"), self.cg.read(rel, "cpu.weight")

    # Hyprland

    @staticmethod
    def monitor(ws, special="", mid=0, **extra):
        return {"id": mid, "disabled": False,
                "activeWorkspace": {"id": int(ws) if ws.isdigit() else -1337, "name": ws},
                "specialWorkspace": {"address": special, "type": "", "name": special}, **extra}

    def window(self, pid, ws, **extra):
        name = str(ws)
        wsd = {"name": name, "address": name}
        if name.isdigit():
            wsd["id"] = int(name)
        win = {"address": f"0x{0xaaaa0000 + len(self.clients):x}", "mapped": True,
               "hidden": False, "visible": True, "pinned": False,
               "workspace": wsd, "monitor": 0, "pid": pid, **extra}
        self.clients.append(win)
        return win

    def snapshot(self):
        return hyprland.take_snapshot(self.monitors, self.clients)


class Clock:
    now = 1000.0

    def __call__(self):
        return self.now


class Rig:
    """Controller + Enforcer on a World, driven by hand."""

    def __init__(self, world):
        self.w = world
        self.clock = Clock()
        self.enf = afu.Enforcer(world.cg, world.state)
        self.ctl = afu.Controller(world.cg, afu.Proc(world.proc_root), self.enf,
                                  afu.read_topology(world.cpu_root), world.runtime,
                                  self.clock)
        self.ctl.audio = frozenset()

    def look(self, rescan=True):
        self.ctl.set_snapshot(self.w.snapshot(), rescan)

    def run(self, rel, cores, seconds):
        """Burn CPU for some seconds, ticking once a second."""
        for _ in range(seconds):
            self.w.burn(rel, cores, 1)
            self.clock.now += 1
            self.ctl.tick()


def pw_node(oid, client, state="running", cls="Stream/Output/Audio"):
    return {"id": oid, "type": "PipeWire:Interface:Node",
            "info": {"state": state, "props": {"media.class": cls, "client.id": client}}}


def pw_client(oid, **props):
    return {"id": oid, "type": "PipeWire:Interface:Client",
            "info": {"props": {k.replace("_", "."): v for k, v in props.items()}}}


def pw_bytes(*objs):
    return (json.dumps(list(objs), indent=2) + "\n").encode()


class FakeHyprland:
    """Both sockets of a compositor whose answers come from a World."""

    def __init__(self, world, signature="sig"):
        self.w = world
        self.dir = f"{world.runtime}/hypr/{signature}"
        os.makedirs(self.dir)
        self.queries = 0
        self.broken = False
        self.conns = []
        self.req = self._listen(".socket.sock", self._answer)
        self.ev = self._listen(".socket2.sock", self.conns.append)

    def _listen(self, name, handler):
        srv = socket.socket(socket.AF_UNIX)
        srv.bind(f"{self.dir}/{name}")
        srv.listen()

        def loop():
            while True:
                try:
                    conn, _ = srv.accept()
                except OSError:
                    return
                handler(conn)
        threading.Thread(target=loop, daemon=True).start()
        return srv

    def _answer(self, conn):
        with conn:
            cmd = conn.recv(100)
            self.queries += 1
            data = self.w.monitors if cmd == b"j/monitors" else self.w.clients
            conn.sendall(b"nonsense" if self.broken else json.dumps(data).encode())

    def emit(self, *lines):
        for conn in self.conns:
            conn.sendall("".join(f"{line}\n" for line in lines).encode())

    def close(self):
        for sock in (self.req, self.ev):
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            sock.close()
        for conn in self.conns:
            conn.close()
        self.conns.clear()
        shutil.rmtree(self.dir, ignore_errors=True)
