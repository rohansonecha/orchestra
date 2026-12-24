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

echo "--- Basic Functionality ---"
bash "$SCRIPT_DIR/basic.sh"
echo ""

echo "--- Upgrade Safety ---"
bash "$SCRIPT_DIR/upgrade.sh"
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

echo "--- orchestra task CLI ---"
bash "$SCRIPT_DIR/task_cli.sh"
echo ""

echo "--- Agent environment ---"
bash "$SCRIPT_DIR/agent_env.sh"
echo ""

echo "--- Repo and stuck prompts ---"
bash "$SCRIPT_DIR/repo_and_prompt.sh"
echo ""

echo "--- Rename a project ---"
bash "$SCRIPT_DIR/project_rename.sh"
echo ""

echo "--- Message delivery (about 8 minutes) ---"
bash "$SCRIPT_DIR/delivery.sh"
echo ""

echo "--- Sail model sync ---"
bash "$SCRIPT_DIR/sail_models.sh"
echo ""

echo "--- Low-priority commands ---"
bash "$SCRIPT_DIR/low_priority.sh"
echo ""

echo "--- Phone page ---"
node "$SCRIPT_DIR/pwa_paste.mjs"
node "$SCRIPT_DIR/pwa_images.mjs"
node "$SCRIPT_DIR/pwa_send.mjs"
echo ""

echo "--- Rust unit tests ---"
cd "$SCRIPT_DIR/../tui" && env -u TMUX cargo test --quiet
echo ""

echo "============================================"
echo "  All tests passed!"
echo "============================================"
