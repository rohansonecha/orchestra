#!/bin/bash
# tests/db_locked.sh — the board keeps running while another process holds
# the database's write lock: a finished worker is stopped after the lock is
# gone, and the main loop never stalls meanwhile.
# Runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
source "$DIR/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
BIN="${BIN:-$DIR/../tui/target/debug/orchestra}"
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
STATE="$HOME/.orchestra"
DB="$STATE/orchestra.db"
TASK=bbbbbbbb-1111-2222-3333-444444444444
WORKER=aaaaaaaa-1111-2222-3333-444444444444
DOC="$STATE/tasks/$TASK/impl-plan.md"

PASS=0; FAIL=0
ok() { PASS=$((PASS+1)); echo "  PASS: $1"; }
bad() { FAIL=$((FAIL+1)); echo "  FAIL: $1"; echo "$2" | head -40; }
within() { # within <seconds> <command...>: until it succeeds
    local end=$((SECONDS + $1)); shift
    until "$@"; do [ "$SECONDS" -lt "$end" ] || return 1; sleep 0.2; done
}
screen() { tmux capture-pane -p -J -t board; }
shows() { screen | grep -qF -- "$1"; }
worker_gone() { ! tmux has-session -t =w1 2>/dev/null; }

# A task in Testing whose implementer still runs; its document is not done yet.
mkdir -p "$STATE/sessions/w1" "$(dirname "$DOC")"
cat > "$STATE/sessions/w1/state.json" <<JSON
{"name":"w1","prompt":"hello","worktree_path":"/tmp","created_at":1,"last_activity":1,"state":"Idle","id":"$WORKER","backend":"claude"}
JSON
touch "$STATE/sessions/w1.ready"
echo "> status: in_progress; waiting_for: none; round: 1" > "$DOC"
"$BIN" phase list > /dev/null
sqlite3 "$DB" "INSERT INTO tasks (id, project, phase, created_at, updated_at) VALUES ('$TASK', 'default', 'testing', 1, 1);
    INSERT INTO task_sessions (session_id, task_id, role, created_at) VALUES ('$WORKER', '$TASK', 'implementer', 1);"
tmux new-session -d -s w1 "sleep 600"
tmux new-session -d -s board -x 200 -y 40 "$BIN"
within 20 shows "default" || { echo "the board did not start"; screen; exit 1; }
sleep 3

# Hold the write lock until $HOME/release exists.
python3 - "$DB" "$HOME" <<'PY' &
import os, sqlite3, sys, time
c = sqlite3.connect(sys.argv[1], timeout=10, isolation_level=None)
c.execute("BEGIN IMMEDIATE")
open(sys.argv[2] + "/locked", "w").close()
while not os.path.exists(sys.argv[2] + "/release"):
    time.sleep(0.1)
c.execute("COMMIT")
PY
LOCKER=$!
within 15 test -e "$HOME/locked" || { echo "could not lock the database"; exit 1; }
echo "> status: done; waiting_for: none; round: 1" > "$DOC"

if within 40 shows "Finished agents not stopped"; then ok "the board says why it skipped"; else bad "the board says why it skipped" "$(screen)"; fi
sleep 8 # health.rs looks every 2 s for a loop that is 3 s late
STALLS="$(grep -A1 '^phase: ' "$STATE/logs/hangs.log" 2>/dev/null || true)"
if [ -z "$STALLS" ]; then ok "the main loop never stalled"; else bad "the main loop never stalled" "$STALLS"; fi
if worker_gone; then bad "the worker still runs during the lock" ""; else ok "the worker still runs during the lock"; fi
touch "$HOME/release"; wait "$LOCKER"
if within 45 worker_gone; then ok "the worker is stopped once the lock is gone"; else bad "the worker is stopped once the lock is gone" "$(screen)"; fi

echo "db_locked: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
