#!/bin/sh
# Run all tests: Rust unit tests (cargo test) + black-box daemon/backend tests.
# No compositor needed.
set -eu
cd "$(dirname "$0")"
root=$(cd .. && pwd)
export PYTHONDONTWRITEBYTECODE=1

echo "==> cargo test"
(cd "$root" && cargo test)

if [ -z "${AURORA_FOCUS_BIN:-}" ]; then
	bin="$root/target/release/aurora-focus"
	if [ ! -x "$bin" ] || [ -n "$(find "$root/src" "$root/Cargo.toml" "$root/Cargo.lock" "$root/backends/kwin.js" -newer "$bin" 2>/dev/null)" ]; then
		echo "==> cargo build --release"
		(cd "$root" && cargo build --release)
	fi
fi

tests=$(python3 -c '
import unittest, test_backends, test_daemon
from harness import DaemonCase
def flat(suite):
    for t in suite:
        yield from flat(t) if isinstance(t, unittest.TestSuite) else (t,)
quick = set()
for module in (test_backends, test_daemon):
    for t in flat(unittest.TestLoader().loadTestsFromModule(module)):
        name = f"{type(t).__module__}.{type(t).__name__}"
        if isinstance(t, DaemonCase):
            print(f"{name}.{t._testMethodName}")
        elif name not in quick:
            quick.add(name)
            print(name)')
printf '%s\n' "$tests" | xargs -P "${JOBS:-6}" -I{} sh -c '
	if out=$(timeout 40 python3 -W error::ResourceWarning -m unittest {} 2>&1); then
		echo "ok   {}  $(echo "$out" | grep "^Ran\|^OK (")"
	else
		echo "FAIL {}"; echo "$out" | tail -25; exit 1
	fi'
