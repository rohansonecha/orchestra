#!/bin/bash
# tests/watch_reexec.sh — `orchestra watch` restarts itself when its binary is
# replaced, also on a machine that has made Sailboxes, where it looks after
# them on every pass, and while a message waits in an agent's queue. And
# `orchestra upgrade` leaves the watcher's work on a Sailbox alone: it switches
# when that is done. Without a watcher, `orchestra upgrade` starts one.
# Runs on private tmux servers and temp HOMEs (tests/lib/tmux-isolation.sh).
# Takes about 30 seconds.
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="${BIN:-$DIR/../tui/target/debug/orchestra}"
BIN="$(realpath "$BIN")"
source "$DIR/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
# Nothing listens there: no request may reach Sail.
export ORCHESTRA_SAIL_API="http://127.0.0.1:9"

PASS=0; FAIL=0
check() { # check <name> <command...>
    local name="$1"; shift
    if "$@"; then PASS=$((PASS+1)); echo "  PASS: $name"; return; fi
    FAIL=$((FAIL+1)); echo "  FAIL: $name"
    tail -n 20 "$HOME"/*/.orchestra/logs/watch.log 2>/dev/null || true
}
within() { # within <seconds> <command...>: until it succeeds
    local end=$((SECONDS + $1)); shift
    until "$@"; do [ "$SECONDS" -lt "$end" ] || return 1; sleep 0.5; done
}
logged() { # logged <case> <text> <count>
    [ "$(grep -cF "$2" "$HOME/$1/.orchestra/logs/watch.log" 2>/dev/null || true)" = "$3" ]
}
watchers() { pgrep -cf "^$HOME/$1/orchestra watch" || true; }

start() { # start <case>
    cp "$BIN" "$HOME/$1/orchestra"
    tmux new-session -d -s "$1" "HOME='$HOME/$1' exec '$HOME/$1/orchestra' watch"
}
mkdir -p "$HOME/local/.orchestra" "$HOME/boxes/.orchestra" "$HOME/queued/.orchestra/sessions/busy"
echo 0123456789abcdef0123456789abcdef > "$HOME/boxes/.orchestra/install-id"
for c in local boxes queued; do start "$c"; done
for c in local boxes queued; do check "$c: the watcher runs" within 15 logged "$c" "started (pid" 1; done
# A message that waits in the queue of a busy pi.
echo '{"name":"busy","prompt":"p","worktree_path":"/tmp","created_at":1,"last_activity":1,"state":"Working","id":"busy-id","backend":"pi"}' \
    > "$HOME/queued/.orchestra/sessions/busy/state.json"
tmux new-session -d -s busy "bash -c 'exec -a pi sleep 600'; true"
queued() { sqlite3 -cmd '.timeout 5000' "$HOME/queued/.orchestra/orchestra.db" "$1"; }
queued "insert into outbox (id, session_id, kind, text, state, created_at, tried_at)
    values ('q', 'busy-id', 'reply', 'hello', 'queued', strftime('%s'), strftime('%s'))"
sleep 6 # one more pass
for c in local boxes queued; do check "$c: no restart without a new binary" logged "$c" "re-exec" 0; done
for c in local boxes queued; do
    cp "$BIN" "$HOME/$c/new"
    mv "$HOME/$c/new" "$HOME/$c/orchestra"
done
for c in local boxes queued; do
    check "$c: it restarts on the new binary" within 30 logged "$c" "binary changed; re-exec" 1
    check "$c: and runs" within 15 logged "$c" "started (pid" 2
done
sleep 6
for c in local boxes queued; do
    check "$c: once, as one watcher" [ "$(watchers "$c") $(grep -c re-exec "$HOME/$c/.orchestra/logs/watch.log")" = "1 1" ]
done
check "queued: the message still waits" [ "$(queued "select state from outbox where id='q'")" = queued ]

echo "--- orchestra upgrade leaves work on a Sailbox alone ---"
U="$HOME/upgrade"; mkdir -p "$U/.orchestra" "$U/bin" "$U/.cargo" "$U/orchestra/tui/target/release"
echo 0123456789abcdef0123456789abcdef > "$U/.orchestra/install-id"
echo "SAIL_API_KEY=sk-test" > "$U/.orchestra/env"
# Nothing to pull and nothing to build.
printf '#!/bin/bash\nexit 0\n' | tee "$U/bin/git" > "$U/bin/cargo"; chmod +x "$U/bin/"*
touch "$U/.cargo/env"
python3 -c "
import socket, time
s = socket.socket(); s.bind(('127.0.0.1', 0)); s.listen(50)
print(s.getsockname()[1], flush=True)
time.sleep(600)" > "$HOME/port" &
SILENT=$!
within 10 test -s "$HOME/port"
NEW="$U/orchestra/tui/target/release/orchestra"
cp "$BIN" "$NEW"
tmux new-session -d -s orchestra-watch "HOME='$U' ORCHESTRA_SAIL_API='http://127.0.0.1:$(cat "$HOME/port")' exec '$NEW' watch"
works() { [ -e "$U/.orchestra/locks/upkeep.lock" ] && ! flock -n "$U/.orchestra/locks/upkeep.lock" true; }
check "the watcher works on a Sailbox" within 20 works
pid_of_watch() { tmux list-panes -t =orchestra-watch: -F '#{pane_pid}'; }
path_of_watch() { tr '\0' '\n' < "/proc/$(pid_of_watch)/environ" | grep '^PATH='; }
BEFORE="$(pid_of_watch) $(path_of_watch)"
cp "$BIN" "$NEW.new"; mv "$NEW.new" "$NEW"
HOME="$U" PATH="$U/bin:$PATH" "$NEW" upgrade > "$HOME/upgraded" 2>&1 &
UPGRADE=$!
sleep 5
check "the watcher is left alone while it works" logged upgrade "started (pid" 1
kill "$SILENT"
check "the upgrade ends well once that work has" wait "$UPGRADE"
check "and says so" grep -q "orchestra watch (pid .* runs the new build" "$HOME/upgraded"
check "the watcher switched" within 15 logged upgrade "started (pid" 2
check "as the same process, with the PATH it had" [ "$(pid_of_watch) $(path_of_watch)" = "$BEFORE" ]

echo "--- orchestra upgrade starts a watcher when none runs ---"
tmux kill-session -t =orchestra-watch
check "the upgrade ends well without a watcher" \
    eval 'HOME="$U" PATH="$U/bin:$PATH" "$NEW" upgrade > "$HOME/upgraded" 2>&1'
check "and says when waiting tasks are told" \
    grep -qx "Tasks that waited for this build are told once orchestra watch runs it." "$HOME/upgraded"
check "a watcher runs" within 15 logged upgrade "started (pid" 3
check "from the new build" [ "$(readlink "/proc/$(pid_of_watch)/exe")" = "$NEW" ]

echo "watch_reexec: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
