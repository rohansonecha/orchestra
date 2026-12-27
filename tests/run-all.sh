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

echo "--- Shell tests (about 2 minutes) ---"
bash "$SCRIPT_DIR/e2e.sh"
echo ""

echo "--- Phone page ---"
for t in "$SCRIPT_DIR"/pwa_*.mjs "$SCRIPT_DIR"/web/*.mjs; do
    case "${t##*/}" in mock.mjs|browser.mjs|push_real.mjs) ;; *) node "$t" || exit 1 ;; esac
done
echo ""

echo "--- Artifact gate ---"
python3 "$SCRIPT_DIR/artifact_gate.py"
echo ""

echo "--- pi extension ---"
node "$SCRIPT_DIR/image_limit.mjs"
echo ""

echo "--- Rust unit tests ---"
cd "$SCRIPT_DIR/../tui" && env -u TMUX cargo test --quiet
echo ""

echo "============================================"
echo "  All tests passed!"
echo "============================================"
