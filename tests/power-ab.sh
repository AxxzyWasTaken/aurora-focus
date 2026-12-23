#!/bin/sh
# Compare battery drain with aurora-focus off and on, alternating, on your own
# machine:   tests/power-ab.sh [rounds] [seconds per half]      (default 5 60)
#
# Unplug the charger, pick the balanced or power-saver profile, fix the
# brightness, put the apps you care about on another workspace, and leave the
# machine alone until it is done.
set -eu
rounds=${1:-5}
seconds=${2:-60}
settle=${SETTLE:-10}
root=${POWER_SUPPLY:-/sys/class/power_supply}

for bat in "$root"/*; do
	[ "$(cat "$bat/type" 2>/dev/null)" = Battery ] && [ -r "$bat/power_now" ] && break
	bat=
done
[ -n "${bat:-}" ] || { echo "no battery with power_now" >&2; exit 1; }
[ "$(cat "$bat/status")" = Discharging ] || { echo "unplug the charger first" >&2; exit 1; }
systemctl --user --quiet is-active aurora-focus || { echo "aurora-focus is not running" >&2; exit 1; }
trap 'systemctl --user start aurora-focus' EXIT
trap 'exit 1' INT TERM

half() {    # state command
	systemctl --user "$2" aurora-focus
	sleep "$settle"
	n=0
	while [ "$n" -lt "$seconds" ]; do
		echo "$1 $(cat "$bat/power_now")"
		sleep 1
		n=$((n + 1))
	done
}
i=0
while [ "$i" -lt "$rounds" ]; do
	# off on, on off, ...: a slow drift must not favour one side
	if [ $((i % 2)) = 0 ]; then half off stop; half on start; else half on start; half off stop; fi
	i=$((i + 1))
	echo "round $i of $rounds" >&2
done | awk '
	# power_now is in microwatts; some drivers report it negative
	{ w = ($2 < 0 ? -$2 : $2) / 1e6; n[$1]++; s[$1] += w; q[$1] += w * w }
	END {
		for (k in n) { m[k] = s[k] / n[k]; sd[k] = sqrt(q[k] / n[k] - m[k] ^ 2) }
		printf "off %.3f W (sd %.3f)   on %.3f W (sd %.3f)   difference %+.3f W\n",
			m["off"], sd["off"], m["on"], sd["on"], m["on"] - m["off"]
	}'
