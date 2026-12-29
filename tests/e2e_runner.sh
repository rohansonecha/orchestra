#!/bin/bash
# tests/e2e_runner.sh — tests/e2e.sh itself, on a copy of tests/ with small
# stand-in tests and its own lock file: it finds every test, reports a failing
# one, removes each test's temp dir when the test ends, and runs one at a time.
set -euo pipefail
if ! command -v flock >/dev/null || ! command -v timeout >/dev/null; then
    echo "SKIP: needs flock and timeout"
    exit 0
fi
TESTS="$(cd "$(dirname "$0")" && pwd)"
source "$TESTS/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
export BIN="$HOME/build" ORCHESTRA_E2E_LOCK="$HOME/lock" EVENTS="$HOME/events"
echo first > "$BIN"
unset GITHUB_ACTIONS

PASS=0; FAIL=0
check() { # check <name> <got> <want>
    if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "  PASS: $1"
    else FAIL=$((FAIL+1)); echo "  FAIL: $1: got '$2', want '$3'"; fi
}

T="$HOME/tests"
mkdir "$T"
cp -r "$TESTS/lib" "$TESTS/e2e.sh" "$T/"
echo 'echo part' > "$T/delivery.sh"
cat > "$T/one.sh" <<'EOF'
echo start >> "$EVENTS"
echo second > "$HOME/build"
cat "$BIN" > "$HOME/tested"
echo "$TMPDIR" > "$HOME/one.tmp"
touch "$TMPDIR/left-behind"
sleep 3 & # outlives the test, as a tmux server could
sleep 1
echo end >> "$EVENTS"
EOF
cat > "$T/two.sh" <<'EOF'
for _ in $(seq 100); do
    [ -s "$HOME/one.tmp" ] && [ ! -e "$(cat "$HOME/one.tmp")" ] && exit 0
    sleep 0.1
done
echo "the temp dir of one.sh is still there"; exit 1
EOF

RC=0; OUT="$(timeout 30 bash "$T/e2e.sh" 2>&1)" || RC=$?
check "passes, and removes a test's temp dir when it ends" "$RC" 0
check "finds every test" "$(grep -c '^e2e: 3 of 3 passed' <<<"$OUT" || true)" 1
check "a build during the run does not change what is tested" "$(cat "$HOME/tested")" first
check "a process left behind does not keep the lock" "$(flock -n "$ORCHESTRA_E2E_LOCK" echo free || echo held)" free

rm "$T/two.sh" "$EVENTS"
timeout 30 bash "$T/e2e.sh" > "$HOME/run1" 2>&1 & a=$!
timeout 30 bash "$T/e2e.sh" > "$HOME/run2" 2>&1 & b=$!
RC=0; wait "$a" || RC=$?; wait "$b" || RC=$?
check "two runs both pass" "$RC" 0
check "two runs take turns" "$(paste -sd' ' "$EVENTS")" "start end start end"
check "the second says that it waits" "$(cat "$HOME"/run[12] | grep -c '^waiting for another run' || true)" 1

RC=0; timeout 30 flock "$ORCHESTRA_E2E_LOCK" bash "$T/e2e.sh" > "$HOME/run3" 2>&1 || RC=$?
check "runs under a flock taken by hand" "$RC" 0

# No outer flock process stays here: only e2e.sh can hold the lock.
rm "$EVENTS"
timeout 30 flock --no-fork "$ORCHESTRA_E2E_LOCK" bash "$T/e2e.sh" > "$HOME/run4" 2>&1 & a=$!
for _ in $(seq 100); do [ -s "$EVENTS" ] && break; sleep 0.1; done
got="$(flock -n "$ORCHESTRA_E2E_LOCK" echo free || echo held)"
check "holds the lock itself while a test runs" "$got $(paste -sd' ' "$EVENTS")" "held start"
RC=0; wait "$a" || RC=$?
check "that run passes" "$RC" 0
check "and frees the lock" "$(flock -n "$ORCHESTRA_E2E_LOCK" echo free || echo held)" free

echo 'exit 1' > "$T/new.sh"
RC=0; OUT="$(timeout 30 bash "$T/e2e.sh" 2>&1)" || RC=$?
check "a failing test fails the run" "$RC $(grep -c '^=== FAILED: new ===' <<<"$OUT" || true)" "1 1"

if [ "$FAIL" -gt 0 ]; then tail -n 20 "$HOME"/run[1234]; echo "$OUT"; fi
echo "e2e_runner: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
