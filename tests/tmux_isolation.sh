#!/bin/bash
# tests/tmux_isolation.sh — tests cannot reach the tmux server you work in.
#
# Starts an "outer" server standing in for the real one, points TMUX at it,
# sources tests/lib/tmux-isolation.sh and tries to kill it the ways a test
# could. Then checks every tests/*.sh uses the lib and none says kill-server.
# Expects the debug binary built: (cd tui && cargo build)
set -euo pipefail
TESTS_DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="${BIN:-$(cd "$(dirname "$0")/.." && pwd)/tui/target/debug/orchestra}"

OUTER="orchestra-outer-$$"
command tmux -L "$OUTER" new-session -d -s victim sleep 300
trap 'command tmux -L "$OUTER" kill-server 2>/dev/null || true; rm -f "${TMUX_TMPDIR:-/tmp}/tmux-$(id -u)/$OUTER"; orch_test_cleanup 2>/dev/null || true' EXIT
TMUX="$(command tmux -L "$OUTER" display-message -p -t =victim: '#{socket_path}'),1,0"
export TMUX

source "$TESTS_DIR/lib/tmux-isolation.sh"
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }

PASS=0; FAIL=0
pass() { PASS=$((PASS + 1)); echo "  PASS: $1"; }
fail() { FAIL=$((FAIL + 1)); echo "  FAIL: $1"; }

# The lib's tmux function: only the private server can be hit.
tmux kill-server 2>/dev/null || true
tmux kill-session -t =victim 2>/dev/null || true

got="$(ORCHESTRA_TEST=1 "$BIN" tmux-socket)"
if [ "$got" = "$ORCHESTRA_TMUX_SOCKET" ]; then pass "binary uses the private socket"; else fail "binary uses the private socket (got '$got')"; fi
got="$(env -u ORCHESTRA_TMUX_SOCKET "$BIN" tmux-socket)"
if [ "$got" = "default" ]; then pass "binary without a socket uses default"; else fail "binary without a socket uses default (got '$got')"; fi

if command tmux -L "$OUTER" has-session -t =victim 2>/dev/null; then
    pass "outer session survived"
else
    fail "outer session survived"
fi

# Cleanup ends the processes of this test, and no others. It needs /proc.
if [ -d /proc/self ]; then
    sleep 300 & mine=$!
    ORCHESTRA_TMUX_SOCKET="${ORCHESTRA_TMUX_SOCKET}9" sleep 300 & other=$!
    sleep 0.2
    orch_test_kill_env "ORCHESTRA_TMUX_SOCKET=$ORCHESTRA_TMUX_SOCKET"
    if ! kill -0 "$mine" 2>/dev/null && kill -0 "$other" 2>/dev/null; then
        pass "cleanup ends only this test's processes"
    else
        fail "cleanup ends only this test's processes"
    fi
    kill "$other" 2>/dev/null || true
fi

# A new temp dir first removes the dirs of tests that are gone.
(
    export TMPDIR="$HOME/sweep"
    sleep 0 & p=$!; wait "$p"
    mkdir -p "$TMPDIR/orch-$p.abcdef" "$TMPDIR/orch-$$.abcdef" "$TMPDIR/orch-notes.abcdef"
    orch_test_sweep
    echo "$p" > "$HOME/sweep-pid"
)
if [ ! -e "$HOME/sweep/orch-$(cat "$HOME/sweep-pid").abcdef" ]; then pass "sweep removes an ended test's dir"; else fail "sweep removes an ended test's dir"; fi
if [ -d "$HOME/sweep/orch-$$.abcdef" ]; then pass "sweep keeps a running test's dir"; else fail "sweep keeps a running test's dir"; fi
if [ -d "$HOME/sweep/orch-notes.abcdef" ]; then pass "sweep keeps other dirs"; else fail "sweep keeps other dirs"; fi

# Source check. e2e.sh runs neither tmux nor orchestra itself, only the other
# scripts, each with its own isolation. gh_credential.sh and
# install_token.sh run neither: they only name orchestra's files and repo.
for f in "$TESTS_DIR"/*.sh; do
    name="$(basename "$f")"
    [ "$name" = "tmux_isolation.sh" ] && continue
    case "$name" in e2e.sh|gh_credential.sh|install_token.sh) needs_lib=no ;; *) needs_lib=yes ;; esac
    if [ "$needs_lib" = yes ] && grep -qE 'tmux|orchestra|\$BIN' "$f"; then
        if grep -qE '^[[:space:]]*(source|\.)[[:space:]].*lib/tmux-isolation\.sh' "$f"; then pass "$name sources lib/tmux-isolation.sh"; else fail "$name sources lib/tmux-isolation.sh"; fi
    fi
    if grep -q 'kill-server' "$f"; then fail "$name has no kill-server"; else pass "$name has no kill-server"; fi
done

echo "tmux isolation: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
