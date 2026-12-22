#!/bin/bash
# tests/basic.sh — start a session from the TUI, open it, come back, quit.
# The case is `basic` in tests/session_flow.py; the agent is a fake.
# Runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
#   bash tests/basic.sh
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
source "$DIR/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
if [ -z "${BIN:-}" ]; then
    (cd "$DIR/../tui" && cargo build --release --quiet)
    BIN="$DIR/../tui/target/release/orchestra"
fi
export BIN
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
python3 "$DIR/session_flow.py" basic
