#!/bin/bash
# tests/new_version_notice.sh — an open board says so when `orchestra upgrade`
# replaced its binary, and a restarted board no longer does.
# Runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
source "$DIR/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
BIN="${BIN:-$DIR/../tui/target/release/orchestra}"
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
NOTICE="new version installed, restart orchestra"
APP="$HOME/app/orchestra"
mkdir "$HOME/app"
cp "$BIN" "$APP"

screen() { tmux capture-pane -p -t "$1"; }
fail() { echo "FAIL: $1"; screen "$2"; exit 1; }
start() {
    tmux new-session -d -s "$1" -x 100 -y 30 \
        "HOME=$HOME ORCHESTRA_TEST=1 ORCHESTRA_TMUX_SOCKET=$ORCHESTRA_TMUX_SOCKET $APP"
    for _ in $(seq 50); do screen "$1" | grep -q "orchestra · kanban" && break; sleep 0.2; done
    sleep 3 # a few reloads
    if screen "$1" | grep -q "$NOTICE"; then fail "notice on an up-to-date board" "$1"; fi
}

start old
# As cargo does: remove the old file, then put the new one in its place.
rm "$APP"
cp "$BIN" "$APP"
for _ in $(seq 50); do screen old | grep -q "$NOTICE" && break; sleep 0.2; done
screen old | grep -q "$NOTICE" || fail "no notice after the binary was replaced" old
tmux send-keys -t old Tab
sleep 1
screen old | grep -q "$NOTICE" || fail "no notice in the Sessions view" old
tmux kill-session -t old
start restarted
echo "PASS new_version_notice"
