#!/bin/bash
# tests/watch_reexec.sh — `orchestra watch` restarts itself when its binary is
# replaced, also on a machine that has made Sailboxes, where it looks after
# them on every pass.
# Runs on private tmux servers and temp HOMEs (tests/lib/tmux-isolation.sh).
# Takes about 20 seconds.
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
mkdir -p "$HOME/local/.orchestra" "$HOME/boxes/.orchestra"
echo 0123456789abcdef0123456789abcdef > "$HOME/boxes/.orchestra/install-id"
for c in local boxes; do start "$c"; done
for c in local boxes; do check "$c: the watcher runs" within 15 logged "$c" "started (pid" 1; done
sleep 6 # one more pass
for c in local boxes; do check "$c: no restart without a new binary" logged "$c" "re-exec" 0; done
for c in local boxes; do
    cp "$BIN" "$HOME/$c/new"
    mv "$HOME/$c/new" "$HOME/$c/orchestra"
done
for c in local boxes; do
    check "$c: it restarts on the new binary" within 30 logged "$c" "binary changed; re-exec" 1
    check "$c: and runs" within 15 logged "$c" "started (pid" 2
done
sleep 6
for c in local boxes; do
    check "$c: once, as one watcher" [ "$(watchers "$c") $(grep -c re-exec "$HOME/$c/.orchestra/logs/watch.log")" = "1 1" ]
done

echo "watch_reexec: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
