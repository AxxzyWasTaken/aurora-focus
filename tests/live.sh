#!/bin/sh
# Drive the daemon with real, headless compositors: all that are installed, or
# the named ones, e.g.  tests/live.sh Sway KWin
set -eu
cd "$(dirname "$0")"
export PYTHONDONTWRITEBYTECODE=1
[ $# -gt 0 ] || set -- Sway Niri I3 I3OverX11 Openbox Xfwm4 Bspwm KWin Gnome
printf '%s\n' "$@" | xargs -P "${JOBS:-4}" -I{} sh -c '
	if out=$(timeout 120 python3 -m unittest -v test_live.{} 2>&1); then
		echo "ok   {}  $(echo "$out" | grep -o "skipped.*\|^Ran.*" | head -1)"
	else
		echo "FAIL {}"; echo "$out" | tail -40; exit 1
	fi'
