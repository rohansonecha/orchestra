#!/bin/bash
# tests/e2e.sh — every shell test, all at the same time. They mostly wait, and
# each has its own temp HOME and tmux server (tests/lib/tmux-isolation.sh).
# Tests a copy of the debug build, or of BIN.
#   bash tests/e2e.sh
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
if [ -z "${BIN:-}" ]; then
    (cd "$DIR/../tui" && cargo build --quiet)
    BIN="$DIR/../tui/target/debug/orchestra"
fi
export BIN

# One full run at a time on this machine: a run holds up to about 1 GB in
# temp dirs. Before a run under `flock <this path> bash tests/e2e.sh`, flock
# already holds the lock and passes its descriptor on; taking the lock again
# would then wait forever. Keep that descriptor open: it holds the lock if the
# outer flock is gone. Tests must not inherit it: a process one leaves behind
# would keep the lock.
LOCK="${ORCHESTRA_E2E_LOCK:-/tmp/orchestra-e2e.lock}"
held=""
for fd in /proc/$$/fd/*; do
    [ "$fd" -ef "$LOCK" ] || continue
    held="${fd##*/}"; break
done
if [ -z "$held" ] && command -v flock >/dev/null; then
    exec 9>>"$LOCK"
    flock -n 9 || { echo "waiting for another run of the tests ($LOCK)"; flock 9; }
fi
held="${held:-9}"

# Marks every process of this run, for the trap below.
export ORCH_E2E_RUN="$$"
source "$DIR/lib/kill-env.sh"
source "$DIR/lib/tmp.sh"

# Every tests/*.sh, so that a new test also runs in CI. delivery.sh runs as
# its parts, below.
TESTS=()
for f in "$DIR"/*.sh; do
    name="$(basename "$f" .sh)"
    case "$name" in e2e|run-all|delivery) ;; *) TESTS+=("$name") ;; esac
done
parts="$(bash "$DIR/delivery.sh" --list)"
[ -n "$parts" ] || { echo "delivery.sh lists no parts"; exit 1; }
for part in $parts; do TESTS+=("delivery $part"); done

LOGS="$(orch_test_mktemp)"
mkdir "$LOGS/tmp" # the tests' temp dirs
trap 'rm -rf "$LOGS" || true' EXIT
# The tests run a copy: a build by another session meanwhile would change
# what they test, and make `orchestra watch` and `serve` restart.
cp "$BIN" "$LOGS/orchestra"
BIN="$LOGS/orchestra"
# Each test cleans up when it is told to end; then end what is left.
interrupted() {
    trap '' INT TERM
    kill $(jobs -p) 2>/dev/null || true
    sleep 1
    orch_test_kill_env "ORCH_E2E_RUN=$ORCH_E2E_RUN"
    exit 130
}
trap interrupted INT TERM

run() { # run <script> [part]: its output and exit status go to $LOGS
    local log="$LOGS/$*" start=$SECONDS rc=0
    local tmp; tmp="$(mktemp -d "$LOGS/tmp/XXXXXX")"
    TMPDIR="$tmp" bash "$DIR/$1.sh" "${@:2}" < /dev/null > "$log" 2>&1 {held}>&- &
    trap "kill $! 2>/dev/null; wait $!; exit 143" TERM
    wait $! || rc=$?
    rm -rf "$tmp" || true # now, not at the end: the disk may be small
    echo "$rc" > "$log.rc"
    echo "$([ "$rc" = 0 ] && echo ok || echo FAILED)  $*  $((SECONDS - start)) s"
}

# No test may repoint the machine's own `orchestra` command.
real_links() {
    local l
    for l in /usr/local/bin/orchestra /opt/homebrew/bin/orchestra "$HOME/.local/bin/orchestra"; do
        echo "$l -> $(readlink "$l" || true)"
    done
}
LINKS="$(real_links)"

for t in "${TESTS[@]}"; do run $t & done
wait

failed=0
failed_links=0
for t in "${TESTS[@]}"; do
    if [ "$(cat "$LOGS/$t.rc" 2>/dev/null)" = 0 ]; then
        # On GitHub, passing tests are folded; elsewhere they are left out.
        [ -n "${GITHUB_ACTIONS:-}" ] || continue
        echo "::group::$t"; cat "$LOGS/$t"; echo "::endgroup::"
    else
        failed=$((failed + 1))
        echo "=== FAILED: $t ==="; cat "$LOGS/$t"
    fi
done
if [ "$(real_links)" != "$LINKS" ]; then
    failed_links=1
    echo "=== FAILED: a test changed the real orchestra command ==="
    diff <(echo "$LINKS") <(real_links) || true
fi
echo "e2e: $((${#TESTS[@]} - failed)) of ${#TESTS[@]} passed in $SECONDS s"
[ "$failed" -eq 0 ] && [ "$failed_links" -eq 0 ]
