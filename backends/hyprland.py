"""Hyprland: event stream on .socket2.sock, state from .socket.sock."""
import glob
import json
import os

from .base import SocketBackend, make_snapshot, unix_connect

RESCAN_EVENTS = {"openwindow", "closewindow"}
REFRESH_EVENTS = {
    "workspace", "workspacev2", "movewindow", "movewindowv2",
    "activespecial", "activespecialv2", "moveworkspace", "moveworkspacev2",
    "renameworkspace", "monitoradded", "monitoraddedv2", "monitorremoved",
    "monitorremovedv2", "togglegroup", "moveintogroup", "moveoutofgroup",
    "pin", "minimized",
}


def _workspace_keys(ws):
    ws = ws or {}
    keys = set()
    if ws.get("name"):
        keys.add(("name", ws["name"]))
    if ws.get("id"):  # 0 and "" both mean "no workspace"
        keys.add(("id", ws["id"]))
    return keys


def take_snapshot(monitors, clients):
    """Work out which windows are on screen.

    Hyprland's own "visible" field is true for every mapped window, on hidden
    workspaces too, so visibility comes from the monitors' active workspaces.
    """
    shown = set()
    for mon in monitors:
        if not mon.get("disabled"):
            shown |= _workspace_keys(mon.get("activeWorkspace"))
            shown |= _workspace_keys(mon.get("specialWorkspace"))
    return make_snapshot([
        (win.get("address", "").removeprefix("0x"), win.get("pid", -1),
         # "hidden" is set for the tabs of a group that are not in front.
         not win.get("hidden") and bool(
             win.get("pinned") or _workspace_keys(win.get("workspace")) & shown))
        for win in clients if win.get("mapped", True)])


class EventParser:
    """Turn the event stream into None, "refresh" or "rescan" per read."""

    def __init__(self):
        self.rest = b""

    def feed(self, data, visible_ids):
        *lines, self.rest = (self.rest + data).split(b"\n")
        need = None
        for line in lines:
            name, _, arg = line.decode("utf-8", "replace").partition(">>")
            if name in RESCAN_EVENTS:
                return "rescan"
            # Focus moves constantly but only changes what is on screen when it
            # brings another tab of a group to the front.
            if name in REFRESH_EVENTS or (
                    name == "activewindowv2" and arg not in visible_ids | {"", ","}):
                need = "refresh"
        return need


class Hyprland(SocketBackend):
    name = "hyprland"

    def __init__(self, *args):
        super().__init__(*args)
        self.base = f"{self.runtime_dir}/hypr"
        self.dir = None
        self.parser = EventParser()
        self.visible_ids = set()

    def _candidates(self):
        sig = os.environ.get("HYPRLAND_INSTANCE_SIGNATURE")
        dirs = sorted(glob.glob(f"{self.base}/*/"), key=os.path.getmtime, reverse=True)
        # The environment goes stale when Hyprland restarts within the session.
        return ([f"{self.base}/{sig}/"] if sig else []) + dirs

    def open(self):
        for path in self._candidates():
            try:
                sock = unix_connect(path + ".socket2.sock")
            except OSError:
                continue
            self.dir = path
            return sock
        return None

    def feed(self, data):
        return self.parser.feed(data, self.visible_ids)

    def _query(self, command):
        with unix_connect(self.dir + ".socket.sock") as sock:
            sock.sendall(command)
            chunks = []
            while chunk := sock.recv(65536):
                chunks.append(chunk)
        return json.loads(b"".join(chunks).decode("utf-8", "replace"))

    def snapshot(self):
        self.visible_ids = set()
        snap = take_snapshot(self._query(b"j/monitors"), self._query(b"j/clients"))
        self.visible_ids = snap.visible_ids
        return snap
