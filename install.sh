#!/bin/sh
# Install for the current user; no root needed. Run it as the desktop user.
#   ./install.sh                     install, enable and start
#   ./install.sh --no-start          install the files only
#   ./install.sh --bin /path/to/bin  install using a prebuilt binary
set -eu
here=$(cd "$(dirname "$0")" && pwd)
lib=$HOME/.local/lib/aurora-focus
units=$HOME/.config/systemd/user
extension=aurora-focus@axxzywastaken.github.io
extensions=$HOME/.local/share/gnome-shell/extensions
uid=$(id -u)
app=/sys/fs/cgroup/user.slice/user-$uid.slice/user@$uid.service/app.slice

die() { echo "install: $*" >&2; exit 1; }
usage() {
	cat <<'EOF'
Usage: install.sh [OPTIONS]

Options:
  --bin PATH       Use a prebuilt aurora-focus binary instead of building from source
  --prebuilt PATH  Alias for --bin
  --no-start       Install files without enabling or starting the systemd user service
  -h, --help       Show this help message
EOF
}

no_start=0
prebuilt_bin=
while [ "$#" -gt 0 ]; do
	case "$1" in
	--no-start)
		no_start=1
		;;
	--bin|--prebuilt)
		[ "$#" -ge 2 ] || die "$1 requires a path argument"
		shift
		prebuilt_bin=$1
		;;
	--bin=*|--prebuilt=*)
		prebuilt_bin=${1#*=}
		[ -n "$prebuilt_bin" ] || die "${1%%=*} requires a path argument"
		;;
	-h|--help)
		usage
		exit 0
		;;
	*)
		die "unknown option: $1 (try --help)"
		;;
	esac
	shift
done

[ "$uid" != 0 ] || die "run this as the desktop user, not root"
[ -w "$app/cpu.uclamp.max" ] ||
	die "$app/cpu.uclamp.max is missing or not writable (kernel without CONFIG_UCLAMP_TASK_GROUP?)"
command -v pw-dump >/dev/null || die "pw-dump not found (package pipewire)"

if [ -n "$prebuilt_bin" ]; then
	bin=$prebuilt_bin
	[ -x "$bin" ] || die "prebuilt binary is not executable: $bin"
elif [ -n "${AURORA_FOCUS_BIN:-}" ]; then
	bin=$AURORA_FOCUS_BIN
	[ -x "$bin" ] || die "AURORA_FOCUS_BIN is not executable: $bin"
elif [ -f "$here/aurora-focus" ] && [ -x "$here/aurora-focus" ]; then
	bin=$here/aurora-focus
else
	bin=$here/build/aurora-focus
	if [ ! -x "$bin" ] || [ -n "$(find "$here/src" "$here/c_src" "$here/package.blood" "$here/backends/kwin.js" -newer "$bin" 2>/dev/null)" ]; then
		command -v blood >/dev/null ||
			die "blood not found (install Blood from https://blood-lang.org to build from source, or pass --bin /path/to/aurora-focus)"
		mkdir -p "$here/build"
		(cd "$here" && blood build --release -o "$bin")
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
[ "$no_start" = 0 ] || { echo "installed, not started"; exit 0; }
systemctl --user enable aurora-focus.service
systemctl --user restart aurora-focus.service
sleep 1
systemctl --user --quiet is-active aurora-focus.service || die "the service did not stay up"
systemctl --user --quiet is-active graphical-session.target ||
	echo "graphical-session.target is not active in this session, so start the service from your" \
		"compositor's config: systemctl --user start aurora-focus"
"$lib/aurora-focus" status
echo "remove with: $lib/uninstall.sh"
