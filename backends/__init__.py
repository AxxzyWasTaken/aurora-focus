"""Where window visibility comes from: one backend per compositor family."""
import os

from .base import Backend, Snapshot
from .gnome import Gnome
from .hyprland import Hyprland
from .i3ipc import I3, Sway
from .kwin import KWin
from .niri import Niri
from .x11 import X11

# In the order they are tried. X11 is last: it also works, less precisely,
# under window managers that have a backend of their own.
BACKENDS = {cls.name: cls for cls in (Hyprland, Niri, Sway, I3, KWin, Gnome, X11)}

DESKTOPS = {"hyprland": "hyprland", "niri": "niri", "sway": "sway", "i3": "i3",
            "kde": "kwin", "gnome": "gnome"}

__all__ = ["BACKENDS", "Backend", "Snapshot", "candidates", "clean_up", "connect"]


def candidates(choice="auto", environ=os.environ):
    """Backend names to try. The session's own desktop goes first, so that a
    compositor nested inside it is not picked up instead."""
    if choice != "auto":
        return [choice]
    current = environ.get("XDG_CURRENT_DESKTOP", "").lower().split(":")
    first = [DESKTOPS[d] for d in current if d in DESKTOPS]
    return list(dict.fromkeys(first + list(BACKENDS)))


def connect(choice, runtime_dir, guard, on_change, on_lost):
    """Return (connected backend or None, reasons the others gave)."""
    reasons = []
    for name in candidates(choice):
        backend = BACKENDS[name](runtime_dir, guard)
        try:
            if backend.connect(on_change, on_lost):
                return backend, reasons
        except (OSError, ValueError) as e:
            reasons.append(f"{name}: {e}")
        backend.close()
    return None, reasons


def clean_up(runtime_dir):
    """Remove what a killed instance may have left inside a compositor."""
    for cls in BACKENDS.values():
        cls.clean_up(runtime_dir)
