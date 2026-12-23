#!/bin/sh
# Run all tests, one process per test, a few at a time. No compositor needed.
set -eu
cd "$(dirname "$0")"
export PYTHONDONTWRITEBYTECODE=1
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
printf '%s\n' test_policy "$tests" | xargs -P "${JOBS:-6}" -I{} sh -c '
	if out=$(timeout 40 python3 -W error::ResourceWarning -m unittest {} 2>&1); then
		echo "ok   {}  $(echo "$out" | grep "^Ran\|^OK (")"
	else
		echo "FAIL {}"; echo "$out" | tail -25; exit 1
	fi'
