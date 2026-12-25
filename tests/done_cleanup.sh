#!/bin/bash
# tests/done_cleanup.sh — without a board open, `orchestra watch` stops the
# finished workers of an open task and cleans up a Done task: its agents,
# worktree and merged branch go, uncommitted work stays on its branch. A
# worker at work is waited for first.
# Runs the real binary against a fake Claude Code (tests/lib/fake-claude.py)
# on a private tmux socket and a temp HOME. Takes about three minutes.
set -euo pipefail
TESTS="$(cd "$(dirname "$0")" && pwd)"
BIN="${BIN:-$TESTS/../tui/target/debug/orchestra}"
BIN="$(realpath "$BIN")"
source "$TESTS/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
# tmux replaces box characters with `_` outside a UTF-8 locale.
export LC_ALL=C.UTF-8
# This shell may itself be an agent's: the fake session must not be taken for it.
unset CLAUDE_CODE_SESSION_ID
# No classifier outside this machine, and no repo to fall back to.
unset SUBQ_API_KEY ORCHESTRA_WORK_REPO

DB="$HOME/.orchestra/orchestra.db"
REPO="$HOME/repo"
# sessions/ too: without it the first session's ready marker can be lost, when
# its agent draws before orchestra saves the session.
mkdir -p "$HOME/bin" "$REPO" "$HOME/.orchestra/sessions"
cat > "$HOME/bin/claude" <<EOT
#!/bin/bash
[ "\$1" != -p ] || exit 1
exec -a claude python3 "$TESTS/lib/fake-claude.py" "\$@"
EOT
chmod +x "$HOME/bin/claude"
export PATH="$HOME/bin:$PATH"
printf 'PATH=%q\n' "$PATH" > "$HOME/.orchestra/env"
echo '{"default_backend":"claude"}' > "$HOME/.orchestra/config.json"
echo box > "$HOME/fake-mode"
git -C "$REPO" init -q
echo one > "$REPO/a.txt"
git -C "$REPO" add a.txt
git -C "$REPO" -c user.name=t -c user.email=t@t commit -q -m first
# Merged or not is decided against the remote's main.
git init -q --bare "$HOME/origin.git"
git -C "$REPO" remote add origin "$HOME/origin.git"
git -C "$REPO" push -q origin HEAD:main
git -C "$REPO" fetch -q origin
git -C "$REPO" remote set-head origin main

PASS=0; FAIL=0
check() { # check <name> <got> <want>
    if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "  PASS: $1"
    else FAIL=$((FAIL+1)); echo "  FAIL: $1: got '$2', want '$3'"; fi
}
until_true() { # until_true <seconds> <command...>
    local end=$(($(date +%s) + $1)); shift
    until "$@"; do [ "$(date +%s)" -lt "$end" ] || return 1; sleep 0.5; done
}
sql() { sqlite3 -cmd '.timeout 5000' "$DB" "$1"; }
# run_in <dir> <orchestra arguments...>: sets RC and OUT.
run_in() { local dir="$1"; shift; RC=0; OUT="$(cd "$dir" && "$BIN" "$@" 2>&1)" || RC=$?; }
field() { python3 -c 'import json, sys; print(json.load(open(sys.argv[1])).get(sys.argv[2]))' "$HOME/.orchestra/sessions/$1/state.json" "$2"; }
task_of() { sql "select task_id from task_sessions where session_id = '$(field "$1" id)'"; }
transcript() { # transcript <session>: the conversation Claude Code would have, an hour old
    local id dir; id="$(field "$1" id)"
    dir="$HOME/.claude/projects/$(sed 's#[^A-Za-z0-9-]#-#g' <<<"$(field "$1" worktree_path)")"
    mkdir -p "$dir"
    echo "{\"type\":\"user\",\"uuid\":\"u0\",\"timestamp\":\"2026-12-01T00:00:00.000Z\",\"sessionId\":\"$id\",\"message\":{\"role\":\"user\",\"content\":\"old talk of $1\"}}" > "$dir/$id.jsonl"
    touch -d '1 hour ago' "$dir/$id.jsonl"
}
ready() { [ -e "$HOME/.orchestra/sessions/$1.ready" ]; }
wait_ready() { # wait_ready <session>
    until_true 20 ready "$1" && return
    echo "$1 did not start; its screen:"
    tmux capture-pane -p -t "=$1:" || true
    exit 1
}
runs() { tmux has-session -t "=$1" 2>/dev/null; }
stopped() { ! runs "$1"; }
gone() { [ ! -e "$1" ]; }
yes_if() { "$@" && echo yes || echo no; }
no_branch() { [ -z "$(git -C "$REPO" branch --list "$1")" ]; }
cleaned() { [ -n "$(sql "select task_id from cleanups where task_id = '$1'")" ]; }
new_task() { # new_task <title>: sets ORCH, TASK, WT and BRANCH
    run_in "$REPO" spawn --phase implementation --title "$1" --autopilot "build it"
    ORCH="$(sed -n "s/^Started .* \"$1\" (\([^)]*\)).*/\1/p" <<<"$OUT")"
    [ -n "$ORCH" ] || { echo "no task $1: $OUT"; exit 1; }
    TASK="$(task_of "$ORCH")"
    WT="$(field "$ORCH" worktree_path)"
    BRANCH="$(field "$ORCH" branch)"
    transcript "$ORCH"
}
backdate() { sql "update phase_transitions set created_at = created_at - 200 where task_id = '$1'"; }

echo "--- a finished worker of an open task ---"
new_task one
BRIEF="$HOME/.orchestra/tasks/$TASK/impl-plan.md"
mkdir -p "$(dirname "$BRIEF")"
printf '> status: in_progress; waiting_for: none; round: 1\n\n# the brief\n' > "$BRIEF"
run_in "$HOME" task worker start --task "$TASK" --role implementer --brief "$BRIEF" --parallel --same-card
W="$(sed -n 's/^Started implementer \([^ ]*\) .*/\1/p' <<<"$OUT")"
[ -n "$W" ] || { echo "no worker: $OUT"; exit 1; }
transcript "$W"
wait_ready "$ORCH"; wait_ready "$W"
run_in "$HOME" task move testing --task "$TASK"
check "move to testing: exit 0" "$RC $([ "$RC" = 0 ] || echo "$OUT")" "0 "
check "worker: runs while its brief is open" "$(yes_if runs "$W")" yes
sed -i '1s/.*/> status: done; waiting_for: none; round: 1/' "$BRIEF"
check "worker: stopped once its brief is done" "$(yes_if until_true 40 stopped "$W")" yes
check "worker: the orchestrator still runs" "$(yes_if runs "$ORCH")" yes

echo "--- Done, with uncommitted work ---"
echo left > "$WT/left.txt"
run_in "$HOME" task move done --task "$TASK"
check "move to done: exit 0" "$RC $([ "$RC" = 0 ] || echo "$OUT")" "0 "
sleep 20
check "grace: the worktree stays" "$(yes_if test -d "$WT")" yes
check "grace: the orchestrator still runs" "$(yes_if runs "$ORCH")" yes
backdate "$TASK"
check "done: the worktree is gone" "$(yes_if until_true 40 gone "$WT")" yes
check "done: the orchestrator is stopped" "$(yes_if stopped "$ORCH")" yes
check "done: uncommitted work is on the kept branch" "$(git -C "$REPO" show "$BRANCH:left.txt" 2>&1)" left
ONE="$TASK"

echo "--- Done, while a worker works ---"
new_task busy
wait_ready "$ORCH"
BUSY="$TASK"
BRIEF="$HOME/.orchestra/tasks/$TASK/impl-plan.md"
mkdir -p "$(dirname "$BRIEF")"
printf '> status: in_progress; waiting_for: none; round: 1\n\n# the brief\n' > "$BRIEF"
echo works > "$HOME/fake-mode"
run_in "$HOME" task worker start --task "$TASK" --role implementer --brief "$BRIEF" --parallel --same-card
W="$(sed -n 's/^Started implementer \([^ ]*\) .*/\1/p' <<<"$OUT")"
[ -n "$W" ] || { echo "no worker: $OUT"; exit 1; }
wait_ready "$W"
echo box > "$HOME/fake-mode"
mid_turn() { tmux capture-pane -p -t "=$W:" | grep -q "esc to interrupt"; }
waits_logged() { grep -q "cleanup waits for $W (mid-turn)" "$HOME/.orchestra/logs/cleanup.log"; }
touch "$HOME/fake-work"
check "busy: the worker works" "$(yes_if until_true 10 mid_turn)" yes
echo half > "$WT/half.txt"
run_in "$HOME" task move done --task "$TASK"
check "busy: move to done: exit 0" "$RC $([ "$RC" = 0 ] || echo "$OUT")" "0 "
backdate "$TASK"
check "busy: the log says who is waited for" "$(yes_if until_true 40 waits_logged)" yes
sleep 20 # one more pass
check "busy: the worker still runs" "$(yes_if runs "$W")" yes
check "busy: the worktree stays" "$(yes_if test -d "$WT")" yes
echo whole > "$WT/half.txt"
touch "$HOME/fake-worked"
check "busy: the worktree goes once the worker is idle" "$(yes_if until_true 40 gone "$WT")" yes
check "busy: the worker is stopped" "$(yes_if stopped "$W")" yes
check "busy: its last uncommitted work is on the branch" "$(git -C "$REPO" show "$BRANCH:half.txt" 2>&1)" whole

echo "--- Done, with nothing changed ---"
new_task two
wait_ready "$ORCH"
run_in "$HOME" task move done --task "$TASK"
check "merged: move to done: exit 0" "$RC $([ "$RC" = 0 ] || echo "$OUT")" "0 "
backdate "$TASK"
check "merged: the worktree is gone" "$(yes_if until_true 60 gone "$WT")" yes
check "merged: the branch is deleted" "$(yes_if until_true 10 no_branch "$BRANCH")" yes

# The row is written at the end of a cleanup.
until_true 10 cleaned "$TASK" || true
check "database: one row per task, nothing kept" \
    "$(sql "select task_id || ':' || kept from cleanups" | sort)" "$(printf '%s:\n' "$ONE" "$BUSY" "$TASK" | sort)"
if [ "$FAIL" -ne 0 ]; then
    for log in watch cleanup; do
        echo "$log.log:"; tail -20 "$HOME/.orchestra/logs/$log.log" 2>/dev/null || true
    done
fi

echo "done_cleanup: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
