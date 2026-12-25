#!/bin/bash
# tests/promote.sh — a worker becomes a sub-task with its own card, worktree
# and branch, keeps its conversation, and its parent still hears from it.
# Runs the real binary against a fake Claude Code (tests/lib/fake-claude.py)
# on a private tmux socket and a temp HOME. Takes about a minute.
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
cat > "$HOME/bin/claude" <<EOF
#!/bin/bash
[ "\$1" != -p ] || exit 1
exec -a claude python3 "$TESTS/lib/fake-claude.py" "\$@"
EOF
chmod +x "$HOME/bin/claude"
export PATH="$HOME/bin:$PATH"
printf 'PATH=%q\n' "$PATH" > "$HOME/.orchestra/env"
echo '{"default_backend":"claude"}' > "$HOME/.orchestra/config.json"
echo box > "$HOME/fake-mode"
commit() { git -C "$1" -c user.name=t -c user.email=t@t commit -q -m "$2"; }
git -C "$REPO" init -q
echo one > "$REPO/a.txt"
git -C "$REPO" add a.txt
commit "$REPO" first

PASS=0; FAIL=0
check() { # check <name> <got> <want>
    if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "  PASS: $1"
    else FAIL=$((FAIL+1)); echo "  FAIL: $1: got '$2', want '$3'"; fi
}
has() { grep -qF -- "$1" <<<"$2" && echo yes || echo "no: $2"; }
until_true() { # until_true <seconds> <command...>
    local end=$(($(date +%s) + $1)); shift
    until "$@"; do [ "$(date +%s)" -lt "$end" ] || return 1; sleep 0.5; done
}
sql() { sqlite3 -cmd '.timeout 5000' "$DB" "$1"; }
# run_in <dir> <orchestra arguments...>: sets RC and OUT.
run_in() { local dir="$1"; shift; RC=0; OUT="$(cd "$dir" && "$BIN" "$@" 2>&1)" || RC=$?; }
field() { python3 -c 'import json, sys; print(json.load(open(sys.argv[1])).get(sys.argv[2]))' "$HOME/.orchestra/sessions/$1/state.json" "$2"; }
task_of() { sql "select task_id from task_sessions where session_id = '$(field "$1" id)'"; }
role_of() { sql "select role from task_sessions where session_id = '$(field "$1" id)'"; }
tasks() { sql "select count(*) from tasks"; }
transcript() { # transcript <session>: the conversation Claude Code would have
    local id dir; id="$(field "$1" id)"
    dir="$HOME/.claude/projects/$(sed 's#[^A-Za-z0-9-]#-#g' <<<"$(field "$1" worktree_path)")"
    mkdir -p "$dir"
    echo "{\"type\":\"user\",\"uuid\":\"u0\",\"timestamp\":\"2026-12-01T00:00:00.000Z\",\"sessionId\":\"$id\",\"message\":{\"role\":\"user\",\"content\":\"old talk of $1\"}}" > "$dir/$id.jsonl"
}
talk() { cat "$HOME"/.claude/projects/*/"$(field "$1" id)".jsonl; }
heard() { talk "$1" | grep -qF -- "$2"; }
promote() { run_in "$HOME" task worker promote "$@" --task "$PARENT"; }
worker() { # worker [<brief>]: starts another implementer and prints its name
    # --same-card: plain workers on the parent's card
    sleep 1.1 # workers are named after the current second
    run_in "$HOME" task worker start --task "$PARENT" --role implementer --brief "${1:-$BRIEF}" --parallel --same-card
    sed -n 's/^Started implementer \([^ ]*\) .*/\1/p' <<<"$OUT"
}
ready() { [ -e "$HOME/.orchestra/sessions/$1.ready" ]; }
wait_ready() { # wait_ready <session>
    until_true 20 ready "$1" && return
    echo "$1 did not start; its screen:"
    tmux capture-pane -p -t "=$1:" || true
    ls -l --time-style=full-iso "$HOME/.orchestra/sessions"; df "$HOME"
    exit 1
}
refused() { # refused <name> <reason>: the last command failed and made no task
    check "$1: refused" "$([ "$RC" -ne 0 ] && echo yes || echo "no: $OUT")" yes
    check "$1: says why" "$(has "$2" "$OUT")" yes
    check "$1: no task made" "$(tasks)" "$TASKS"
}

run_in "$REPO" spawn --phase implementation --title parent --autopilot "build the thing"
ORCH="$(sed -n 's/^Started .* "parent" (\([^)]*\)).*/\1/p' <<<"$OUT")"
[ -n "$ORCH" ] || { echo "no parent task: $OUT"; exit 1; }
PARENT="$(task_of "$ORCH")"
SHARED="$(field "$ORCH" worktree_path)"
BRIEF="$HOME/.orchestra/tasks/$PARENT/impl-plan.md"
mkdir -p "$(dirname "$BRIEF")"
printf '> status: in_progress; waiting_for: none; round: 1\n\n# the brief\n' > "$BRIEF"
CHAT="$(dirname "$BRIEF")/brief-chat.md"
printf '> status: in_progress; waiting_for: none; round: 1\n\n# the chat\n' > "$CHAT"
W1="$(worker)"; W2="$(worker)"; W3="$(worker)"; W4="$(worker "$CHAT")"; W5="$(worker)"
for s in "$ORCH" "$W1" "$W2" "$W3" "$W4" "$W5"; do transcript "$s"; wait_ready "$s"; done
echo two > "$SHARED/a.txt"
echo new > "$SHARED/new.txt"

echo "--- a worker becomes a sub-task ---"
ID1="$(field "$W1" id)"
promote "$W1" --title chat
check "promote: exit 0" "$RC" 0
check "promote: names the sub-task" "$(has "Promoted $W1 to sub-task \"chat\"" "$OUT")" yes
check "promote: names the phase" "$(has "in $(sql "select label from phases where key = 'implementation'")" "$OUT")" yes
check "promote: names the branch" "$(has "branch worktree-$W1" "$OUT")" yes
check "promote: counts the uncommitted files" "$(has "2 uncommitted file(s) stay" "$OUT")" yes
SUB="$(task_of "$W1")"
check "database: a sub-task of the parent" "$(sql "select parent_id from tasks where id = '$SUB'")" "$PARENT"
check "database: on autopilot too" "$(sql "select mode from task_modes where task_id = '$SUB'")" autopilot
check "database: the worker is its orchestrator" "$(role_of "$W1")" orchestrator
check "database: the other worker stays" "$(role_of "$W2") $(task_of "$W2")" "implementer $PARENT"
NEW="$REPO/.orchestra/worktrees/$W1"
check "session: same id" "$(field "$W1" id)" "$ID1"
check "session: its own worktree" "$(field "$W1" worktree_path)" "$NEW"
check "session: its own branch" "$(field "$W1" branch)" "worktree-$W1"
check "session: runs there" "$(tmux display-message -p -t "=$W1:" '#{pane_current_path}')" "$NEW"
check "worktree: at the parent's commit" "$(git -C "$NEW" rev-parse HEAD)" "$(git -C "$SHARED" rev-parse HEAD)"
check "worktree: clean" "$(git -C "$NEW" status --porcelain)" ""
check "worktree: the parent's edits stay" "$(git -C "$SHARED" status --porcelain | paste -sd,)" " M a.txt,?? new.txt"
check "conversation: one file" "$(ls "$HOME"/.claude/projects/*/"$ID1".jsonl | wc -l)" 1
check "conversation: kept" "$(has "old talk of $W1" "$(talk "$W1")")" yes
check "conversation: told" "$(has "You are now a sub-task with your own card" "$(talk "$W1")")" yes
PLAN="$(cat "$HOME/.orchestra/tasks/$SUB/plan.md")"
for want in "$SHARED" "$NEW" "worktree-$W1" "$BRIEF"; do
    check "plan.md: names $(basename "$want")" "$(has "$want" "$PLAN")" yes
done
check "plan.md: filled in" "$(grep -c '{{' <<<"$PLAN" || true)" 0
STATUS="$("$BIN" task status --task "$PARENT")"
check "parent's status: lists it" "$(has "Sub-tasks" "$STATUS") $(has '"chat"' "$STATUS")" "yes yes"
check "sub-task's status: its goal" "$(has "Goal: chat. Brief: " "$("$BIN" task status --task "$SUB")")" yes
check "sub-task's goal" "$("$BIN" task goal --task "$SUB")" "chat. Brief: $BRIEF"
check "sub-task's status: names the parent" "$(has "Parent:" "$("$BIN" task status --task "$SUB")")" yes

echo "--- refused ---"
TASKS="$(tasks)"
promote "$ORCH"; refused "the orchestrator" "only a worker becomes a sub-task"
promote "$W1"; refused "promoted before" "is not a worker of this task"
promote nobody; refused "an unknown name" "no orchestra session named nobody"
restart() { # restart <session> <mode>
    tmux kill-session -t "=$1"; rm -f "$HOME/.orchestra/sessions/$1.ready"
    echo "$2" > "$HOME/fake-mode"
    "$BIN" resume "$1" > /dev/null
    wait_ready "$1"
}
restart "$W2" menu
at_menu() { tmux capture-pane -p -t "=$W2:" | grep -qF "Yes, I trust this folder"; }
until_true 20 at_menu || true
promote "$W2"; refused "at a prompt" "is stopped at a prompt"
restart "$W2" box

echo "--- the worker's own worktree ---"
promote "$W2" --worktree "$REPO"; refused "the main checkout" "is the main checkout"
MINE="$(dirname "$SHARED")/mine"
git -C "$SHARED" worktree add -q -b mine ../mine
echo mine > "$MINE/mine.txt"
git -C "$MINE" add mine.txt
commit "$MINE" "work of mine"
promote "$W2" --worktree "$MINE"
check "--worktree: exit 0" "$RC" 0
check "--worktree: names its branch" "$(has "branch mine" "$OUT")" yes
check "--worktree: the session is on it" "$(field "$W2" branch) $(field "$W2" worktree_path)" "mine $MINE"
check "--worktree: the commit is there" "$(git -C "$MINE" log -1 --format=%s)" "work of mine"

echo "--- a failure puts everything back ---"
TASKS="$(tasks)"
sql "CREATE TRIGGER no BEFORE INSERT ON tasks BEGIN SELECT RAISE(ABORT, 'no'); END"
promote "$W3"; refused "database error" "task DB write failed"
sql "DROP TRIGGER no"
check "undo: its old folder" "$(field "$W3" worktree_path) $(field "$W3" branch)" "$SHARED None"
check "undo: still a worker" "$(role_of "$W3")" implementer
check "undo: no worktree" "$(git -C "$REPO" worktree list | grep -c "$W3" || true)" 0
check "undo: no branch" "$(git -C "$REPO" branch --list "worktree-$W3")" ""
check "undo: runs again" "$(tmux display-message -p -t "=$W3:" '#{pane_current_path}')" "$SHARED"

runs_in() { tmux display-message -p -t "=$1:" '#{pane_current_path}'; }
git -C "$REPO" branch "worktree-$W3"
promote "$W3"; refused "no worktree" "worktree failed"
check "no worktree: its old folder" "$(field "$W3" worktree_path) $(runs_in "$W3")" "$SHARED $SHARED"
check "no worktree: the branch from before stays" "$(git -C "$REPO" branch --list --format='%(refname:short)' "worktree-$W3")" "worktree-$W3"
git -C "$REPO" branch -q -D "worktree-$W3"
HOOK="$REPO/.git/hooks/post-checkout"
mkdir -p "$(dirname "$HOOK")"
printf '#!/bin/sh\nexit 1\n' > "$HOOK"; chmod +x "$HOOK"
promote "$W3"; refused "a failing hook" "worktree failed"
check "a failing hook: no worktree, no branch" \
    "$(git -C "$REPO" worktree list | grep -c "$W3" || true)$(git -C "$REPO" branch --list "worktree-$W3")" 0
rm "$HOOK"

LOCK="$HOME/.orchestra/locks/switch-$(field "$W3" id).lock"
exec 9> "$LOCK"; flock 9
promote "$W3"; refused "during a switch" "is switching its agent"
exec 9>&-
check "during a switch: still runs" "$(runs_in "$W3")" "$SHARED"

echo "--- a slow promote of a worker that works and gets a message ---"
# Making the worktree takes 3 s. As long as the agent runs, it goes on working.
cat > "$HOOK" <<EOF
#!/bin/bash
touch "$HOME/hook-started"
sleep 3
unset \$(git rev-parse --local-env-vars)
if command tmux -L "$ORCHESTRA_TMUX_SOCKET" has-session -t "=$W5" 2>/dev/null; then
    cd "$SHARED" && git -c user.name=t -c user.email=t@t commit -q --allow-empty -m late
fi
# Another process starts its agent in the old folder, without the lock.
command tmux -L "$ORCHESTRA_TMUX_SOCKET" new-session -d -s "$W5" -c "$SHARED" "sleep 60"
EOF
chmod +x "$HOOK"
# hold_db <seconds>: nobody else can write to the database meanwhile.
hold_db() { python3 -c '
import sqlite3, sys, time
db = sqlite3.connect(sys.argv[1], timeout=5, isolation_level=None)
db.execute("BEGIN IMMEDIATE")
time.sleep(float(sys.argv[2]))
db.execute("ROLLBACK")' "$DB" "$1"; }
git -C "$SHARED" add a.txt
commit "$SHARED" "just before"
(
    until_true 20 test -e "$HOME/hook-started"
    "$BIN" resume "$W5" "hello meanwhile" > "$HOME/sender.out" 2>&1 & sender=$!
    sleep 1
    hold_db 2.7
    wait "$sender" && echo 0 > "$HOME/sender.rc"
) & SENDER=$!
# It also saves its old copy, at the worst moment: when the promote ends that
# agent, just before it resumes the worker.
STATE5="$HOME/.orchestra/sessions/$W5/state.json"
cp "$STATE5" "$HOME/old-state.json"
mkdir "$HOME/wrap"
cat > "$HOME/wrap/tmux" <<EOF
#!/bin/bash
if [[ " \$* " = *" kill-session "* ]] && [ -e "$HOME/hook-started" ] && [ -e "$HOME/old-state.json" ]; then
    mv "$HOME/old-state.json" "$STATE5"
fi
exec "$(type -P tmux)" "\$@"
EOF
chmod +x "$HOME/wrap/tmux"
PATH="$HOME/wrap:$PATH" promote "$W5"
wait "$SENDER" || true
check "race: the old copy was saved" "$([ -e "$HOME/old-state.json" ] || echo yes)" yes
rm "$HOOK"
NEW5="$REPO/.orchestra/worktrees/$W5"
check "race: exit 0" "$RC $([ "$RC" = 0 ] || echo "$OUT")" "0 "
check "race: runs in its own worktree" "$(runs_in "$W5")" "$NEW5"
check "race: saved with it" "$(field "$W5" worktree_path) $(field "$W5" branch)" "$NEW5 worktree-$W5"
check "race: the message arrives" "$(cat "$HOME/sender.rc" 2>/dev/null || cat "$HOME/sender.out") $(heard "$W5" "hello meanwhile" && echo yes)" "0 yes"
check "race: told" "$(heard "$W5" "You are now a sub-task" && echo yes)" yes
check "work: the last commit comes along" "$(git -C "$NEW5" log -1 --format='%H %s')" "$(git -C "$SHARED" log -1 --format='%H %s')"
check "work: the agent was stopped first" "$(git -C "$SHARED" log -1 --format=%s)" "just before"
check "work: its edits are counted" "$(has "1 uncommitted file(s) stay" "$OUT")" yes
check "work: plan.md says to move them" "$(has "First: move your uncommitted edits" "$(cat "$HOME/.orchestra/tasks/$(task_of "$W5")/plan.md")")" yes

echo "--- a worker deleted during its promote stays deleted ---"
GONE="$(dirname "$BRIEF")/brief-gone.md"
printf '> status: in_progress; waiting_for: none; round: 1\n\n# gone\n' > "$GONE"
W6="$(worker "$GONE")"; W7="$(worker "$GONE")"; W8="$(worker "$GONE")"
for s in "$W6" "$W7" "$W8"; do transcript "$s"; wait_ready "$s"; done
# What a delete on the board does to a stopped worker, in its order: first the
# state files, then (with "row") the database row.
cat > "$HOME/delete-worker" <<EOF
#!/bin/bash
rm -rf "$HOME/.orchestra/sessions/\$1" "$HOME/.orchestra/sessions/\$1.ready"
[ "\${3:-}" != row ] || sqlite3 -cmd '.timeout 5000' "$DB" "delete from task_sessions where session_id = '\$2'"
EOF
chmod +x "$HOME/delete-worker"
stays_deleted() { # stays_deleted <name> <session> <its id>: after its promote
    refused "$1" "$2 was deleted"
    check "$1: no session" "$(ls "$HOME/.orchestra/sessions" | grep -c "^$2" || true)" 0
    check "$1: no agent" "$(tmux has-session -t "=$2" 2>/dev/null && echo runs || echo no)" no
    check "$1: no worktree, no branch" \
        "$(git -C "$REPO" worktree list | grep -c "$2" || true)$(git -C "$REPO" branch --list "worktree-$2")" 0
    check "$1: no documents left" "$(ls "$HOME/.orchestra/tasks" | wc -l)" "$DIRS"
    check "$1: the parent's log keeps it" \
        "$(sql "select task_id || ' ' || role from session_log where session_id = '$3'")" "$PARENT implementer"
}
TASKS="$(tasks)"; DIRS="$(ls "$HOME/.orchestra/tasks" | wc -l)"

ID6="$(field "$W6" id)"
printf '#!/bin/bash\n"%s" "%s" "%s" row\n' "$HOME/delete-worker" "$W6" "$ID6" > "$HOOK"; chmod +x "$HOOK"
promote "$W6"; stays_deleted "deleted before the database write" "$W6" "$ID6"

ID7="$(field "$W7" id)"
printf '#!/bin/bash\n"%s" "%s" "%s"\n' "$HOME/delete-worker" "$W7" "$ID7" > "$HOOK"
promote "$W7"; stays_deleted "deleted, its row still there" "$W7" "$ID7"

# After the database write: when the promote ends the agent once more, just
# before it saves and resumes the worker.
ID8="$(field "$W8" id)"
rm -f "$HOME/hook-started"
printf '#!/bin/bash\ntouch "%s"\n' "$HOME/hook-started" > "$HOOK"
cat > "$HOME/wrap/tmux" <<EOF
#!/bin/bash
if [[ " \$* " = *" kill-session "* ]] && [ -e "$HOME/hook-started" ]; then
    "$HOME/delete-worker" "$W8" "$ID8" row
fi
exec "$(type -P tmux)" "\$@"
EOF
PATH="$HOME/wrap:$PATH" promote "$W8"
stays_deleted "deleted after the database write" "$W8" "$ID8"
rm "$HOOK"

echo "--- a rename in a shell during a promote ---"
RENAMING="$(dirname "$BRIEF")/brief-rename.md"
printf '> status: in_progress; waiting_for: none; round: 1\n\n# rename\n' > "$RENAMING"
WR="$(worker "$RENAMING")"; transcript "$WR"; wait_ready "$WR"
cat > "$HOOK" <<EOF
#!/bin/bash
unset \$(git rev-parse --local-env-vars)
"$BIN" rename "$WR" too-early > "$HOME/rename.out" 2>&1
echo \$? > "$HOME/rename.rc"
EOF
chmod +x "$HOOK"
promote "$WR"
rm "$HOOK"
NEWR="$REPO/.orchestra/worktrees/$WR"
check "rename: refused during the promote" "$(cat "$HOME/rename.rc")" 1
check "rename: says why" "$(has "try again in a few seconds" "$(cat "$HOME/rename.out")")" yes
check "rename: the promote ends well" "$RC $([ "$RC" = 0 ] || echo "$OUT")" "0 "
check "rename: no session under the new name" "$([ -e "$HOME/.orchestra/sessions/too-early" ] && echo yes || echo no)" no
check "rename: in its own worktree" "$(field "$WR" worktree_path) $(runs_in "$WR")" "$NEWR $NEWR"
run_in "$HOME" rename "$WR" later-name
check "rename: works after the promote" "$RC $(field later-name worktree_path)" "0 $REPO/.orchestra/worktrees/later-name"

echo "--- the parent hears of it ---"
sed -i '1s/.*/> status: done; waiting_for: orchestrator; round: 1/' "$BRIEF"
REPORT="impl-plan.md is done and waiting for you"
until_true 60 heard "$ORCH" "$REPORT" || true
check "report: entered" "$(has "$REPORT" "$(cat "$HOME/fake-entered")")" yes
check "report: to the parent's orchestrator" "$(heard "$ORCH" "$REPORT" && echo yes)" yes
check "report: not to the sub-task" "$(heard "$W1" "$REPORT" && echo yes || echo no)" no

echo "--- a worker with a brief of its own ---"
promote "$W4"
check "own brief: exit 0" "$RC" 0
check "own brief: plan.md names it" \
    "$(has "$CHAT" "$(cat "$HOME/.orchestra/tasks/$(task_of "$W4")/plan.md")")" yes
sed -i '1s/.*/> status: done; waiting_for: orchestrator; round: 1/' "$CHAT"
REPORT="brief-chat.md is done and waiting for you"
until_true 60 heard "$ORCH" "$REPORT" || true
check "own brief: its status reaches the parent" "$(heard "$ORCH" "$REPORT" && echo yes)" yes
run_in "$HOME" task worker start --task "$PARENT" --role implementer --brief "$CHAT"
check "own brief: the next round goes to the sub-task" "$RC $OUT" "0 Sent the brief to implementer $W4."

echo "--- the parent hears of Done ---"
run_in "$HOME" task move done --task "$SUB"
check "done: exit 0" "$RC" 0
DONE_NOTICE='reached Done. Run orchestra task status'
until_true 60 heard "$ORCH" "$DONE_NOTICE" || true
check "done: the parent is told" "$(talk "$ORCH" | grep -F "$DONE_NOTICE" | grep -cF 'Your sub-task \"chat\"' || true)" 1
[ "$FAIL" -eq 0 ] || tail -20 "$HOME/.orchestra/logs/watch.log" 2>/dev/null || true

echo "promote: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
