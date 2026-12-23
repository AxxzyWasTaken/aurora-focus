"""GNOME Shell, through the small extension in gnome-extension/.

GNOME has no other way: org.gnome.Shell.Introspect refuses ordinary programs,
and does not report window pids to anyone.
"""
import os

from .base import Bus, PushBackend, log

SHELL = "org.gnome.Shell"
EXTENSION = "io.github.axxzywastaken.AuroraFocus.GnomeShell"
PATH = "/io/github/axxzywastaken/AuroraFocus"
INTERFACE = "io.github.axxzywastaken.AuroraFocus.GnomeShell"


class Gnome(PushBackend):
    name = "gnome"

    def __init__(self, *args):
        super().__init__(*args)
        self.bus = None
        self.signal = 0
        self.watches = []

    def connect(self, on_change, on_lost):
        self.on_change, self.on_lost = on_change, on_lost
        self.bus = Bus()
        if self.bus.owner(SHELL) is None:
            return False
        if self.bus.owner(EXTENSION) is None:
            if os.environ.get("XDG_SESSION_TYPE") == "x11":
                return False    # the X11 backend can do it
            log("gnome: the aurora-focus extension is not enabled; waiting for it")
        Gio = self.bus.Gio
        self.signal = self.bus.conn.signal_subscribe(
            EXTENSION, INTERFACE, "Changed", PATH, None, Gio.DBusSignalFlags.NONE,
            self.guard(lambda *args: self.received(args[5].unpack()[0])))
        for name, up, down in ((EXTENSION, self._on_extension, self._on_no_extension),
                               (SHELL, None, self._on_vanished)):
            self.watches.append(Gio.bus_watch_name_on_connection(
                self.bus.conn, name, Gio.BusNameWatcherFlags.NONE,
                up and self.guard(up), self.guard(down)))
        return True

    def _on_extension(self, *_):
        try:
            payload = self.bus.call(EXTENSION, PATH, INTERFACE, "Get")[0]
        except OSError as e:
            log(f"gnome: {e}")
            payload = None
        self.received(payload)

    def _on_no_extension(self, *_):
        self.received(None)

    def _on_vanished(self, *_):
        self.close()
        self.on_lost()

    def close(self):
        for watch in self.watches:
            self.bus.Gio.bus_unwatch_name(watch)
        self.watches = []
        if self.signal:
            self.bus.conn.signal_unsubscribe(self.signal)
            self.signal = 0
