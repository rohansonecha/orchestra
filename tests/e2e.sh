#!/bin/bash
# tests/e2e.sh — the tests that start sessions, all at the same time. They
# mostly wait, and each has its own temp HOME and tmux server
# (tests/lib/tmux-isolation.sh). Uses the debug build, or BIN.
#   bash tests/e2e.sh
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
if [ -z "${BIN:-}" ]; then
    (cd "$DIR/../tui" && cargo build --quiet)
    BIN="$DIR/../tui/target/debug/orchestra"
fi
export BIN
# Marks every process of this run, for the trap below.
export ORCH_E2E_RUN="$$"
source "$DIR/lib/kill-env.sh"
source "$DIR/lib/tmp.sh"

TESTS=(basic first_session upgrade repo_and_prompt project_rename rename_conversation task_cli agent_env env_protect db_unavailable two_windows cargo_shared)
parts="$(bash "$DIR/delivery.sh" --list)"
[ -n "$parts" ] || { echo "delivery.sh lists no parts"; exit 1; }
for part in $parts; do TESTS+=("delivery $part"); done

LOGS="$(orch_test_mktemp)"
mkdir "$LOGS/tmp" # the tests' temp dirs
trap 'rm -rf "$LOGS" || true' EXIT
# Each test cleans up when it is told to end; then end what is left.
interrupted() {
    trap '' INT TERM
    kill $(jobs -p) 2>/dev/null || true
    sleep 1
    orch_test_kill_env "ORCH_E2E_RUN=$ORCH_E2E_RUN"
    exit 130
}
trap interrupted INT TERM

run() { # run <script> [part]: its output and exit status go to $LOGS
    local log="$LOGS/$*" start=$SECONDS rc=0
    TMPDIR="$LOGS/tmp" bash "$DIR/$1.sh" "${@:2}" < /dev/null > "$log" 2>&1 &
    trap "kill $! 2>/dev/null; wait $!; exit 143" TERM
    wait $! || rc=$?
    echo "$rc" > "$log.rc"
    echo "$([ "$rc" = 0 ] && echo ok || echo FAILED)  $*  $((SECONDS - start)) s"
}
for t in "${TESTS[@]}"; do run $t & done
wait

failed=0
for t in "${TESTS[@]}"; do
    if [ "$(cat "$LOGS/$t.rc" 2>/dev/null)" = 0 ]; then
        # On GitHub, passing tests are folded; elsewhere they are left out.
        [ -n "${GITHUB_ACTIONS:-}" ] || continue
        echo "::group::$t"; cat "$LOGS/$t"; echo "::endgroup::"
    else
        failed=$((failed + 1))
        echo "=== FAILED: $t ==="; cat "$LOGS/$t"
    fi
done
echo "e2e: $((${#TESTS[@]} - failed)) of ${#TESTS[@]} passed in $SECONDS s"
[ "$failed" -eq 0 ]
