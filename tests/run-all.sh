#!/bin/bash
# tests/run-all.sh — Run all orchestra tests.
#
# Every script runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
#   bash ~/orchestra/tests/run-all.sh
#
# Any failure is a regression — either fix the code or fix the test.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
source "$SCRIPT_DIR/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT

echo "============================================"
echo "  Orchestra Test Suite"
echo "============================================"
echo ""

# The suites use one build or the other.
(cd "$SCRIPT_DIR/../tui" && cargo build --quiet && cargo build --release --quiet)

echo "--- tmux isolation ---"
bash "$SCRIPT_DIR/tmux_isolation.sh"
echo ""

echo "--- Sessions and message delivery (about 2 minutes) ---"
bash "$SCRIPT_DIR/e2e.sh"
echo ""

echo "--- Typing: cursor and echo ---"
bash "$SCRIPT_DIR/typing.sh"
bash "$SCRIPT_DIR/board_copy.sh"
echo ""

echo "--- New version notice ---"
bash "$SCRIPT_DIR/new_version_notice.sh"
echo ""

echo "--- Word delete keys (kitty protocol) ---"
bash "$SCRIPT_DIR/word_delete.sh"
echo ""

echo "--- Sail model sync ---"
bash "$SCRIPT_DIR/sail_models.sh"
echo ""

echo "--- Artifact gate ---"
python3 "$SCRIPT_DIR/artifact_gate.py"
echo ""

echo "--- gh and git credentials ---"
bash "$SCRIPT_DIR/gh_credential.sh"
echo ""

echo "--- install.sh and the GitHub token ---"
bash "$SCRIPT_DIR/install_token.sh"
echo ""

echo "--- Low-priority commands ---"
bash "$SCRIPT_DIR/low_priority.sh"
echo ""

echo "--- Phone page ---"
node "$SCRIPT_DIR/pwa_paste.mjs"
node "$SCRIPT_DIR/pwa_images.mjs"
node "$SCRIPT_DIR/pwa_send.mjs"
node "$SCRIPT_DIR/pwa_errors.mjs"
echo ""

echo "--- The web GUI in real browsers ---"
if [ -n "${PLAYWRIGHT:-}" ]; then bash "$SCRIPT_DIR/web/browser.sh"
else echo "skipped: set PLAYWRIGHT (tests/web/browser.sh)"; fi
echo ""

echo "--- Rust unit tests ---"
cd "$SCRIPT_DIR/../tui" && env -u TMUX cargo test --quiet
echo ""

echo "============================================"
echo "  All tests passed!"
echo "============================================"
