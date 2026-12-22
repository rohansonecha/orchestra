#!/bin/bash
# tests/upgrade.sh — replacing the orchestra binary leaves sessions running:
# the TUI is only a control process, the agents live in tmux. The upgrade
# comes while the session is ready, still starting, or was opened before (the
# upgrade_* cases in tests/session_flow.py; the agent is a fake).
# Runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
#   bash tests/upgrade.sh                  every case
#   bash tests/upgrade.sh upgrade_ready    only these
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
[ $# -gt 0 ] || set -- upgrade_ready upgrade_starting upgrade_visited
failed=0
for case in "$@"; do
    orch_test_tmux_reset
    HOME="$ORCH_TEST_HOME/$case" python3 "$DIR/session_flow.py" "$case" || failed=1
done
exit "$failed"
