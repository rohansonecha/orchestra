#!/bin/bash
# tests/db_unavailable.sh — when the database cannot be opened, the commands,
# serve, watch, a session start and the TUI say why and fail; none of them
# goes on with an empty database.
# Runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
source "$DIR/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
BIN="${BIN:-$DIR/../tui/target/debug/orchestra}"
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
DB="$HOME/.orchestra/orchestra.db"
WHY="cannot open the database $DB"
PORT="$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')"
URL="http://127.0.0.1:$PORT"

PASS=0; FAIL=0
ok() { PASS=$((PASS+1)); echo "  PASS: $1"; }
bad() { FAIL=$((FAIL+1)); echo "  FAIL: $1"; echo "$2" | head -20; }
refuses() { # refuses <name> <command...>: it prints WHY and exits non-zero by itself
    local name="$1" out rc=0; shift
    out="$("$@" 2>&1)" || rc=$?
    if [ "$rc" != 0 ] && [ "$rc" != 124 ] && grep -qF -- "$WHY" <<<"$out" && ! grep -qF "No tasks." <<<"$out"; then
        ok "$name"
    else
        bad "$name (exit $rc)" "$out"
    fi
}
# Every write to a file fails, as on a full disk (output goes to a pipe).
full_disk() { (trap '' XFSZ; ulimit -f 0; "$@"); }
within() { # within <seconds> <command...>: until it succeeds
    local end=$((SECONDS + $1)); shift
    until "$@"; do [ "$SECONDS" -lt "$end" ] || return 1; sleep 0.2; done
}

mkdir -p "$HOME/.orchestra/sessions/orch-1"
cat > "$HOME/.orchestra/sessions/orch-1/state.json" <<'JSON'
{"name":"orch-1","prompt":"hello","worktree_path":"/tmp","created_at":1,"last_activity":1,"state":"Completed","id":"aaaaaaaa-1111-2222-3333-444444444444","backend":"claude"}
JSON

echo "full disk"
refuses "phase list, new database" full_disk "$BIN" phase list
rm -f "$DB"*
"$BIN" phase list > /dev/null
refuses "phase list, existing database" full_disk "$BIN" phase list
refuses "project status, existing database" full_disk "$BIN" project status

echo "serve, database lost while it runs"
TOKEN="$("$BIN" web token)"
api() { curl -m 20 -H "Authorization: Bearer $TOKEN" "$@"; }
"$BIN" serve "127.0.0.1:$PORT" > "$HOME/serve.log" 2>&1 &
SERVE=$!
within 20 api -sf -o /dev/null "$URL/api/board" || bad "serve answers" "$(cat "$HOME/serve.log")"
mv "$DB" "$DB.kept"
OUT="$(api -s -w ' %{http_code}' "$URL/api/board")"
if grep -qF "$WHY: the file is gone" <<<"$OUT" && [ "${OUT##* }" = 500 ]; then ok "the board request says the file is gone"; else bad "the board request says the file is gone" "$OUT"; fi
refuses "phase list, database gone" "$BIN" phase list
if [ -e "$DB" ]; then bad "no empty database in its place" "$(ls -la "$HOME/.orchestra")"; else ok "no empty database in its place"; fi
mkdir "$DB" # fails if anything created an empty database meanwhile
OUT="$(api -s -w ' %{http_code}' "$URL/api/board")"
if grep -qF "$WHY" <<<"$OUT" && [ "${OUT##* }" = 500 ]; then ok "the board request says why"; else bad "the board request says why" "$OUT"; fi
OUT="$(api -s -w ' %{http_code}' -d '{"name":"lost"}' "$URL/api/projects")"
if grep -qF "$WHY" <<<"$OUT" && [ "${OUT##* }" = 500 ]; then ok "a write says why"; else bad "a write says why" "$OUT"; fi
OUT="$(api -s -w ' %{http_code}' -H 'Content-Type: application/json' -d '{"name":"lost"}' "$URL/api/v2/projects")"
if grep -qF "$WHY" <<<"$OUT" && [ "${OUT##* }" = 500 ]; then ok "a write in the web GUI says why"; else bad "a write in the web GUI says why" "$OUT"; fi
rmdir "$DB"; mv "$DB.kept" "$DB"
if api -sf -o /dev/null "$URL/api/board"; then ok "serve works again with the database back"; else bad "serve works again with the database back" ""; fi
kill "$SERVE"; wait "$SERVE" 2>/dev/null || true

echo "watch, database lost while it runs"
orch_test_tmux_reset # a watcher that serve started would hold the lease
LOG="$HOME/.orchestra/logs/watch.log"
leased() { [ "$(sqlite3 -cmd '.timeout 5000' "$DB" "select pid from watcher_lease" 2>/dev/null)" = "$WATCH" ]; }
logged() { grep -qF -- "$1" "$LOG"; }
rm -f "$DB"*
"$BIN" phase list > /dev/null
mkdir -p "$(dirname "$LOG")"; : > "$LOG"
"$BIN" watch > /dev/null 2>&1 &
WATCH=$!
if within 20 leased; then ok "the watcher has the lease"; else bad "the watcher has the lease" "$(cat "$LOG")"; fi
rm -f "$DB"
if within 20 logged "$WHY: the file is gone"; then ok "the watcher logs that the file is gone"; else bad "the watcher logs that the file is gone" "$(cat "$LOG")"; fi
if [ -e "$DB" ]; then bad "the watcher creates no database" "$(ls -la "$HOME/.orchestra")"; else ok "the watcher creates no database"; fi
rm -f "$DB"*
"$BIN" phase list > /dev/null
if within 20 logged "the database file was replaced"; then ok "the watcher logs the new file"; else bad "the watcher logs the new file" "$(cat "$LOG")"; fi
if within 20 leased; then ok "the watcher has the lease in the new database"; else bad "the watcher has the lease in the new database" "$(cat "$LOG")"; fi
kill "$WATCH"; wait "$WATCH" 2>/dev/null || true
: > "$LOG" # "watch logs why" below must not pass on these lines

echo "a database that cannot be opened"
orch_test_tmux_reset
rm -f "$DB"*; mkdir "$DB"
refuses "task list" "$BIN" task list
refuses "project status" "$BIN" project status
refuses "phase list" "$BIN" phase list
refuses "spawn" "$BIN" spawn --no-repo hello
refuses "models refresh" "$BIN" models refresh --dry-run
refuses "resume" "$BIN" resume orch-1
if tmux has-session -t =orch-1 2>/dev/null; then bad "no session was started" "$(tmux ls)"; else ok "no session was started"; fi
refuses "serve" timeout 20 "$BIN" serve "127.0.0.1:$PORT"
refuses "watch" timeout 20 "$BIN" watch
if grep -qF "$WHY" "$HOME/.orchestra/logs/watch.log"; then ok "watch logs why"; else bad "watch logs why" ""; fi
tmux new-session -d -s board -x 200 -y 30 "$BIN; echo exit=\$?; sleep 60"
shown() { tmux capture-pane -p -J -t board | grep -q "exit="; }
within 20 shown || true
SCREEN="$(tmux capture-pane -p -J -t board)"
if grep -qF "$WHY" <<<"$SCREEN" && grep -q "exit=1" <<<"$SCREEN"; then ok "the TUI shows why and exits 1"; else bad "the TUI shows why and exits 1" "$SCREEN"; fi

echo "db_unavailable: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
