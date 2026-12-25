#!/bin/bash
# tests/db_locked.sh — another process that holds the database's write lock
# holds up neither `orchestra watch` nor the board: the first stops a finished
# worker during the lock and an idle one at the latest after it, and the
# board's main loop never stalls. A Done task is cleaned up only after the lock.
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
DONE_TASK=cccccccc-1111-2222-3333-444444444444
DOC="$STATE/tasks/$TASK/impl-plan.md"
FRAMES="$HOME/frames.log"

PASS=0; FAIL=0
ok() { PASS=$((PASS+1)); echo "  PASS: $1"; }
bad() { FAIL=$((FAIL+1)); echo "  FAIL: $1"; echo "$2" | head -40; }
within() { # within <seconds> <command...>: until it succeeds
    local end=$((SECONDS + $1)); shift
    until "$@"; do [ "$SECONDS" -lt "$end" ] || return 1; sleep 0.2; done
}
screen() { tmux capture-pane -p -J -t board; }
shows() { screen | grep -qF -- "$1"; }
done_cleaned() { grep -qs "task ${DONE_TASK:0:8} cleaned" "$STATE/logs/cleanup.log"; }
worker_gone() { ! tmux has-session -t =w1 2>/dev/null; }

# Frames of the board that took over a second: a stop that waits for the lock
# takes about five.
slow_frames() { awk 'match($0, /total [0-9]+ ms/) { split(substr($0, RSTART), w, " "); if (w[2] > 1000) print }' "$FRAMES"; }

# scenario finished: the worker's document says done during the lock.
# scenario idle: nobody uses the worker for 8 s; the watcher stops it at the
# latest once the lock is released.
scenario() {
    local name="$1" locker locked slow

    # A task in Testing whose implementer still runs; its document is not done yet.
    mkdir -p "$STATE/sessions/w1" "$(dirname "$DOC")"
    cat > "$STATE/sessions/w1/state.json" <<JSON
{"name":"w1","prompt":"hello","worktree_path":"/tmp","created_at":1,"last_activity":1,"state":"Idle","id":"$WORKER","backend":"claude"}
JSON
    touch "$STATE/sessions/w1.ready"
    echo "> status: in_progress; waiting_for: none; round: 1" > "$DOC"
    "$BIN" phase list > /dev/null
    sqlite3 -cmd '.timeout 5000' "$DB" "INSERT INTO tasks (id, project, phase, created_at, updated_at) VALUES ('$TASK', 'default', 'testing', 1, 1);
        INSERT INTO task_sessions (session_id, task_id, role, created_at) VALUES ('$WORKER', '$TASK', 'implementer', 1);"
    tmux new-session -d -s w1 "sleep 600"
    # For the watcher, which the board starts in tmux.
    if [ "$name" = idle ]; then tmux set-environment -g ORCHESTRA_TEST_SUSPEND_SECS 8; fi
    tmux new-session -d -s board -x 200 -y 40 "env ORCHESTRA_FRAME_LOG='$FRAMES' '$BIN'"
    within 20 shows "default" || { echo "the board did not start"; screen; exit 1; }
    sleep 3

    # Add a task that is due for cleanup 10 s from now (120 s after its move to
    # Done), and at once hold the write lock until $HOME/release exists: no pass
    # that began before the lock cleans it.
    python3 - "$DB" "$HOME" "$DONE_TASK" <<'PY' &
import os, sqlite3, sys, time
c = sqlite3.connect(sys.argv[1], timeout=10, isolation_level=None)
c.execute("BEGIN IMMEDIATE")
c.execute("INSERT INTO tasks (id, project, phase, created_at, updated_at) VALUES (?, 'default', 'done', 1, 1)", sys.argv[3:])
c.execute("INSERT INTO phase_transitions (task_id, from_phase, to_phase, created_at) VALUES (?, 'review', 'done', ?)", (sys.argv[3], int(time.time()) - 110))
c.execute("COMMIT")
c.execute("BEGIN IMMEDIATE")
open(sys.argv[2] + "/locked", "w").close()
while not os.path.exists(sys.argv[2] + "/release"):
    time.sleep(0.1)
c.execute("COMMIT")
PY
    locker=$!
    within 15 test -e "$HOME/locked" || { echo "could not lock the database"; exit 1; }
    locked=$SECONDS
    : > "$FRAMES"
    if worker_gone; then echo "$name: the worker was stopped before the lock"; exit 1; fi
    if [ "$name" = finished ]; then echo "> status: done; waiting_for: none; round: 1" > "$DOC"; fi

    if [ "$name" = finished ]; then
        if within 40 worker_gone; then ok "$name: the worker is stopped during the lock"; else bad "$name: the worker is stopped during the lock" "$(screen)"; fi
    else
        sleep 15 # past the limit, and a pass of the watcher
    fi
    sleep 8 # more frames under the lock
    slow="$(slow_frames)"
    if ! grep -q 'total [0-9]* ms' "$FRAMES"; then bad "$name: the main loop never stalled" "no frame was logged"
    elif [ -n "$slow" ]; then bad "$name: the main loop never stalled" "$slow"
    else ok "$name: the main loop never stalled"; fi
    # Due 10 s into the lock, and a pass comes every 15 s: after 35 s one has
    # seen the Done task when it was due.
    if [ "$name" = finished ]; then
        while [ $((SECONDS - locked)) -lt 35 ]; do sleep 0.5; done
        if done_cleaned; then bad "$name: the Done task waits for the lock" "$(cat "$STATE/logs/cleanup.log")"
        else ok "$name: the Done task waits for the lock"; fi
    fi
    touch "$HOME/release"; wait "$locker"
    if [ "$name" = finished ]; then
        if within 40 done_cleaned; then ok "$name: the Done task is cleaned up after the lock"
        else bad "$name: the Done task is cleaned up after the lock" "$(tail -20 "$STATE"/logs/{watch,cleanup}.log)"; fi
    else
        if within 90 worker_gone; then ok "$name: the worker is stopped, at the latest after the lock"
        else bad "$name: the worker is stopped, at the latest after the lock" "$(tail -20 "$STATE/logs/watch.log")"; fi
    fi
}

scenario finished
orch_test_tmux_reset
# Again while the board, which is ending, still writes there.
within 10 rm -rf "$STATE" "$HOME/locked" "$HOME/release"
scenario idle

echo "db_locked: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
