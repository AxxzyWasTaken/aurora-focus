#!/bin/sh
# Install for the current user; no root needed. Run it as the desktop user.
#   ./install.sh             install, enable and start
#   ./install.sh --no-start  install the files only
set -eu
here=$(cd "$(dirname "$0")" && pwd)
lib=$HOME/.local/lib/aurora-focus
units=$HOME/.config/systemd/user
extension=aurora-focus@axxzywastaken.github.io
extensions=$HOME/.local/share/gnome-shell/extensions
uid=$(id -u)
app=/sys/fs/cgroup/user.slice/user-$uid.slice/user@$uid.service/app.slice

die() { echo "install: $*" >&2; exit 1; }
[ "$uid" != 0 ] || die "run this as the desktop user, not root"
[ -w "$app/cpu.uclamp.max" ] ||
	die "$app/cpu.uclamp.max is missing or not writable (kernel without CONFIG_UCLAMP_TASK_GROUP?)"
command -v pw-dump >/dev/null || die "pw-dump not found (package pipewire)"

if [ -n "${AURORA_FOCUS_BIN:-}" ]; then
	bin=$AURORA_FOCUS_BIN
	[ -x "$bin" ] || die "AURORA_FOCUS_BIN is not executable: $bin"
else
	bin=$here/target/release/aurora-focus
	if [ ! -x "$bin" ] || [ -n "$(find "$here/src" "$here/Cargo.toml" "$here/Cargo.lock" "$here/backends/kwin.js" -newer "$bin" 2>/dev/null)" ]; then
		command -v cargo >/dev/null ||
			die "cargo not found (install Rust to build from source, or set AURORA_FOCUS_BIN)"
		(cd "$here" && cargo build --release)
	fi
fi

export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$uid}"
install -Dm755 "$bin" "$lib/aurora-focus"
install -Dm755 "$here/uninstall.sh" "$lib/uninstall.sh"
rm -rf "$lib/backends" "$lib/__pycache__"
install -Dm644 "$here/systemd/aurora-focus.service" "$units/aurora-focus.service"
for prefix in app dbus; do
	for kind in scope service; do
		install -Dm644 "$here/systemd/aurora-focus-$kind.conf" \
			"$units/$prefix-.$kind.d/aurora-focus.conf"
	done
done
mkdir -p "$HOME/.local/bin"
ln -sf "$lib/aurora-focus" "$HOME/.local/bin/aurora-focus"
if command -v gnome-shell >/dev/null; then
	install -Dm644 -t "$extensions/$extension" "$here"/gnome-extension/*
	echo "GNOME: log out and in, then run: gnome-extensions enable $extension"
fi
systemctl --user daemon-reload
[ "${1:-}" != --no-start ] || { echo "installed, not started"; exit 0; }
systemctl --user enable aurora-focus.service
systemctl --user restart aurora-focus.service
sleep 1
systemctl --user --quiet is-active aurora-focus.service || die "the service did not stay up"
systemctl --user --quiet is-active graphical-session.target ||
	echo "graphical-session.target is not active in this session, so start the service from your" \
		"compositor's config: systemctl --user start aurora-focus"
"$lib/aurora-focus" status
echo "remove with: $lib/uninstall.sh"
