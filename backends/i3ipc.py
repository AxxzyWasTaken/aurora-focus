"""Sway and i3: the binary i3 IPC protocol."""
import glob
import json
import os
import struct

from .base import SocketBackend, make_snapshot, recv_exactly, stronger, unix_connect
from .x11 import Display

MAGIC = b"i3-ipc"
HEADER = struct.Struct("=6sII")
SUBSCRIBE, GET_TREE = 2, 4
EVENT = 1 << 31
WORKSPACE, OUTPUT, WINDOW, BINDING = (EVENT | n for n in (0, 1, 3, 5))

# Changing the layout (say, from tabbed to split) sends no event of its own.
# "binding", which follows every key binding that ran, is there to notice it. A
# script can still do it unseen until the next event, so even a focus change
# between two windows that were on screen has to be looked at.
EVENTS = ["window", "workspace", "output", "binding"]
IGNORED_CHANGES = {WINDOW: {"title", "urgent", "mark"}, WORKSPACE: {"rename", "urgent"}}


def pack(kind, payload=b""):
    return HEADER.pack(MAGIC, len(payload), kind) + payload


def unpack_header(data):
    magic, size, kind = HEADER.unpack(data)
    if magic != MAGIC:
        raise ValueError("not an i3 IPC message")
    return size, kind


def windows(tree):
    """Yield (container id, node, on screen) for every window in the tree.

    Sway says itself what is on screen. i3 does not, so follow the focus: each
    output shows its first workspace in focus order, and a tabbed or stacked
    container its first child.
    """
    def walk(node, shown):
        kids = node.get("nodes", [])
        if node.get("pid") or node.get("window"):
            yield node["id"], node, node.get("visible", shown)
        kind = node.get("type")
        one = node.get("layout") in ("tabbed", "stacked") or (
            kind == "con" and any(k.get("type") == "workspace" for k in kids))
        front = (node.get("focus") or [None])[0]
        if kind == "output" and node.get("name", "").startswith("__"):
            shown = False    # the scratchpad
        for kid in kids:
            # The focus may be on a floating window; then every tab counts.
            tucked = one and front in {k["id"] for k in kids} and kid["id"] != front
            yield from walk(kid, shown and not tucked)
        for kid in node.get("floating_nodes", []):
            yield from walk(kid, shown)
    return walk(tree, True)


class IpcBackend(SocketBackend):
    env = ""
    pattern = ""

    def __init__(self, *args):
        super().__init__(*args)
        self.path = None
        self.rest = b""
        self.display = None

    def _candidates(self):
        path = os.environ.get(self.env)
        found = sorted(glob.glob(f"{self.runtime_dir}/{self.pattern}"),
                       key=os.path.getmtime, reverse=True)
        return ([path] if path else []) + found

    def open(self):
        for path in self._candidates():
            try:
                sock = unix_connect(path)
            except OSError:
                continue
            try:
                sock.sendall(pack(SUBSCRIBE, json.dumps(EVENTS).encode()))
                if not self._reply(sock).get("success"):
                    raise ValueError("subscription refused")
            except (OSError, ValueError):
                sock.close()
                raise
            self.path = path
            return sock
        return None

    @staticmethod
    def _reply(sock):
        size, _kind = unpack_header(recv_exactly(sock, HEADER.size))
        return json.loads(recv_exactly(sock, size))

    def close(self):
        super().close()
        if self.display:
            self.display.close()
            self.display = None

    def feed(self, data):
        self.rest += data
        need = None
        while len(self.rest) >= HEADER.size:
            size, kind = unpack_header(self.rest[:HEADER.size])
            end = HEADER.size + size
            if len(self.rest) < end:
                break
            event = json.loads(self.rest[HEADER.size:end])
            self.rest = self.rest[end:]
            need = stronger(need, self._judge(kind, event))
        return need

    def _judge(self, kind, event):
        change = event.get("change")
        if kind == WINDOW and change in ("new", "close"):
            return "rescan"
        if change in IGNORED_CHANGES.get(kind, ()):
            return None
        return "refresh"

    def snapshot(self):
        with unix_connect(self.path) as sock:
            sock.sendall(pack(GET_TREE))
            found = list(windows(self._reply(sock)))
        pids = self._x11_pids([n["window"] for _, n, _ in found if not n.get("pid")])
        return make_snapshot([(wid, node.get("pid") or pids.get(node.get("window")), seen)
                              for wid, node, seen in found])

    def _x11_pids(self, xids):
        """i3 only knows X11 window ids; the X server knows whose they are."""
        if not xids:
            return {}
        if self.display is None:
            self.display = Display()
        return self.display.pids(xids)


class Sway(IpcBackend):
    name = "sway"
    env = "SWAYSOCK"
    pattern = "sway-ipc.*.sock"


class I3(IpcBackend):
    name = "i3"
    env = "I3SOCK"
    pattern = "i3/ipc-socket.*"
