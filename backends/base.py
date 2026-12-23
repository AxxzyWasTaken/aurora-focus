"""The interface between compositors and the scheduling policy."""
import json
import socket
import sys
from collections import namedtuple

# window_pids   processes that own a window
# visible_pids  those with at least one window on screen
# visible_ids   the backend's own ids of the windows on screen
Snapshot = namedtuple("Snapshot", "window_pids visible_pids visible_ids")


def log(msg):
    print(msg, file=sys.stderr, flush=True)


def make_snapshot(windows):
    """Build a Snapshot from (window id, pid, visible) tuples."""
    windows = [w for w in windows if isinstance(w[1], int) and w[1] > 1]
    return Snapshot({pid for _, pid, _ in windows},
                    {pid for _, pid, seen in windows if seen},
                    {wid for wid, _, seen in windows if seen})


def stronger(a, b):
    """Combine what two events ask for."""
    return "rescan" if "rescan" in (a, b) else a or b


class Backend:
    """Reports which processes have windows, and which of those are on screen.

    A backend sleeps in the GLib main loop until its compositor has news: no
    timers, no polling. "On screen" means on a workspace that a monitor shows
    now. A window that is only covered by another one counts as visible. When
    in doubt, a backend must say visible: that never slows anything down.
    """

    name = ""

    def __init__(self, runtime_dir, guard=lambda fn: fn):
        self.runtime_dir = runtime_dir
        self.guard = guard    # wraps every main-loop callback
        self.on_change = self.on_lost = None

    def connect(self, on_change, on_lost):
        """Start listening. Returns False (or raises OSError or ValueError with
        the reason) when this compositor is not running.

        on_change(rescan) is called later, never from inside connect(). rescan
        is True when windows came or went, not just moved. on_lost() means the
        compositor is gone; close() has been called by then.
        """
        raise NotImplementedError

    def snapshot(self):
        """The current Snapshot, or None while it is not known.
        Raises OSError or ValueError when the compositor gives no usable answer."""
        raise NotImplementedError

    def close(self):
        """Stop listening. May be called twice, or without connect()."""

    @classmethod
    def clean_up(cls, runtime_dir):
        """Undo leftovers of an instance that was killed."""


class SocketBackend(Backend):
    """A backend with one event stream on a Unix socket."""

    def __init__(self, *args):
        super().__init__(*args)
        self.sock = None
        self.source = 0

    def open(self):
        """Return a connected and subscribed socket, or None."""
        raise NotImplementedError

    def feed(self, data):
        """Digest event bytes; returns None, "refresh" or "rescan".
        Raises ValueError when the stream makes no sense."""
        raise NotImplementedError

    def connect(self, on_change, on_lost):
        from gi.repository import GLib
        self.on_change, self.on_lost = on_change, on_lost
        self.sock = self.open()
        if self.sock is None:
            return False
        self.sock.setblocking(False)
        IO = GLib.IOCondition
        self.source = GLib.unix_fd_add_full(
            GLib.PRIORITY_DEFAULT, self.sock.fileno(), IO.IN | IO.HUP | IO.ERR,
            self.guard(self._readable))
        return True

    def close(self):
        if self.source:
            from gi.repository import GLib
            GLib.source_remove(self.source)
            self.source = 0
        if self.sock:
            self.sock.close()
            self.sock = None

    def _readable(self, *_):
        data, eof, need = b"", False, None
        while True:
            try:
                chunk = self.sock.recv(65536)
            except BlockingIOError:
                break
            except OSError:
                chunk = b""
            if not chunk:
                eof = True
                break
            data += chunk
        if not eof:
            try:
                need = self.feed(data)
            except ValueError as e:
                log(f"{self.name}: bad event stream ({e})")
                eof = True
        if eof:
            self.source = 0    # removed by returning False
            self.close()
            self.on_lost()
            return False
        if need:
            self.on_change(need == "rescan")
        return True


def unix_connect(path, timeout=1.0):
    """Connect to a Unix socket; raises OSError."""
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM | socket.SOCK_CLOEXEC)
    try:
        sock.settimeout(timeout)
        sock.connect(path)
    except OSError:
        sock.close()
        raise
    return sock


def recv_exactly(sock, size):
    data = b""
    while len(data) < size:
        chunk = sock.recv(size - len(data))
        if not chunk:
            raise OSError("connection closed")
        data += chunk
    return data


class PushBackend(Backend):
    """A backend whose compositor-side script sends the whole window list, as
    JSON [[id, pid, visible], ...], over the session bus when it changes."""

    def __init__(self, *args):
        super().__init__(*args)
        self.ids = None
        self.snap = None

    def snapshot(self):
        return self.snap

    def received(self, payload):
        """payload: the JSON text, or None when the sender is gone."""
        before = self.ids
        if payload is None:
            self.ids = self.snap = None
        else:
            windows = json.loads(payload)
            self.ids = {(w[0], w[1]) for w in windows}
            self.snap = make_snapshot(windows)
        self.on_change(self.ids != before)


class Bus:
    """The few session bus calls the push backends need."""

    def __init__(self):
        from gi.repository import Gio, GLib
        self.Gio, self.GLib = Gio, GLib
        try:
            self.conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        except GLib.Error as e:
            raise OSError(f"no session bus ({e.message})") from None

    def call(self, dest, path, iface, method, sig="()", args=()):
        """Blocking, but bounded. Raises OSError."""
        try:
            return self.conn.call_sync(
                dest, path, iface, method, self.GLib.Variant(sig, args), None,
                self.Gio.DBusCallFlags.NO_AUTO_START, 2000, None).unpack()
        except self.GLib.Error as e:
            raise OSError(f"{method}: {e.message}") from None

    def owner(self, name):
        """The unique name of the owner, or None."""
        try:
            return self.call("org.freedesktop.DBus", "/org/freedesktop/DBus",
                             "org.freedesktop.DBus", "GetNameOwner", "(s)", (name,))[0]
        except OSError:
            return None
