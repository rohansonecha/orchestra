#!/bin/bash
# tests/typing.sh — typing in the Kanban reply box: the cursor never shows
# away from the input, and each key echoes promptly. Arguments go to
# typing.py (--link-ms, --keys, --show).
# Runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
source "$DIR/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
export BIN="${BIN:-$DIR/../tui/target/release/orchestra}"
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
python3 "$DIR/typing.py" "$@"
