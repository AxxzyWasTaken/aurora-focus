"""KWin 6 (Plasma, Wayland and X11): a small script, loaded into KWin over D-Bus
only while the daemon is enforcing. Nothing gets installed into Plasma."""
import glob
import os

from .base import Bus, PushBackend

KWIN = "org.kde.KWin"
SCRIPTING = "org.kde.kwin.Scripting"
PATH = "/io/github/axxzywastaken/AuroraFocus"
INTERFACE = "io.github.axxzywastaken.AuroraFocus"
XML = f"""<node><interface name="{INTERFACE}">
<method name="Update"><arg name="windows" type="s" direction="in"/></method>
</interface></node>"""


def script_name(path):
    return "aurora-" + os.path.basename(path).removesuffix(".js")


class KWin(PushBackend):
    name = "kwin"

    def __init__(self, *args):
        super().__init__(*args)
        self.bus = None
        self.kwin = None      # KWin's unique name: nobody else may send updates
        self.object = self.watch = 0
        self.script = None

    def connect(self, on_change, on_lost):
        self.on_change, self.on_lost = on_change, on_lost
        self.bus = Bus()
        self.kwin = self.bus.owner(KWIN)
        if self.kwin is None:
            return False
        Gio = self.bus.Gio
        self.object = self.bus.conn.register_object(
            PATH, Gio.DBusNodeInfo.new_for_xml(XML).interfaces[0],
            self.guard(self._on_call), None, None)
        self._load()
        self.watch = Gio.bus_watch_name_on_connection(
            self.bus.conn, KWIN, Gio.BusNameWatcherFlags.NONE, None,
            self.guard(self._on_vanished))
        return True

    def _load(self):
        with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "kwin.js")) as f:
            source = f.read()
        for key, value in (("@ADDRESS@", self.bus.conn.get_unique_name()),
                           ("@PATH@", PATH), ("@INTERFACE@", INTERFACE)):
            source = source.replace(key, value)
        # The file also tells clean_up() that there is a script to unload.
        path = f"{self.runtime_dir}/aurora-focus/focus-{os.getpid()}.js"
        os.makedirs(os.path.dirname(path), mode=0o700, exist_ok=True)
        with open(path, "w") as f:
            f.write(source)
        self.script = path
        if self.bus.call(KWIN, "/Scripting", SCRIPTING, "loadScript", "(ss)",
                         (path, script_name(path)))[0] < 0:
            raise ValueError("KWin did not load the script")
        # This runs every loaded script that does not run yet. Running it by its
        # number can hit another one: KWin reuses numbers after an unload.
        self.bus.call(KWIN, "/Scripting", SCRIPTING, "start")

    def _on_call(self, _conn, sender, _path, _iface, _method, params, invocation):
        invocation.return_value(None)
        if sender == self.kwin:
            self.received(params.unpack()[0])

    def _on_vanished(self, *_):
        self.close()
        self.on_lost()

    def close(self):
        if self.watch:
            self.bus.Gio.bus_unwatch_name(self.watch)
            self.watch = 0
        if self.object:
            self.bus.conn.unregister_object(self.object)
            self.object = 0
        if self.script:
            self._unload(self.bus, self.script)
            self.script = None

    @staticmethod
    def _unload(bus, path):
        try:
            bus.call(KWIN, "/Scripting", SCRIPTING, "unloadScript", "(s)", (script_name(path),))
        except OSError:
            pass    # KWin is gone, and the script with it
        try:
            os.unlink(path)
        except FileNotFoundError:
            pass

    @classmethod
    def clean_up(cls, runtime_dir):
        paths = glob.glob(f"{runtime_dir}/aurora-focus/focus-*.js")
        if not paths:
            return
        try:
            bus = Bus()
        except OSError:
            return
        for path in paths:
            cls._unload(bus, path)
