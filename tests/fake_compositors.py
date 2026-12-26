"""Fakes that speak the protocols of the other compositors."""
import json
import os
import shutil
import socket
import struct
import threading


class FakeServer:
    """A Unix socket that hands every connection to a thread."""

    def __init__(self, path):
        os.makedirs(os.path.dirname(path), exist_ok=True)
        self.path = path
        self.conns = []        # subscribed to events
        self.queries = 0
        self.srv = socket.socket(socket.AF_UNIX)
        self.srv.bind(path)
        self.srv.listen()
        threading.Thread(target=self._loop, daemon=True).start()

    def _loop(self):
        while True:
            try:
                conn, _ = self.srv.accept()
            except OSError:
                return
            threading.Thread(target=self._run, args=(conn,), daemon=True).start()

    def _run(self, conn):
        try:
            self.serve(conn)
        except OSError:
            pass
        if conn not in self.conns:
            conn.close()

    def send(self, data, cut=None):
        """cut: send the data in pieces of this size."""
        for conn in self.conns:
            for i in range(0, len(data), cut or len(data)):
                conn.sendall(data[i:i + (cut or len(data))])

    def close(self):
        try:
            self.srv.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        self.srv.close()
        for conn in self.conns:
            try:
                conn.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            conn.close()
        self.conns.clear()
        if os.path.exists(self.path):
            os.unlink(self.path)


class FakeIpc(FakeServer):
    """Sway or i3. `tree` is what GET_TREE answers."""
    HEAD = struct.Struct("=6sII")

    def __init__(self, path, tree):
        self.tree = tree
        self.subscribed = None
        self.garbage = False
        super().__init__(path)

    def message(self, kind, body):
        data = json.dumps(body).encode()
        return self.HEAD.pack(b"i3-ipc", len(data), kind) + data

    def serve(self, conn):
        while head := conn.recv(14, socket.MSG_WAITALL):
            magic, size, kind = self.HEAD.unpack(head)
            assert magic == b"i3-ipc"
            body = conn.recv(size, socket.MSG_WAITALL) if size else b""
            if kind == 2:
                self.subscribed = json.loads(body)
                conn.sendall(self.message(2, {"success": True}))
                self.conns.append(conn)
                return
            self.queries += 1
            conn.sendall(b"garbage-garbage" if self.garbage else self.message(kind, self.tree))

    def event(self, kind, change, cut=None, **body):
        number = {"workspace": 0, "output": 1, "window": 3, "binding": 5}[kind]
        self.send(self.message(1 << 31 | number, {"change": change, **body}), cut)


def con(cid, kind="con", nodes=(), floating=(), layout="splith", focus=None, **extra):
    nodes, floating = list(nodes), list(floating)
    return {"id": cid, "type": kind, "layout": layout, "nodes": nodes,
            "floating_nodes": floating, "name": extra.pop("name", f"n{cid}"),
            "focus": focus if focus is not None else [n["id"] for n in nodes + floating], **extra}


class FakeNiri(FakeServer):
    def __init__(self, path, workspaces, windows):
        self.workspaces, self.windows = workspaces, windows
        super().__init__(path)

    @staticmethod
    def line(name, **body):
        return json.dumps({name: body}).encode() + b"\n"

    def serve(self, conn):
        assert conn.recv(100) == b'"EventStream"\n'
        self.queries += 1
        conn.sendall(b'{"Ok":"Handled"}\n' +
                     self.line("WorkspacesChanged", workspaces=self.workspaces) +
                     self.line("WindowsChanged", windows=self.windows) +
                     self.line("KeyboardLayoutsChanged", keyboard_layouts={"names": []}))
        self.conns.append(conn)

    def event(self, name, cut=None, **body):
        self.send(self.line(name, **body), cut)


def niri_workspace(wid, output="eDP-1", active=False):
    return {"id": wid, "idx": wid, "name": None, "output": output, "is_urgent": False,
            "is_active": active, "is_focused": active, "active_window_id": None}


def niri_window(wid, pid, workspace, title="x"):
    return {"id": wid, "title": title, "app_id": "x", "pid": pid, "workspace_id": workspace,
            "is_focused": False, "is_floating": False, "is_urgent": False}


# A process on the test bus. Commands arrive on stdin, one JSON value per line;
# what happened goes to stdout.
KWIN = r"""
import json, re, sys
from gi.repository import Gio, GLib
bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
XML = '''<node><interface name="org.kde.kwin.Scripting">
<method name="loadScript"><arg type="s" direction="in"/><arg type="s" direction="in"/><arg type="i" direction="out"/></method>
<method name="unloadScript"><arg type="s" direction="in"/><arg type="b" direction="out"/></method>
<method name="start"/></interface></node>'''
loaded, running, windows = {}, {}, [json.loads(sys.argv[1])]
def push():
    for address, path, iface in running.values():
        bus.call(address, path, iface, "Update", GLib.Variant("(s)", (json.dumps(windows[0]),)),
                 None, 0, 1000, None, None)
def on_call(_c, _s, _p, _i, method, params, inv):
    args = params.unpack()
    print(method, *args, flush=True)
    if method == "loadScript":
        js = open(args[0]).read()
        loaded[args[1]] = re.search(r'callDBus\("(:[^"]+)", "(/[^"]+)", "([^"]+)", "Update"', js).groups()
        inv.return_value(GLib.Variant("(i)", (0,)))
    elif method == "unloadScript":
        running.pop(args[0], None)
        inv.return_value(GLib.Variant("(b)", (loaded.pop(args[0], None) is not None,)))
    else:
        running.update(loaded)
        inv.return_value(None)
        push()
bus.register_object("/Scripting", Gio.DBusNodeInfo.new_for_xml(XML).interfaces[0], on_call, None, None)
def line(*_):
    s = sys.stdin.readline()
    if not s:
        loop.quit(); return False
    windows[0] = json.loads(s)
    push()
    return True
Gio.bus_own_name_on_connection(bus, "org.kde.KWin", 0, lambda *a: print("up", flush=True), None)
GLib.io_add_watch(0, GLib.IOCondition.IN | GLib.IOCondition.HUP, line)
loop = GLib.MainLoop(); loop.run()
"""

GNOME = r"""
import json, sys
from gi.repository import Gio, GLib
bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
NAME, PATH = "io.github.axxzywastaken.AuroraFocus.GnomeShell", "/io/github/axxzywastaken/AuroraFocus"
XML = f'''<node><interface name="{NAME}"><method name="Get"><arg type="s" direction="out"/></method>
<signal name="Changed"><arg type="s"/></signal></interface></node>'''
windows, owned = [json.loads(sys.argv[1])], [0]
bus.register_object(PATH, Gio.DBusNodeInfo.new_for_xml(XML).interfaces[0],
    lambda *a: a[6].return_value(GLib.Variant("(s)", (json.dumps(windows[0]),))), None, None)
def own():
    owned[0] = Gio.bus_own_name_on_connection(bus, NAME, 0, None, None)
def line(*_):
    s = sys.stdin.readline()
    if not s:
        loop.quit(); return False
    value = json.loads(s)
    if value == "enable":
        own()
    elif value == "disable":
        Gio.bus_unown_name(owned[0])
    else:
        windows[0] = value
        bus.emit_signal(None, PATH, NAME, "Changed", GLib.Variant("(s)", (json.dumps(value),)))
    return True
if sys.argv[2:] != ["off"]:
    own()
Gio.bus_own_name_on_connection(bus, "org.gnome.Shell", 0, lambda *a: print("up", flush=True), None)
GLib.io_add_watch(0, GLib.IOCondition.IN | GLib.IOCondition.HUP, line)
loop = GLib.MainLoop(); loop.run()
"""

# One X client with one window; plays the window manager too when asked to.
# Commands: map, unmap, "set ATOM value..." on the window or "root ATOM value...".
XCLIENT = r"""
import os, re, socket, struct, sys

def pad(data):
    return data + bytes(-len(data) % 4)

def req(op, minor, body=b""):
    return struct.pack("=BBH", op, minor, 1 + len(body) // 4) + body

def recv_n(s, n):
    buf = bytearray()
    while len(buf) < n:
        c = s.recv(n - len(buf))
        if not c:
            raise EOFError
        buf += c
    return bytes(buf)

def xopen():
    num = re.fullmatch(r"(?:unix)?:(\d+)(?:\.\d+)?", os.environ["DISPLAY"])[1]
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(f"/tmp/.X11-unix/X{num}")
    order = ord("l") if sys.byteorder == "little" else ord("B")
    s.sendall(struct.pack("=BxHHHHxx", order, 11, 0, 0, 0))
    hdr = recv_n(s, 8)
    body = recv_n(s, struct.unpack("=BxHHH", hdr)[3] * 4)
    rid_base = struct.unpack_from("=I", body, 4)[0]
    vlen = struct.unpack_from("=H", body, 16)[0]
    nfmt = body[21]
    off = 32 + vlen + (-vlen % 4) + nfmt * 8
    root = struct.unpack_from("=I", body, off)[0]
    return s, root, rid_base

d, root, _ = xopen()
def ask(pkt):
    d.sendall(pkt)
    r = recv_n(d, 32)
    extra = struct.unpack_from("=I", r, 4)[0] * 4
    return r + (recv_n(d, extra) if extra else b"")

sync = lambda: ask(req(43, 0))
def atom(name):
    b = name.encode()
    return struct.unpack_from("=I", ask(req(16, 0, struct.pack("=HH", len(b), 0) + pad(b))), 8)[0]

def put(window, name, kind, fmt, data):
    n = len(data) // (fmt // 8)
    d.sendall(req(18, 0, struct.pack("=IIIBxxxI", window, atom(name), kind, fmt, n) + pad(data)))

s, _, rid_base = xopen()
win = rid_base | 1
s.sendall(req(1, 0, struct.pack("=IIhhHHHHII", win, root, 0, 0, 50, 50, 0, 1, 0, 0)))
s.sendall(req(43, 0))
recv_n(s, 32)
print(win, flush=True)
for line in sys.stdin:
    cmd, *args = line.split()
    if cmd in ("map", "unmap"):
        d.sendall(req(8 if cmd == "map" else 10, 0, struct.pack("=I", win)))
    elif args[0] == "_NET_WM_NAME":
        put(win, args[0], atom("UTF8_STRING"), 8, " ".join(args[1:]).encode())
    else:
        values = [atom(a) if a.startswith("_") else int(a) for a in args[1:]]
        put(root if cmd == "root" else win, args[0], 4 if "_STATE" in args[0] else 6, 32,
            struct.pack(f"={len(values)}I", *values))
    sync()
    print("ok", flush=True)
"""


def have(*programs):
    return all(shutil.which(p) for p in programs)
