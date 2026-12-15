#!/bin/bash
# tests/upgrade.sh — Upgrade safety tests.
#
# Verifies that upgrading the TUI binary (control plane) does NOT
# break live sessions (data plane). The TUI is just a control process —
# sessions live in tmux, which is independent. Upgrading = kill TUI,
# rebuild, restart. Sessions should survive.
#
# Tests upgrade at different points:
#   1. After dispatch, before attach (session ready)
#   2. While session is still initializing
#   3. After detach (verify re-attach works)
#
# Note: tui-use can't trigger tmux root-table key bindings (Left arrow,
# Ctrl+C) because tmux attach reads from /dev/tty, not the PTY that
# tui-use writes to. We use `tmux detach-client` directly to test detach.
#
# Runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
#   bash tests/upgrade.sh

set -euo pipefail
source "$(cd "$(dirname "$0")" && pwd)/lib/tmux-isolation.sh"

ORCHESTRA_DIR="$(cd "$(dirname "$0")/.." && pwd)"
export PATH="$ORCHESTRA_DIR/tui/target/release:$PATH"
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
        FAIL=$((FAIL + 1))
    fi
}

assert_not_contains() {
    local desc="$1"
    local haystack="$2"
    local needle="$3"
    if echo "$haystack" | grep -q "$needle"; then
        echo "  FAIL: $desc (did not expect '$needle' in output)"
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

# Simulate an upgrade: kill TUI, rebuild, restart.
# tmux sessions survive because they're independent processes.
# This is the control/data plane separation — the TUI (control plane)
# can be killed and rebuilt without affecting tmux (data plane).
do_upgrade() {
    echo "  [upgrade] Killing TUI process..."
    tui-use kill 2>/dev/null || true
    sleep 1

    echo "  [upgrade] Rebuilding binary..."
    cd "$ORCHESTRA_DIR/tui" && cargo build --release 2>&1 | tail -1

    echo "  [upgrade] Restarting TUI..."
    tui-use start env HOME="$HOME" ORCHESTRA_TEST=1 ORCHESTRA_TMUX_SOCKET="$ORCHESTRA_TMUX_SOCKET" "$BIN"
    sleep 2
}

wait_for_ready() {
    local timeout="${1:-30}"
    local elapsed=0
    while [ "$elapsed" -lt "$((timeout * 2))" ]; do
        if ls "$HOME"/.orchestra/sessions/*.ready 2>/dev/null | grep -q .; then
            return 0
        fi
        sleep 0.5
        elapsed=$((elapsed + 1))
    done
    return 1
}

trap 'reset_state; orch_test_cleanup' EXIT

echo "=== Upgrade Safety Tests ==="
echo ""
echo "Control plane (TUI binary) vs data plane (tmux sessions)."
echo "Upgrading the control plane must not affect the data plane."
echo ""

# ---------------------------------------------------------------------------
# Test 1: Upgrade after dispatch, before attach
# ---------------------------------------------------------------------------
echo "--- Test 1: Upgrade after dispatch, before attach ---"
reset_state

tui-use start env HOME="$HOME" ORCHESTRA_TEST=1 ORCHESTRA_TMUX_SOCKET="$ORCHESTRA_TMUX_SOCKET" "$BIN"
sleep 2
tui-use type "write a hello world script"
sleep 0.3
tui-use press enter
sleep 1

# Wait for ready
if ! wait_for_ready 30; then
    echo "  FAIL: session did not become ready"
    FAIL=$((FAIL + 1))
else
    echo "  PASS: session ready before upgrade"
    PASS=$((PASS + 1))
fi

# Verify tmux session exists before upgrade
SESSION_NAME=$(ls "$HOME"/.orchestra/sessions/*.ready 2>/dev/null | head -1 | xargs basename | sed 's/\.ready//')
assert_private_session
if tmux has-session -t "$SESSION_NAME" 2>/dev/null; then
    echo "  PASS: tmux session alive before upgrade"
    PASS=$((PASS + 1))
else
    echo "  FAIL: tmux session not found before upgrade"
    FAIL=$((FAIL + 1))
fi

# Upgrade
do_upgrade

# Verify session survived the upgrade
snapshot=$(tui-use snapshot)
assert_contains "session in list after upgrade" "$snapshot" "write-a-hello"

# Verify tmux session still alive
if tmux has-session -t "$SESSION_NAME" 2>/dev/null; then
    echo "  PASS: tmux session survived upgrade"
    PASS=$((PASS + 1))
else
    echo "  FAIL: tmux session died during upgrade"
    FAIL=$((FAIL + 1))
fi

# Attach after upgrade — verify we left the TUI
tui-use press arrow_right
sleep 2
snapshot=$(tui-use snapshot)
assert_not_contains "attachable after upgrade" "$snapshot" "Sessions"

# Detach — tui-use can't trigger tmux key bindings, use detach-client directly
tmux detach-client 2>/dev/null
sleep 2

echo ""

# ---------------------------------------------------------------------------
# Test 2: Upgrade while session is initializing
# ---------------------------------------------------------------------------
echo "--- Test 2: Upgrade while session is initializing ---"
reset_state

tui-use start env HOME="$HOME" ORCHESTRA_TEST=1 ORCHESTRA_TMUX_SOCKET="$ORCHESTRA_TMUX_SOCKET" "$BIN"
sleep 2
tui-use type "write a comprehensive test suite for the authentication module with unit tests integration tests and mock fixtures"
sleep 0.3
tui-use press enter
sleep 2

# Upgrade while still initializing (don't wait for ready)
echo "  Upgrading while session is initializing..."
do_upgrade

# Verify session survived
snapshot=$(tui-use snapshot)
assert_contains "session survived upgrade during init" "$snapshot" "write-a-comprehensive"

# Wait for ready (might take a while for complex prompt)
echo "  Waiting for session to become ready..."
if wait_for_ready 60; then
    echo "  PASS: session became ready after upgrade"
    PASS=$((PASS + 1))
else
    echo "  FAIL: session did not become ready after upgrade"
    FAIL=$((FAIL + 1))
fi
assert_private_session

# Attach after upgrade — verify we left the TUI
tui-use press arrow_right
sleep 2
snapshot=$(tui-use snapshot)
assert_not_contains "attachable after upgrade during init" "$snapshot" "Sessions"

# Detach
tmux detach-client 2>/dev/null
sleep 2

echo ""

# ---------------------------------------------------------------------------
# Test 3: Upgrade after detach, verify re-attach
# ---------------------------------------------------------------------------
echo "--- Test 3: Upgrade after detach, re-attach ---"
reset_state

tui-use start env HOME="$HOME" ORCHESTRA_TEST=1 ORCHESTRA_TMUX_SOCKET="$ORCHESTRA_TMUX_SOCKET" "$BIN"
sleep 2
tui-use type "write a hello world script"
sleep 0.3
tui-use press enter

# Wait for ready
wait_for_ready 30

# Attach and detach
tui-use press arrow_right
sleep 2
tui-use press arrow_left
sleep 2

# Record session name
SESSION_NAME=$(ls "$HOME"/.orchestra/sessions/*.ready 2>/dev/null | head -1 | xargs basename | sed 's/\.ready//')
assert_private_session

# Upgrade
do_upgrade

# Verify session still in list
snapshot=$(tui-use snapshot)
assert_contains "session in list after post-detach upgrade" "$snapshot" "write-a-hello"

# Verify tmux session still alive
if tmux has-session -t "$SESSION_NAME" 2>/dev/null; then
    echo "  PASS: tmux session survived post-detach upgrade"
    PASS=$((PASS + 1))
else
    echo "  FAIL: tmux session died during post-detach upgrade"
    FAIL=$((FAIL + 1))
fi

# Re-attach
tui-use press arrow_right
sleep 2
snapshot=$(tui-use snapshot)
assert_not_contains "re-attachable after upgrade" "$snapshot" "Sessions"

# Detach
tmux detach-client 2>/dev/null
sleep 2

echo ""
echo "Results: $PASS passed, $FAIL failed"
if [ "$FAIL" -gt 0 ]; then
    exit 1
fi
