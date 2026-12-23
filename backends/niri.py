"""niri: a stream of JSON events that starts with the complete state."""
import glob
import json
import os

from .base import SocketBackend, make_snapshot, recv_exactly, stronger, unix_connect


class Niri(SocketBackend):
    name = "niri"

    def __init__(self, *args):
        super().__init__(*args)
        self.rest = b""
        self.windows = None       # id -> (pid, workspace id)
        self.workspaces = None    # id -> [output, is shown on it]

    def _candidates(self):
        path = os.environ.get("NIRI_SOCKET")
        found = sorted(glob.glob(f"{self.runtime_dir}/niri.*.sock"),
                       key=os.path.getmtime, reverse=True)
        return ([path] if path else []) + found

    def open(self):
        for path in self._candidates():
            try:
                sock = unix_connect(path)
            except OSError:
                continue
            try:
                sock.sendall(b'"EventStream"\n')
                reply = b""
                while not reply.endswith(b"\n"):
                    reply += recv_exactly(sock, 1)
                if "Ok" not in json.loads(reply):
                    raise ValueError("event stream refused")
            except (OSError, ValueError):
                sock.close()
                raise
            return sock
        return None

    def feed(self, data):
        *lines, self.rest = (self.rest + data).split(b"\n")
        need = None
        for line in lines:
            if not line.strip():
                continue
            for name, body in json.loads(line).items():
                handler = getattr(self, f"_on_{name}", None)
                if handler:
                    need = stronger(need, handler(body))
        return need if self._complete() else None

    def _complete(self):
        return self.windows is not None and self.workspaces is not None

    def snapshot(self):
        if not self._complete():
            return None
        shown = {ws for ws, (output, active) in self.workspaces.items() if output and active}
        return make_snapshot([(wid, pid, ws in shown)
                              for wid, (pid, ws) in self.windows.items()])

    # Events. The ones without a handler do not change what is on screen.

    def _on_WorkspacesChanged(self, body):
        self.workspaces = {ws["id"]: [ws["output"], ws["is_active"]]
                           for ws in body["workspaces"]}
        return "rescan"

    def _on_WorkspaceActivated(self, body):
        if self.workspaces is None or body["id"] not in self.workspaces:
            return None
        output = self.workspaces[body["id"]][0]
        for wid, ws in self.workspaces.items():
            if ws[0] == output:
                ws[1] = wid == body["id"]
        return "refresh"

    def _on_WindowsChanged(self, body):
        self.windows = {w["id"]: (w["pid"], w["workspace_id"]) for w in body["windows"]}
        return "rescan"

    def _on_WindowOpenedOrChanged(self, body):
        if self.windows is None:
            return None
        win = body["window"]
        old = self.windows.get(win["id"])
        new = self.windows[win["id"]] = (win["pid"], win["workspace_id"])
        if old == new:
            return None    # a new title, most of the time
        return "refresh" if old and old[0] == new[0] else "rescan"

    def _on_WindowClosed(self, body):
        if self.windows is None:
            return None
        self.windows.pop(body["id"], None)
        return "rescan"
