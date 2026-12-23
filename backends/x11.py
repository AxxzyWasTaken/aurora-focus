"""X11 window managers that follow EWMH, over the X11 protocol itself.

Two connections: one only listens for events, the other only asks questions, so
replies and events never have to be told apart.

Most window managers unmap what is not on screen (i3, bspwm, Openbox, xfwm4,
...), which the X server can confirm for every monitor at once. Compositing
desktops keep hidden windows mapped; for those the EWMH desktop number decides.
Any other window manager is assumed to unmap, so the worst case is an app that
is left alone.
"""
import os
import re
import socket
import struct

from .base import SocketBackend, make_snapshot, recv_exactly, stronger, unix_connect

KEEPS_MAPPED = re.compile(r"gnome shell|mutter|muffin|cinnamon|kwin|marco|metacity|compiz",
                          re.IGNORECASE)
ATOMS = ("_NET_CLIENT_LIST", "_NET_CURRENT_DESKTOP", "_NET_SUPPORTING_WM_CHECK",
         "_NET_WM_NAME", "_NET_WM_DESKTOP", "_NET_WM_STATE", "_NET_WM_STATE_HIDDEN")
ALL_DESKTOPS = 0xFFFFFFFF

INTERN_ATOM, GET_ATTRIBUTES, CHANGE_ATTRIBUTES, GET_PROPERTY = 16, 3, 2, 20
GET_INPUT_FOCUS, QUERY_EXTENSION = 43, 98
XRES_QUERY_VERSION, XRES_QUERY_CLIENT_IDS, XRES_LOCAL_PID = 0, 4, 2
CW_EVENT_MASK = 1 << 11
STRUCTURE_NOTIFY, SUBSTRUCTURE_NOTIFY, PROPERTY_CHANGE = 1 << 17, 1 << 19, 1 << 22
ERROR, REPLY, UNMAP, MAP, PROPERTY, GENERIC = 0, 1, 18, 19, 28, 35
VIEWABLE = 2


# --- protocol ----------------------------------------------------------------

def pad(data):
    return data + bytes(-len(data) % 4)


def request(opcode, minor, body=b""):
    return struct.pack("=BBH", opcode, minor, 1 + len(body) // 4) + body


def get_property(window, atom):
    return request(GET_PROPERTY, 0, struct.pack("=5I", window, atom, 0, 0, 0xFFFF))


def select_events(window, mask):
    return request(CHANGE_ATTRIBUTES, 0, struct.pack("=3I", window, CW_EVENT_MASK, mask))


def named(opcode, minor, name):
    return request(opcode, minor, struct.pack("=HH", len(name), 0) + pad(name.encode()))


def property_bytes(reply):
    if reply is None:
        return b""
    size = struct.unpack_from("=I", reply, 16)[0] * (reply[1] // 8)
    return reply[32:32 + size]


def property_words(reply):
    """A format 32 property as a tuple; empty when missing."""
    if reply is None or reply[1] != 32:
        return ()
    data = property_bytes(reply)
    return struct.unpack(f"={len(data) // 4}I", data)


def display_number(name):
    """The number of a local display, or None."""
    m = re.fullmatch(r"(?:unix)?:(\d+)(?:\.\d+)?", name or "")
    return m and m[1]


def find_cookie(data, number, host):
    """Pick (name, cookie) for a display out of the contents of an Xauthority file."""
    best = (0, b"", b"")
    pos = 0

    def field():
        nonlocal pos
        size = struct.unpack_from(">H", data, pos)[0]
        pos += 2 + size
        return data[pos - size:pos]
    try:
        while pos < len(data):
            pos += 2    # the address family
            address, num, name, cookie = field(), field(), field(), field()
            if name == b"MIT-MAGIC-COOKIE-1" and num in (b"", number.encode()):
                rank = 2 if address == host.encode() else 1
                if rank > best[0]:
                    best = (rank, name, cookie)
    except struct.error:
        pass
    return best[1:]


def x_connect():
    """Open $DISPLAY; returns (socket, root window)."""
    name = os.environ.get("DISPLAY")
    if not name:
        raise OSError("DISPLAY is not set")
    number = display_number(name)
    if number is None:
        raise OSError(f"{name} is not a local display")
    try:
        with open(os.environ.get("XAUTHORITY") or
                  os.path.expanduser("~/.Xauthority"), "rb") as f:
            auth = find_cookie(f.read(), number, socket.gethostname())
    except OSError:
        auth = (b"", b"")
    try:
        sock = unix_connect(f"/tmp/.X11-unix/X{number}")
    except OSError:
        sock = unix_connect(f"\0/tmp/.X11-unix/X{number}")
    try:
        order = ord("l") if struct.pack("=H", 1)[0] else ord("B")
        sock.sendall(struct.pack("=BxHHHHxx", order, 11, 0, *map(len, auth)) +
                     pad(auth[0]) + pad(auth[1]))
        status, _, _, size = struct.unpack("=BxHHH", recv_exactly(sock, 8))
        info = recv_exactly(sock, size * 4)
        if status != 1:
            raise OSError("the X server refused the connection")
        vendor, formats = struct.unpack_from("=H", info, 16)[0], info[21]
        root = struct.unpack_from("=I", info, 32 + len(pad(bytes(vendor))) + 8 * formats)[0]
    except OSError:
        sock.close()
        raise
    return sock, root


class Display:
    """A connection for questions. Opens itself when needed, also after an error."""

    def __init__(self):
        self.sock = None
        self.root = self.xres = 0
        self.xwayland = False
        self.atoms = {}

    def close(self):
        if self.sock:
            self.sock.close()
            self.sock = None

    def open(self):
        if self.sock:
            return
        self.sock, self.root = x_connect()
        xres, xwayland, *atoms = self.ask(
            [named(QUERY_EXTENSION, 0, "X-Resource"), named(QUERY_EXTENSION, 0, "XWAYLAND")] +
            [named(INTERN_ATOM, 0, a) for a in ATOMS])
        self.atoms = {a: struct.unpack_from("=I", r, 8)[0] for a, r in zip(ATOMS, atoms)}
        self.xwayland = bool(xwayland[8])
        self.xres = xres[9]
        version = xres[8] and self.ask([request(self.xres, XRES_QUERY_VERSION,
                                                struct.pack("=BBxx", 1, 2))])[0]
        if not version or struct.unpack_from("=HH", version, 8) < (1, 2):
            self.close()
            raise OSError("the X server cannot tell window pids (needs X-Resource 1.2)")

    def ask(self, requests):
        """Send requests that all have a reply; None stands for an X error."""
        self.open()
        try:
            self.sock.sendall(b"".join(requests))
            return [self._reply() for _ in requests]
        except OSError:
            self.close()    # out of step now
            raise

    def _reply(self):
        while True:
            head = recv_exactly(self.sock, 32)
            if head[0] == REPLY:
                return head + recv_exactly(self.sock, 4 * struct.unpack_from("=I", head, 4)[0])
            if head[0] == ERROR:
                return None    # the window is gone

    def pid_request(self, window):
        """The server's own knowledge. _NET_WM_PID is only what the client claims,
        and wrong for a client in a pid namespace (Flatpak) or on another host."""
        return request(self.xres, XRES_QUERY_CLIENT_IDS,
                       struct.pack("=3I", 1, window, XRES_LOCAL_PID))

    @staticmethod
    def pid(reply):
        if reply is None or len(reply) < 48:
            return None
        return struct.unpack_from("=I", reply, 44)[0]

    def pids(self, windows):
        self.open()
        return dict(zip(windows, map(self.pid, self.ask([self.pid_request(w)
                                                         for w in windows]))))


# --- visibility --------------------------------------------------------------

def on_screen(viewable, hidden, desktop, current, keeps_mapped):
    if hidden or not viewable:
        return False
    return not keeps_mapped or None in (desktop, current) or desktop in (current, ALL_DESKTOPS)


class X11(SocketBackend):
    name = "x11"

    def __init__(self, *args):
        super().__init__(*args)
        self.display = Display()
        self.rest = b""
        self.watched = set()
        self.keeps_mapped = None    # None: ask who the window manager is

    def open(self):
        if not os.environ.get("DISPLAY"):
            return None
        self.display.open()
        if self.display.xwayland:
            raise OSError("this is Xwayland, which only knows some of the windows")
        root, atoms = self.display.root, self.display.atoms
        if not property_words(self.display.ask(
                [get_property(root, atoms["_NET_SUPPORTING_WM_CHECK"])])[0]):
            raise OSError("no EWMH window manager is running")
        sock, _ = x_connect()
        sock.sendall(select_events(root, PROPERTY_CHANGE | SUBSTRUCTURE_NOTIFY))
        return sock

    def close(self):
        super().close()
        self.display.close()

    def feed(self, data):
        self.rest += data
        need = None
        atoms = self.display.atoms
        while len(self.rest) >= 32:
            size, kind = 32, self.rest[0] & 0x7F
            if kind in (REPLY, GENERIC):
                size += 4 * struct.unpack_from("=I", self.rest, 4)[0]
            if len(self.rest) < size:
                break
            event, self.rest = self.rest[:size], self.rest[size:]
            if kind == PROPERTY:
                atom = struct.unpack_from("=I", event, 8)[0]
                if atom == atoms["_NET_CLIENT_LIST"]:
                    need = "rescan"
                elif atom == atoms["_NET_SUPPORTING_WM_CHECK"]:
                    self.keeps_mapped = None
                    need = stronger(need, "refresh")
                elif atom in (atoms["_NET_CURRENT_DESKTOP"], atoms["_NET_WM_DESKTOP"],
                              atoms["_NET_WM_STATE"]):
                    need = stronger(need, "refresh")
            elif kind in (MAP, UNMAP, REPLY):    # REPLY: see _watch()
                need = stronger(need, "refresh")
        return need

    def _watch(self, windows):
        new = windows - self.watched
        self.watched = windows
        if new and self.sock:
            # Something may change before the server gets this. The reply to the
            # last request says that events are on, and causes another look.
            self.sock.sendall(
                b"".join(select_events(w, PROPERTY_CHANGE | STRUCTURE_NOTIFY)
                         for w in sorted(new)) + request(GET_INPUT_FOCUS, 0))

    def _ask_keeps_mapped(self):
        d = self.display
        check = property_words(d.ask([get_property(
            d.root, d.atoms["_NET_SUPPORTING_WM_CHECK"])])[0])
        name = check and property_bytes(d.ask([get_property(
            check[0], d.atoms["_NET_WM_NAME"])])[0]).decode("utf-8", "replace")
        return bool(name and KEEPS_MAPPED.search(name))

    def snapshot(self):
        d = self.display
        d.open()
        if self.keeps_mapped is None:
            self.keeps_mapped = self._ask_keeps_mapped()
        clients, current = (property_words(r) for r in d.ask([
            get_property(d.root, d.atoms["_NET_CLIENT_LIST"]),
            get_property(d.root, d.atoms["_NET_CURRENT_DESKTOP"])]))
        self._watch(set(clients))
        replies = d.ask([r for w in clients for r in (
            d.pid_request(w), request(GET_ATTRIBUTES, 0, struct.pack("=I", w)),
            get_property(w, d.atoms["_NET_WM_STATE"]),
            get_property(w, d.atoms["_NET_WM_DESKTOP"]))])
        found = []
        for i, window in enumerate(clients):
            pid, attributes, state, desktop = replies[4 * i:4 * i + 4]
            if attributes is None:
                continue    # closed just now
            found.append((window, d.pid(pid), on_screen(
                attributes[26] == VIEWABLE,
                d.atoms["_NET_WM_STATE_HIDDEN"] in property_words(state),
                next(iter(property_words(desktop)), None),
                next(iter(current), None), self.keeps_mapped)))
        return make_snapshot(found)
