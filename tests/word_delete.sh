#!/bin/bash
# tests/word_delete.sh — Option+Delete deletes a word in orchestra's prompt,
# with and without the kitty keyboard protocol, and the protocol is turned
# off again on exit (tui/src/keyboard.rs). Also covers the delete keys inside
# an opened session (session::bind_attach_keys).
# Runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
source "$DIR/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
export BIN="${BIN:-$DIR/../tui/target/release/orchestra}"
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
python3 "$DIR/word_delete.py" "$@"
