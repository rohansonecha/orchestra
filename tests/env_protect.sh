#!/bin/bash
# tests/env_protect.sh — a test cannot run orchestra on the real home, and
# `orchestra watch` keeps a copy of ~/.orchestra/env and says when it loses a
# variable. Uses a temporary HOME and a private tmux socket; starts no agent.
set -euo pipefail
TESTS_DIR="$(cd "$(dirname "$0")" && pwd)"
source "$TESTS_DIR/lib/tmux-isolation.sh"
WATCHER=""
trap '[ -z "$WATCHER" ] || kill "$WATCHER" 2>/dev/null || true; orch_test_cleanup' EXIT
BIN="${BIN:-$(cd "$(dirname "$0")/.." && pwd)/tui/target/debug/orchestra}"
export BIN
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }

PASS=0; FAIL=0
check() { # check <name> <got> <want>
    if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "  PASS: $1"
    else FAIL=$((FAIL+1)); echo "  FAIL: $1: got '$2', want '$3'"; fi
}
has() { if grep -qF -- "$1" "$2"; then echo yes; else echo no; fi; }
same_file() { if cmp -s "$1" "$2"; then echo yes; else echo no; fi; }
wait_for() { # wait_for <what> <command...>: at most 30 s
    local what="$1" end=$((SECONDS + 30)); shift
    until "$@" 2>/dev/null; do
        [ "$SECONDS" -lt "$end" ] || { echo "timed out: $what"; cat "$HOME/watch.out" "$LOG" 2>/dev/null || true; exit 1; }
        sleep 0.2
    done
}

# The real home is refused. Only `version` and the guard alone run with the
# real home: neither writes anything, even if the check is broken.
REAL="$(python3 -c 'import os, pwd; print(pwd.getpwuid(os.geteuid()).pw_dir)')"
rc=0; HOME="$REAL" "$BIN" version > "$HOME/out" 2> "$HOME/err" || rc=$?
check "real home: exit status" "$rc" 2
check "real home: no output" "$(cat "$HOME/out")" ""
check "real home: says why" "$(has 'refused: ORCHESTRA_TEST=1' "$HOME/err")" yes
rc=0; HOME="$REAL" PYTHONPATH="$TESTS_DIR/lib" python3 -c 'from guard import require_test_world; require_test_world("x")' > "$HOME/out" 2> "$HOME/err" || rc=$?
check "python guard, real home: exit status" "$rc" 1
check "python guard, real home: says why" "$(has 'needs a temp HOME' "$HOME/err")" yes
for t in session_flow typing word_delete board_copy; do
    rc=0; env -u ORCHESTRA_TMUX_SOCKET python3 "$TESTS_DIR/$t.py" > "$HOME/out" 2> "$HOME/err" || rc=$?
    check "$t.py calls the guard" "$rc $(has 'needs a private tmux server' "$HOME/err")" "1 yes"
done
rc=0; "$BIN" version > "$HOME/out" 2>&1 || rc=$?
check "temp home: runs" "$rc" 0

# A good file is copied.
ENV="$HOME/.orchestra/env"
BAK="$HOME/.orchestra/env.bak"
LOG="$HOME/.orchestra/logs/watch.log"
mkdir -p "$HOME/.orchestra"
printf '%s\n' GH_TOKEN=fake-gh-1 SAIL_API_KEY=fake-sail-1 > "$ENV"
"$BIN" watch > "$HOME/watch.out" 2>&1 & WATCHER=$!
wait_for "env.bak" test -e "$BAK"
check "copy: same bytes" "$(same_file "$BAK" "$ENV")" yes
check "copy: mode" "$(stat -c %a "$BAK" 2>/dev/null || stat -f %Lp "$BAK")" 600

# A lost variable is told, and the copy stays.
cp "$ENV" "$HOME/good"
printf '%s\n' PATH=/x SAIL_API_KEY=dummy-2 > "$ENV"
wait_for "the warning" grep -q "lost GH_TOKEN" "$LOG"
check "loss: the copy stays" "$(same_file "$BAK" "$HOME/good")" yes
check "loss: no values in the logs" \
    "$(cat "$LOG" "$HOME/watch.out" | grep -cE 'fake-gh-1|fake-sail-1|dummy-2' || true)" 0

# The command in the warning restores the file.
restore="$(grep -m1 "lost GH_TOKEN" "$LOG" | sed 's/.*Restore: \(.*\) (removed.*/\1/')"
bash -c "$restore"
check "restore: env is whole again" "$(same_file "$ENV" "$HOME/good")" yes

echo "env_protect: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
