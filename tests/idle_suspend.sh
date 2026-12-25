#!/bin/bash
# tests/idle_suspend.sh — without a board open, `orchestra watch` stops a
# session nobody uses, and leaves one that is open in tmux, open in the web
# GUI, or has a message on its way until that ends.
# Runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
# Takes about two minutes.
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="${BIN:-$DIR/../tui/target/debug/orchestra}"
BIN="$(realpath "$BIN")"
source "$DIR/lib/tmux-isolation.sh"
SERVE=""; STREAM=""
cleanup() {
    [ -z "$STREAM" ] || kill "$STREAM" 2>/dev/null || true
    [ -z "$SERVE" ] || kill "$SERVE" 2>/dev/null || true
    orch_test_cleanup
}
trap cleanup EXIT
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
STATE="$HOME/.orchestra"
DB="$STATE/orchestra.db"
STOPS="$STATE/logs/suspend.log"

PASS=0; FAIL=0
logs() { tail -n 20 "$STATE/logs/watch.log" "$STOPS" 2>/dev/null || true; }
ok() { PASS=$((PASS+1)); echo "  PASS: $1"; }
bad() { FAIL=$((FAIL+1)); echo "  FAIL: $1"; logs; }
check() { # check <name> <command...>
    local name="$1"; shift
    if "$@"; then ok "$name"; else bad "$name"; fi
}
within() { # within <seconds> <command...>: until it succeeds
    local end=$((SECONDS + $1)); shift
    until "$@"; do [ "$SECONDS" -lt "$end" ] || return 1; sleep 0.5; done
}
runs() { tmux has-session -t "=$1" 2>/dev/null; }
gone() { local s; for s in "$@"; do ! runs "$s" || return 1; done; }
stops() { grep -c "$1" "$STOPS" 2>/dev/null || true; }
logged() { [ "$(stops "$1")" = "$2" ]; }
sql() { sqlite3 -cmd '.timeout 5000' "$DB" "$1"; }
session() { # session <name> <id>
    mkdir -p "$STATE/sessions/$1"
    cat > "$STATE/sessions/$1/state.json" <<JSON
{"name":"$1","prompt":"hello","worktree_path":"/tmp","created_at":1,"last_activity":1,"state":"Idle","id":"$2","backend":"claude"}
JSON
    touch "$STATE/sessions/$1.ready"
    tmux new-session -d -s "$1" "sleep 600"
}

GUI=cccccccc-1111-2222-3333-444444444444
HELD=dddddddd-1111-2222-3333-444444444444
session idle aaaaaaaa-1111-2222-3333-444444444444
session tmuxopen bbbbbbbb-1111-2222-3333-444444444444
session guiopen "$GUI"
session held "$HELD"

"$BIN" phase list > /dev/null # creates the database
# Being sent by this shell, which runs: the watcher leaves the row alone.
OWNER="$$ $(sed 's/.*) //' "/proc/$$/stat" | cut -d' ' -f20)"
sql "INSERT INTO outbox (id, session_id, kind, text, state, created_at, tried_at, owner)
     VALUES ('m1', '$HELD', 'notice', 'hello', 'sending', strftime('%s','now'), strftime('%s','now'), '$OWNER');"
tmux new-session -d -s viewer "env -u TMUX tmux -L '$ORCHESTRA_TMUX_SOCKET' attach -t =tmuxopen"
is_open() { [ -n "$(tmux list-clients -t =tmuxopen 2>/dev/null)" ]; }
within 10 is_open || { echo "tmuxopen was not opened"; exit 1; }

# For the watcher, which `orchestra serve` starts in tmux.
tmux set-environment -g ORCHESTRA_TEST_SUSPEND_SECS 10
PORT="$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')"
"$BIN" serve "127.0.0.1:$PORT" > "$HOME/serve.log" 2>&1 &
SERVE=$!
within 10 curl -sf -o /dev/null "http://127.0.0.1:$PORT/manifest.json" || { echo "no server"; cat "$HOME/serve.log"; exit 1; }
curl -sN -H "Authorization: Bearer $("$BIN" web token)" \
    "http://127.0.0.1:$PORT/api/v2/events?chat=$GUI" > "$HOME/events" &
STREAM=$!
within 10 grep -q "^event: chat" "$HOME/events" || { echo "no chat in the stream"; head -c 500 "$HOME/events"; exit 1; }

echo "--- nobody uses it ---"
check "idle: stopped" within 60 gone idle
check "idle: logged once" within 5 logged "session=idle  reason=idle" 1

echo "--- in use ---"
sleep 20
check "open in tmux: still runs" runs tmuxopen
check "open in the web GUI: still runs" runs guiopen
check "a message on its way: still runs" runs held

echo "--- not in use any more ---"
kill "$STREAM"; wait "$STREAM" 2>/dev/null || true; STREAM=""
tmux kill-session -t =viewer
sql "DELETE FROM outbox WHERE id = 'm1';"
check "all three: stopped" within 60 gone tmuxopen guiopen held
check "four stops in the log" within 5 logged "reason=idle" 4
check "no other line in the log" logged "" 4

echo "idle_suspend: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
