#!/bin/sh
# Stop the service, put every app back to its original settings, remove the files.
set -eu
lib=$HOME/.local/lib/aurora-focus
units=$HOME/.config/systemd/user
extension=$HOME/.local/share/gnome-shell/extensions/aurora-focus@axxzywastaken.github.io
[ "$(id -u)" != 0 ] || { echo "uninstall: run this as the desktop user" >&2; exit 1; }
XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export XDG_RUNTIME_DIR

systemctl --user disable --now aurora-focus.service 2>/dev/null || true
if [ -x "$lib/aurora-focus" ]; then
	"$lib/aurora-focus" reset
fi
for dir in app-.scope.d app-.service.d dbus-.scope.d dbus-.service.d; do
	rm -f "$units/$dir/aurora-focus.conf"
	rmdir "$units/$dir" 2>/dev/null || true
done
rm -f "$units/aurora-focus.service" "$HOME/.local/bin/aurora-focus"
rm -rf "$lib/backends" "$lib/__pycache__" "$extension"
rm -f "$lib/aurora-focus" "$lib/uninstall.sh"
rmdir "$lib" 2>/dev/null || true
rm -f "$XDG_RUNTIME_DIR/aurora-focus/state.json.lock"
rmdir "$XDG_RUNTIME_DIR/aurora-focus" 2>/dev/null || true
systemctl --user daemon-reload
echo "removed"
