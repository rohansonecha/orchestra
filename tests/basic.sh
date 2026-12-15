#!/bin/bash
# tests/basic.sh — Basic dispatch, attach, detach test.
#
# Verifies the core TUI flow:
#   1. Dispatch a new session (type prompt + Enter)
#   2. Session appears in list with correct state
#   3. Session transitions from Initializing -> Working
#   4. Attach to session (Right arrow) — see pi
#   5. Detach (tmux detach-client) — back to TUI
#   6. Session still in list after detach
#   7. Left arrow keybinding is set for real users
#
# Note: tui-use can't trigger tmux root-table key bindings (Left arrow,
# Ctrl+C) because tmux attach reads from /dev/tty, not the PTY that
# tui-use writes to. We use `tmux detach-client` directly to test the
# detach behavior, and separately verify the keybinding is set.
#
# Runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
#   bash tests/basic.sh

set -euo pipefail
source "$(cd "$(dirname "$0")" && pwd)/lib/tmux-isolation.sh"

ORCHESTRA_DIR="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${BIN:-$ORCHESTRA_DIR/tui/target/release/orchestra}"
(cd "$ORCHESTRA_DIR/tui" && cargo build --release --quiet)
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }

PASS=0
FAIL=0

assert_contains() {
    local desc="$1"
    local haystack="$2"
    local needle="$3"
    if echo "$haystack" | grep -q "$needle"; then
        echo "  PASS: $desc"
        PASS=$((PASS + 1))
    else
        echo "  FAIL: $desc (expected '$needle' in output)"
        echo "  --- snapshot debug ---"
        echo "$haystack" | head -15
        echo "  ---"
        FAIL=$((FAIL + 1))
    fi
}

assert_not_contains() {
    local desc="$1"
    local haystack="$2"
    local needle="$3"
    if echo "$haystack" | grep -q "$needle"; then
        echo "  FAIL: $desc (did not expect '$needle' in output)"
        echo "  --- snapshot debug ---"
        echo "$haystack" | head -15
        echo "  ---"
        FAIL=$((FAIL + 1))
    else
        echo "  PASS: $desc"
        PASS=$((PASS + 1))
    fi
}

# The dispatched session is on the private tmux server, not the default one.
assert_private_session() {
    local name
    name=$(ls "$HOME"/.orchestra/sessions/*.ready 2>/dev/null | head -1 | xargs -r basename | sed 's/\.ready//' || true)
    if [ -n "$name" ] && tmux ls 2>/dev/null | grep -q "^$name:"; then
        echo "  PASS: session on the private tmux server"
        PASS=$((PASS + 1))
    else
        echo "  FAIL: session '$name' not on the private tmux server"
        FAIL=$((FAIL + 1))
    fi
    if [ -n "$name" ] && env -u TMUX tmux ls 2>/dev/null | grep -q "^$name:"; then
        echo "  FAIL: session '$name' is on the default tmux server"
        FAIL=$((FAIL + 1))
    else
        echo "  PASS: session not on the default tmux server"
        PASS=$((PASS + 1))
    fi
}

reset_state() { tui-use kill 2>/dev/null || true; orch_test_tmux_reset; sleep 1; rm -rf "$HOME/.orchestra/sessions/"* 2>/dev/null || true; }

trap 'reset_state; orch_test_cleanup' EXIT

echo "=== Basic Dispatch/Attach/Detach Test ==="

# Clean state
reset_state

# Start TUI
tui-use start env HOME="$HOME" ORCHESTRA_TEST=1 ORCHESTRA_TMUX_SOCKET="$ORCHESTRA_TMUX_SOCKET" "$BIN"
sleep 2

# Verify TUI is running
snapshot=$(tui-use snapshot)
assert_contains "TUI started" "$snapshot" "Sessions"

# Dispatch a session
tui-use type "write a hello world script"
sleep 0.3
tui-use press enter
sleep 1

# Verify session appears in list
snapshot=$(tui-use snapshot)
assert_contains "session in list" "$snapshot" "write-a-hello"
assert_contains "dispatched status" "$snapshot" "Dispatched"

# Wait for session to be ready (up to 30 seconds)
echo "  Waiting for session to be ready..."
READY=0
for i in $(seq 1 60); do
    if ls "$HOME"/.orchestra/sessions/*.ready 2>/dev/null | grep -q .; then
        READY=1
        break
    fi
    sleep 0.5
done
if [ "$READY" -eq 1 ]; then
    echo "  PASS: session became ready"
    PASS=$((PASS + 1))
else
    echo "  FAIL: session did not become ready within 30s"
    FAIL=$((FAIL + 1))
fi
assert_private_session

# Verify state transitioned to Working (●)
sleep 1
snapshot=$(tui-use snapshot)
assert_contains "session shows Working state" "$snapshot" "●"
assert_not_contains "session still shows Initializing icon" "$snapshot" "◐"

# Attach to session — verify we left the TUI (no "Sessions" title)
tui-use press arrow_right
sleep 4
snapshot=$(tui-use snapshot)
assert_not_contains "left TUI after attach" "$snapshot" "Sessions"

# Detach — tui-use can't trigger tmux key bindings (see header comment),
# so we use tmux detach-client directly. This tests the same behavior:
# detaching brings us back to the TUI without killing the session.
tmux detach-client 2>/dev/null
sleep 2
snapshot=$(tui-use snapshot)
assert_contains "back in TUI after detach" "$snapshot" "Sessions"
assert_contains "session still in list after detach" "$snapshot" "write-a-hello"

# Verify the Left arrow keybinding is set for real users
# (tui-use can't test this interactively, but we can verify it's configured)
keybindings=$(tmux list-keys -T root 2>/dev/null)
assert_contains "Left arrow bound to detach" "$keybindings" "Left"
assert_contains "Left arrow detaches" "$keybindings" "detach-client"

# Verify tmux session still alive after detach
if tmux has-session -t "$(ls "$HOME"/.orchestra/sessions/*.ready | head -1 | xargs basename | sed 's/\.ready//')" 2>/dev/null; then
    echo "  PASS: tmux session alive after detach"
    PASS=$((PASS + 1))
else
    echo "  FAIL: tmux session died after detach"
    FAIL=$((FAIL + 1))
fi

echo ""
echo "Results: $PASS passed, $FAIL failed"
if [ "$FAIL" -gt 0 ]; then
    exit 1
fi
