#!/bin/bash
# tests/repo_and_prompt.sh — a task or worker starts in a git repo or is
# refused, and a session stopped at a prompt shows as waiting for Rohan.
# Runs the real binary against a fake Claude Code (tests/lib/fake-claude.py)
# on a private tmux socket and a temp HOME. Takes about two minutes.
set -euo pipefail
TESTS="$(cd "$(dirname "$0")" && pwd)"
BIN="${BIN:-$TESTS/../tui/target/debug/orchestra}"
BIN="$(realpath "$BIN")"
source "$TESTS/lib/tmux-isolation.sh"
SERVE=""; WATCH=""
cleanup() {
    [ -z "$SERVE" ] || kill "$SERVE" 2>/dev/null || true
    [ -z "$WATCH" ] || kill "$WATCH" 2>/dev/null || true
    orch_test_cleanup
}
trap cleanup EXIT
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
# tmux replaces box characters with `_` outside a UTF-8 locale.
export LC_ALL=C.UTF-8
# This shell may itself be an agent's: the fake session must not be taken for it.
unset CLAUDE_CODE_SESSION_ID
# No classifier outside this machine, and no repo to fall back to.
unset SUBQ_API_KEY ORCHESTRA_WORK_REPO
# Codex threads are looked up in the temp HOME.
unset CODEX_HOME

DB="$HOME/.orchestra/orchestra.db"
REPO="$HOME/repo"
mkdir -p "$HOME/bin" "$REPO" "$HOME/.orchestra"
# `claude -p` stands in for the classifier: it sends "first job" to a project
# without a repo and "second job" to one with, each once its file exists.
cat > "$HOME/bin/claude" <<EOF
#!/bin/bash
if [ "\$1" = -p ]; then
    case "\${!#}" in
        "You classify"*"first job"*) go=first; project=bare ;;
        "You classify"*"second job"*) go=second; project=web ;;
        *) exit 1 ;;
    esac
    until [ -e "\$HOME/go-\$go" ]; do sleep 0.1; done
    pick() { printf '"%s":{"choice":"%s","confidence":1}' "\$1" "\$2"; }
    echo "{\"structured_output\":{\"answers\":{\$(pick kind feature),\$(pick phase plan),\$(pick project \$project)}}}"
    exit
fi
exec -a claude python3 "$TESTS/lib/fake-claude.py" "\$@"
EOF
chmod +x "$HOME/bin/claude"
export PATH="$HOME/bin:$PATH"
printf 'PATH=%q\n' "$PATH" > "$HOME/.orchestra/env"
echo '{"default_backend":"claude"}' > "$HOME/.orchestra/config.json"
echo menu > "$HOME/fake-mode"
git -C "$REPO" init -q
git -C "$REPO" -c user.name=t -c user.email=t@t commit -q --allow-empty -m x

PASS=0; FAIL=0
check() { # check <name> <got> <want>
    if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "  PASS: $1"
    else FAIL=$((FAIL+1)); echo "  FAIL: $1: got '$2', want '$3'"; fi
}
has() { grep -qF -- "$1" <<<"$2" && echo yes || echo "no: $2"; }
count() { grep -cF -- "$1" "$2" 2>/dev/null || true; }
until_true() { # until_true <seconds> <command...>
    local end=$(($(date +%s) + $1)); shift
    until "$@"; do [ "$(date +%s)" -lt "$end" ] || return 1; sleep 0.5; done
}
sql() { sqlite3 -cmd '.timeout 5000' "$DB" "$1"; }
# run_in <dir> <orchestra arguments...>: sets RC and OUT.
run_in() { local dir="$1"; shift; RC=0; OUT="$(cd "$dir" && "$BIN" "$@" 2>&1)" || RC=$?; }
# Each prompt differs, so a session can be told apart by it.
N=0
spawn_in() { local dir="$1"; shift; N=$((N+1)); run_in "$dir" spawn --from lead-default --title t "$@" "number$N"; }
# The session orchestra said it started, its task, and one of its fields.
started() { sed -n 's/^Started .* "t" (\([^)]*\)).*/\1/p' <<<"$OUT"; }
field() { python3 -c 'import json, sys; print(json.load(open(sys.argv[1])).get(sys.argv[2]))' "$HOME/.orchestra/sessions/$1/state.json" "$2"; }
task_of() { sql "select task_id from task_sessions where session_id = '$(field "$1" id)'"; }
session() { # session <name> <id> <dir>
    mkdir -p "$HOME/.orchestra/sessions/$1"
    cat > "$HOME/.orchestra/sessions/$1/state.json" <<EOF
{"name":"$1","prompt":"old","worktree_path":"$3","created_at":1,"last_activity":1,"state":"Completed","id":"$2","external_id":"$2","backend":"claude"}
EOF
}

LEAD=aaaaaaaa-1111-2222-3333-444444444444
session lead-default "$LEAD" "$HOME"
"$BIN" project create web > /dev/null
sql "insert or replace into project_leads (project, session_id, repo, created_at) values ('default', '$LEAD', '$HOME', 1);"

echo "--- a task needs a repo ---"
spawn_in "$HOME" --project web
check "no repo: exit 2" "$RC" 2
check "no repo: says why" "$(has "no git repository for this task" "$OUT")" yes
check "no repo: names --no-repo" "$(has "--no-repo" "$OUT")" yes
check "no repo: no task" "$(sql "select count(*) from tasks")" 0
check "no repo: no tmux session" "$(tmux list-sessions 2>/dev/null | wc -l)" 0

spawn_in "$HOME" --project web --repo "$HOME"
check "--repo outside a repo: exit 2" "$RC" 2
check "--repo outside a repo: says why" "$(has "is not inside a git repository" "$OUT")" yes

# 2026-12-21: started for another project, from inside that project's repo.
spawn_in "$REPO" --project web
check "started inside the repo: exit 0" "$RC" 0
check "started inside the repo: has a branch" "$(has "branch worktree-" "$OUT")" yes
ASKER="$(started)"; TASK="$(task_of "$ASKER")"
check "the session is named after --title, not the prompt" "${ASKER%-*}" t
case "$(field "$ASKER" worktree_path)" in "$REPO/.orchestra/worktrees/"*) in=yes ;; *) in=no ;; esac
check "started inside the repo: runs in a worktree" "$in" yes

run_in "$HOME" project repo "$REPO" --project web
spawn_in "$HOME" --project web
check "the project's repo: exit 0" "$RC" 0
check "the project's repo: has a branch" "$(has "branch worktree-" "$OUT")" yes

# On autopilot, so only the missing repo can keep the card in Plan below.
spawn_in "$HOME" --project default --no-repo --autopilot
check "--no-repo: exit 0" "$RC" 0
check "--no-repo: says where it runs" "$(has "no worktree, runs in $HOME" "$OUT")" yes
PLAIN="$(started)"; PLAIN_TASK="$(task_of "$PLAIN")"

echo "--- a worker needs a repo ---"
echo "do it" > "$HOME/brief.md"
RC=0; OUT="$(CLAUDE_CODE_SESSION_ID="$(field "$PLAIN" id)" "$BIN" task worker start \
    --task "$PLAIN_TASK" --role implementer --brief "$HOME/brief.md" 2>&1)" || RC=$?
check "worker: exit 2" "$RC" 2
check "worker: says why" "$(has "not in a git repository" "$OUT")" yes
check "worker: the card stays" "$(sql "select phase from tasks where id = '$PLAIN_TASK'")" plan

echo "--- a session at a prompt waits for Rohan ---"
ASK="is stopped at a prompt: Trust this folder?"
status_asks() { STATUS="$("$BIN" project status --project web)"; grep -F "$ASKER" <<<"$STATUS" | grep -qF "$ASK"; }
until_true 20 status_asks || true
check "project status: names the session and the prompt" \
    "$(has "$ASK" "$(grep -F "$ASKER" <<<"$STATUS" || true)")" yes
check "project status: waits for rohan" "$(has " rohan " "$(grep "^${TASK:0:13}" <<<"$STATUS")")" yes
check "task status: needs Rohan" \
    "$(has "needs Rohan: Trust this folder?" "$("$BIN" task status --task "$TASK")")" yes

WEB=bbbbbbbb-1111-2222-3333-444444444444
session lead-web "$WEB" "$REPO"
TRANSCRIPT="$HOME/.claude/projects/$(sed 's#[^A-Za-z0-9-]#-#g' <<<"$REPO")/$WEB.jsonl"
mkdir -p "$(dirname "$TRANSCRIPT")"
cat > "$TRANSCRIPT" <<EOF
{"type":"user","uuid":"u0","timestamp":"2026-12-01T00:00:00.000Z","sessionId":"$WEB","cwd":"$REPO","message":{"role":"user","content":"old"}}
EOF
sql "insert or replace into project_leads (project, session_id, repo, created_at) values ('web', '$WEB', '$REPO', 1);"
"$BIN" resume lead-web > /dev/null
LEAD_ASK="orchestrator lead-web is stopped at a prompt: Trust this folder?"
lead_asks() { LEAD_STATUS="$("$BIN" project status --project web)"; grep -qF "$LEAD_ASK" <<<"$LEAD_STATUS"; }
until_true 20 lead_asks || true
check "project status: names the project's orchestrator" "$(has "$LEAD_ASK" "$LEAD_STATUS")" yes

PORT="$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')"
"$BIN" serve "127.0.0.1:$PORT" > "$HOME/serve.log" 2>&1 &
SERVE=$!
until_true 10 curl -sf -o /dev/null "http://127.0.0.1:$PORT/manifest.json"
board() { curl -s -m 20 -H "Authorization: Bearer $("$BIN" web token)" "http://127.0.0.1:$PORT/api/board"; }
board_asks() { BOARD="$(board)"; grep -qF "orchestrator asks: Trust this folder?" <<<"$BOARD"; }
until_true 20 board_asks || true
check "phone board: names the prompt" "$(has "orchestrator asks: Trust this folder?" "$BOARD")" yes
phone_lead() { board | python3 -c '
import json, sys
print([l["asks"] for l in json.load(sys.stdin)["leads"] if l["project"] == "web"])'; }
phone_lead_asks() { PHONE_LEAD="$(phone_lead)"; grep -qF "orchestrator asks: Trust this folder?" <<<"$PHONE_LEAD"; }
until_true 20 phone_lead_asks || true
check "phone board: the project's orchestrator too" "$(has "orchestrator asks: Trust this folder?" "$PHONE_LEAD")" yes
kill "$SERVE"; wait "$SERVE" 2>/dev/null || true; SERVE=""

echo "--- the project's orchestrator is told once ---"
# The commands above started a watcher: end it and free its lease.
tmux kill-session -t =orchestra-watch 2>/dev/null || true
sql "delete from watcher_lease;"
tmux kill-session -t =lead-web; rm -f "$HOME/.orchestra/sessions/lead-web.ready"
echo box > "$HOME/fake-mode"
"$BIN" resume lead-web > /dev/null
PROMPT="$(grep -F "$ASKER" <<<"$STATUS" | sed -n 's/.*is stopped at a prompt: //p')"
ASKING="$HOME/.orchestra/tasks/$TASK/asking-$ASKER"
mkdir -p "$(dirname "$ASKING")"
# The fake's whole menu, without its cursor.
MENU="Accessing workspace: /tmp/x No, exit Yes, I trust this folder enter to confirm · esc to cancel"
printf '%s 0\n%s\n%s\n' "$(($(date +%s) - 200))" "$PROMPT" "$MENU" > "$ASKING"
"$BIN" watch > "$HOME/watch.out" 2>&1 &
WATCH=$!
TOLD="has been stopped at a prompt for 2 minutes"
told() { grep -qsF "$TOLD" "$HOME/fake-entered"; }
until_true 18 told || true
# Two more ticks of the watcher: it must not tell again.
sleep 11
kill "$WATCH"; wait "$WATCH" 2>/dev/null || true; WATCH=""
check "told once" "$(count "$TOLD" "$HOME/fake-entered")" 1
check "the notice names the session" "$(has "$ASKER" "$(grep -F "$TOLD" "$HOME/fake-entered" || true)")" yes
check "recorded as told" "$(head -1 "$ASKING" | cut -d' ' -f2)" 1

echo "--- a turn that ended in an API error ---"
FAILING="orchestrator lead-web is failing: API Error: 400 too long"
web_status() { "$BIN" project status --project web; }
lead_fails() { web_status | grep -qF "$FAILING"; }
lead_is_fine() { ! lead_fails; }
echo '{"type":"assistant","uuid":"e1","isSidechain":false,"isApiErrorMessage":true,"message":{"role":"assistant","model":"<synthetic>","content":[{"type":"text","text":"API Error: 400 too long"}]}}' >> "$TRANSCRIPT"
until_true 20 lead_fails || true
check "project status: names the error" "$(has "$FAILING" "$(web_status)")" yes
echo '{"type":"user","uuid":"u9","isSidechain":false,"message":{"role":"user","content":"again"}}' >> "$TRANSCRIPT"
until_true 20 lead_is_fine || true
check "project status: a newer prompt ends it" "$(lead_is_fine && echo yes || web_status)" yes

echo "--- a refused prompt stays in the board's input ---"
"$BIN" project create bare > /dev/null
"$BIN" project repo "$REPO" --project default > /dev/null
echo '{"mode":"kanban","phase":"plan"}' > "$HOME/.orchestra/view.json"
board() { tmux capture-pane -p -t =board:; }
board_shows() { board 2>/dev/null | grep -qF -- "$1"; }
board_types() { tmux send-keys -t =board: -l "$1"; sleep 0.5; tmux send-keys -t =board: Enter; sleep 0.5; }
tasks_are() { [ "$(sql "select count(*) from tasks where project = '$1'")" = "$2" ]; }
tmux new-session -d -s board -x 200 -y 50 -c "$HOME" "exec $BIN"
until_true 20 board_shows "Tell an orchestrator" || true
board_types "/task first job"
board_types "/task second job"
touch "$HOME/go-first"
until_true 10 board_shows "❯ /task first job" || true
check "refused: back in the input" "$(board_shows "❯ /task first job" && echo yes || board)" yes
touch "$HOME/go-second"
until_true 15 tasks_are web 3 || true
sleep 1
check "refused, then another task starts: started" "$(tasks_are web 3 && echo yes || board)" yes
check "refused, then another task starts: still in the input" "$(board_shows "❯ /task first job" && echo yes || board)" yes
tmux send-keys -t =board: Escape; sleep 1
board_types "/task plan third job"
until_true 15 tasks_are default 2 || true
sleep 1
check "started from the input: cleared" "$(tasks_are default 2 && ! board_shows "/task plan third job" && echo yes || board)" yes
tmux kill-session -t =board

echo "--- a model for a whole task ---"
"$BIN" phase set implementation model claude:haiku > /dev/null
spawn_in "$REPO" --project web --model claude:opus
check "task model: exit 0" "$RC" 0
MODEL_ORCH="$(started)"; MODEL_TASK="$(task_of "$MODEL_ORCH")"
check "task model: the orchestrator uses it" "$(field "$MODEL_ORCH" model)" opus
# worker_model <arguments...>: the model of the implementer it starts.
worker_model() {
    run_in "$HOME" task worker start --task "$MODEL_TASK" --role implementer --brief "$HOME/brief.md" "$@"
    local name; name="$(sed -n 's/^Started implementer \([^ ]*\) .*/\1/p' <<<"$OUT")"
    if [ -n "$name" ]; then field "$name" model; else echo "not started: $OUT"; fi
}
check "task model: a worker uses it" "$(worker_model)" opus
sleep 1.1
run_in "$HOME" task worker start --task "$MODEL_TASK" --role tester --brief "$HOME/brief.md"
WORKER="$(sed -n 's/^Started tester \([^ ]*\) .*/\1/p' <<<"$OUT")"
worker_path() { # the first folder on the PATH of a child of the worker's pane
    local pane pid
    pane="$(tmux display-message -p -t "=$WORKER:" '#{pane_pid}')" || return 0
    for pid in $(pgrep -P "$pane"); do
        tr '\0' '\n' < "/proc/$pid/environ" 2>/dev/null | sed -n 's/^PATH=\([^:]*\):.*/\1/p'
    done
}
has_launcher() { worker_path | grep -qxF -- "$REPO/.orchestra/bin"; }
until_true 20 has_launcher || true
check "a worker's PATH starts with orchestra's cargo" "$(has_launcher && echo yes || echo "no: $(worker_path) $OUT")" yes
check "worker --model wins" "$(worker_model --parallel --model claude:sonnet)" sonnet
"$BIN" task model none --task "$MODEL_TASK" > /dev/null
check "no task model: the phase's" "$(worker_model --parallel)" haiku
"$BIN" project model implementation claude:sonnet --project web > /dev/null
check "the project's own model wins over the phase's" "$(worker_model --parallel)" sonnet
"$BIN" project model implementation none --project web > /dev/null
check "no project model: the phase's again" "$(worker_model --parallel)" haiku
"$BIN" project model plan claude:haiku --project web > /dev/null
spawn_in "$REPO" --project web
check "a task of the project uses its model" "$(field "$(started)" model)" haiku
spawn_in "$REPO" --project default
check "a task of another project: exit 0" "$RC" 0
check "a task of another project does not" "$(field "$(started)" model)" None
"$BIN" project model plan none --project web > /dev/null
TASKS="$(sql "select count(*) from tasks")"
spawn_in "$REPO" --project web --model gpt:x
check "unknown model: exit 2" "$RC" 2
check "unknown model: says so" "$(has "unknown model gpt:x" "$OUT")" yes
check "unknown model: no task" "$(sql "select count(*) from tasks")" "$TASKS"
"$BIN" phase set implementation model none > /dev/null

echo "--- workers in parallel ---"
DOCS="$HOME/.orchestra/tasks/$MODEL_TASK"
CHAT="$DOCS/brief-chat.md"; STATE="$DOCS/brief-state.md"
mkdir -p "$DOCS"
for f in "$CHAT" "$STATE"; do
    printf '> status: in_progress; waiting_for: none; round: 1\n\nDo it.\n' > "$f"
done
start_worker() { run_in "$HOME" task worker start --task "$MODEL_TASK" --role implementer "$@"; }
started_worker() { sed -n 's/^Started implementer \([^ ]*\) .*/\1/p' <<<"$OUT"; }
# The fake adds to the transcript of its session, which must exist.
transcript() {
    local dir; dir="$HOME/.claude/projects/$(sed 's#[^A-Za-z0-9-]#-#g' <<<"$(field "$1" worktree_path)")"
    mkdir -p "$dir"; touch "$dir/$(field "$1" id).jsonl"
}
transcript "$MODEL_ORCH"
title_of() { if [ -n "$1" ]; then field "$1" title; else echo "not started: $OUT"; fi; }
start_worker --parallel --brief "$CHAT"
CHAT_WORKER="$(started_worker)"
check "parallel: named after its brief" "$(title_of "$CHAT_WORKER")" "t · brief-chat"
transcript "$CHAT_WORKER"
check "parallel: says that it has its own card" "$(has "It has its own card: sub-task \"t · brief-chat\"" "$OUT")" yes
CHAT_TASK="$(task_of "$CHAT_WORKER")"
role_of() { sql "select role from task_sessions where session_id = '$(field "$1" id)'"; }
check "parallel: a sub-task of the task" "$(sql "select parent_id from tasks where id = '$CHAT_TASK'")" "$MODEL_TASK"
check "parallel: its orchestrator" "$(role_of "$CHAT_WORKER")" orchestrator
check "parallel: its own branch" "$(field "$CHAT_WORKER" branch)" "worktree-$CHAT_WORKER"
check "parallel: its own worktree" "$(field "$CHAT_WORKER" worktree_path)" "$REPO/.orchestra/worktrees/$CHAT_WORKER"
CHAT_PLAN="$HOME/.orchestra/tasks/$CHAT_TASK/plan.md"
check "parallel: its plan.md names the brief" "$(has "$CHAT" "$(cat "$CHAT_PLAN" || true)")" yes
check "parallel: its first prompt names the plan.md" "$(has "$CHAT_PLAN" "$(field "$CHAT_WORKER" prompt)")" yes
# It sees a later commit of the orchestrator only once it merges it.
ORCH_DIR="$(field "$MODEL_ORCH" worktree_path)"; CHAT_DIR="$(field "$CHAT_WORKER" worktree_path)"
commit_file() { # commit_file <dir> <file>
    touch "$1/$2"; git -C "$1" add "$2"
    git -C "$1" -c user.name=t -c user.email=t@t commit -q -m "$2"
}
commit_file "$ORCH_DIR" later.txt
there() { [ -e "$1" ] && echo yes || echo no; }
check "parallel: does not follow the task's folder" "$(there "$CHAT_DIR/later.txt")" no
MERGE="$(sed -n 's/.*`\(git merge .*HEAD)"\)`.*/\1/p' "$CHAT_PLAN")"
(cd "$CHAT_DIR" && bash -c "${MERGE:-false}") || true
check "parallel: the command in its plan.md gets the commit" "$(there "$CHAT_DIR/later.txt")" yes
start_worker --parallel --same-card --brief "$STATE" --title State
SAME="$(started_worker)"
check "parallel: named by --title" "$(title_of "$SAME")" "t · State"
check "--same-card: on the task's card" "$(task_of "$SAME") $(role_of "$SAME")" "$MODEL_TASK implementer"
check "--same-card: in the task's folder" "$(field "$SAME" worktree_path)" "$(field "$MODEL_ORCH" worktree_path)"
spawn_in "$REPO" --project web
FIRST_TASK="$(task_of "$(started)")"
run_in "$HOME" task worker start --task "$FIRST_TASK" --role implementer --parallel --brief "$HOME/brief.md"
FIRST="$(started_worker)"
check "--parallel, first of its role: on the task's card" "$(task_of "$FIRST") $(role_of "$FIRST")" "$FIRST_TASK implementer"
LINE="$("$BIN" task status --task "$MODEL_TASK" | grep -F brief-chat.md || true)"
check "task status: the brief's state" "$(has "in_progress, waiting for none, round 1" "$LINE")" yes
check "task status: the brief's worker" "$(has "$CHAT_WORKER" "$LINE")" yes
start_worker --brief "$CHAT"
check "a brief goes back to its worker" "$(has "Sent the brief to implementer $CHAT_WORKER" "$OUT")" yes
sed -i '1s/.*/> status: done; waiting_for: orchestrator; round: 1/' "$CHAT"
until_true 60 grep -qsF "brief-chat.md is done and waiting for you" "$HOME/fake-entered" || true
check "a brief that is done: the orchestrator is told" \
    "$(has "brief-chat.md is done and waiting for you" "$(cat "$HOME/fake-entered")")" yes
sed -i '1s/.*/> status: ready; waiting_for: implementer; round: 2/' "$CHAT"
touch -d '2 minutes ago' "$CHAT"
WATCH_LOG="$HOME/.orchestra/logs/watch.log"
NOTICE="brief-chat.md Notice to $CHAT_WORKER (implementer)"
until_true 60 grep -qsF "$NOTICE" "$WATCH_LOG" || true
check "a brief that is ready: its own worker is told" "$(has "$NOTICE" "$(cat "$WATCH_LOG")")" yes
MERGE_FIRST="First get the parent's last commit"
until_true 60 grep -qsF "$MERGE_FIRST" "$HOME/fake-entered" || true
check "a brief that is ready: its own worker is told to update" "$(has "$MERGE_FIRST" "$(cat "$HOME/fake-entered")")" yes
# A stuck brief that is deleted: nothing waits any more.
GONE="$DOCS/brief-gone.md"
sql "insert into worker_briefs (task_id, path, role, session_id) values ('$MODEL_TASK', '$GONE', 'implementer', 'gone');
     insert into doc_waits (task_id, doc, line, role, state, at) values ('$MODEL_TASK', '$GONE', 'x', 'implementer', 'stuck', 1);"
gone_waits() { sql "select count(*) from doc_waits where doc = '$GONE'"; }
gone_cleared() { [ "$(gone_waits)" = 0 ]; }
until_true 15 gone_cleared || true
check "a deleted brief is no longer stuck" "$(gone_waits)" 0
# Past Implementation, only the worker whose own brief is done is stopped.
STATE_WORKER="$(sql "select session_id from worker_briefs where path = '$STATE'")"
STATE_WORKER="$(basename "$(dirname "$(grep -lF "$STATE_WORKER" "$HOME"/.orchestra/sessions/*/state.json)")")"
printf '> status: done; waiting_for: none; round: 1\n' > "$DOCS/impl-plan.md"
sed -i '1s/.*/> status: in_progress; waiting_for: none; round: 2/' "$CHAT"
sed -i '1s/.*/> status: done; waiting_for: none; round: 1/' "$STATE"
runs() { tmux has-session -t "=$1" 2>/dev/null && echo yes || echo no; }
check "before the move: both workers run" "$(runs "$CHAT_WORKER") $(runs "$STATE_WORKER")" "yes yes"
run_in "$HOME" task move testing --task "$MODEL_TASK"
check "the card moves to testing" "$(sql "select phase from tasks where id = '$MODEL_TASK'")" testing
check "a worker with an unfinished brief keeps running" "$(runs "$CHAT_WORKER")" yes
check "a worker with a finished brief is stopped" "$(runs "$STATE_WORKER")" no
# Two workers with their own card, each with a commit that only its branch has.
# The worktree of the second is gone, as after the clean-up in Done.
KEPT="$DOCS/brief-kept.md"; LOST="$DOCS/brief-lost.md"
extra() { # extra <brief>: starts and stops a worker with its own card
    printf '> status: in_progress; waiting_for: none; round: 1\n' > "$1"
    start_worker --parallel --brief "$1"
    EXTRA="$(started_worker)"
    [ -n "$EXTRA" ] || { echo "no extra worker: $OUT"; exit 1; }
    transcript "$EXTRA"
    commit_file "$(field "$EXTRA" worktree_path)" "$(basename "$1" .md).txt"
    tmux kill-session -t "=$EXTRA"
}
extra "$KEPT"; KEPT_WORKER="$EXTRA"
extra "$LOST"; LOST_WORKER="$EXTRA"
git -C "$REPO" worktree remove --force "$(field "$LOST_WORKER" worktree_path)"
sql "update tasks set phase = 'done' where id = '$(task_of "$LOST_WORKER")'"
# A stopped worker whose agent exits each time it is resumed.
mv "$HOME/bin/claude" "$HOME/bin/claude.good"
printf '#!/bin/bash\necho "claude: being updated" >&2\nexit 1\n' > "$HOME/bin/claude"
chmod +x "$HOME/bin/claude"
# All three at once: a failed resume is slow.
(start_worker --brief "$KEPT"; echo "$OUT" > "$HOME/kept.out") & KEPT_PID=$!
(start_worker --brief "$LOST"; echo "$OUT" > "$HOME/lost.out") & LOST_PID=$!
start_worker --brief "$STATE"
wait "$KEPT_PID" "$LOST_PID"
mv "$HOME/bin/claude.good" "$HOME/bin/claude"
NEW_WORKER="$(started_worker)"
check "cannot be resumed: another agent starts" \
    "$([ -n "$NEW_WORKER" ] && [ "$NEW_WORKER" != "$STATE_WORKER" ] && echo yes || echo "$OUT")" yes
check "cannot be resumed: says what is lost" \
    "$(has "a new agent without the conversation of $STATE_WORKER" "$OUT")" yes
check "cannot be resumed: says why" "$(has "claude: being updated" "$OUT")" yes
check "cannot be resumed: the old one is saved as stopped" "$(field "$STATE_WORKER" state)" Completed
replaced() { # replaced <case> <old worker> <its file>: the new one has its own card and the commit
    local new; new="$(started_worker)"
    [ -n "$new" ] || { check "$1: another agent starts" "$OUT" yes; return; }
    check "$1: a sub-task of the task" "$(sql "select parent_id from tasks where id = '$(task_of "$new")'")" "$MODEL_TASK"
    check "$1: its own branch" "$(field "$new" branch)" "worktree-$new"
    check "$1: has the old worker's commit" "$(there "$(field "$new" worktree_path)/$3")" yes
    check "$1: says where it starts" "$(has "It starts at the last commit of $2." "$OUT")" yes
}
OUT="$(cat "$HOME/kept.out")"
replaced "replaced, worktree there" "$KEPT_WORKER" brief-kept.txt
check "replaced, worktree there: how to close the old card" \
    "$(has "The card of $KEPT_WORKER stays, with its branch worktree-$KEPT_WORKER; close it" "$OUT")" yes
OUT="$(cat "$HOME/lost.out")"
replaced "replaced, worktree gone" "$LOST_WORKER" brief-lost.txt
check "replaced, worktree gone: the old card is in Done already" \
    "$(has "The card of $LOST_WORKER stays, with its branch worktree-$LOST_WORKER." "$OUT")" yes
# A new session whose first start fails is started again with its prompt,
# until the agent has recorded a conversation. The prompt is longer than a
# tmux command can be, and is kept in a file until then.
LONG="$(head -c 100000 /dev/zero | tr '\0' x)"
PROMPT_FILES="$HOME/.orchestra/sessions/*/prompt-*"
prompt_files() { { ls $PROMPT_FILES 2>/dev/null || true; } | wc -l; }
# Sessions above whose fake agent recorded no transcript keep their file.
BEFORE="$(prompt_files)"
mv "$HOME/bin/claude" "$HOME/bin/claude.good"
for agent in claude codex pi; do
    printf '#!/bin/bash\necho "%s: being updated" >&2\nexit 1\n' "$agent" > "$HOME/bin/$agent"
    chmod +x "$HOME/bin/$agent"
    run_in "$REPO" spawn --from lead-default --title t --project web --model "$agent" "unstarted-$agent $LONG"
    check "$agent: a 100 KB prompt starts" "$RC${OUT##Started*}" 0
    NAME="$(started)"; STARTS="$HOME/starts-$agent"
    pane_has() { tmux capture-pane -p -t "=$NAME:" | grep -qF "$1"; }
    until_true 20 pane_has "exited right after starting" || true
    check "$agent, first start fails: the pane says so" \
        "$(pane_has "exited right after starting" && echo yes || echo "no: $OUT")" yes
    ID="$(field "$NAME" id)"
    check "$agent: its prompt is in a file" "$(prompt_files)" "$((BEFORE + 1))"
    check "$agent: only this user can read the file" \
        "$(stat -c %a "$HOME/.orchestra/sessions/$NAME/prompt-$ID" 2>&1 || true)" 600
    # The retry has to find the file after a rename.
    run_in "$HOME" rename "$NAME" "renamed-$agent"
    check "$agent: renamed" "$RC" 0
    NAME="renamed-$agent"
    # From now on it works, notes how it was started, and ends on Enter.
    cat > "$HOME/bin/$agent" <<EOF
#!/bin/bash
case "\$1" in agents) echo "[]"; exit ;; -p) exit 1 ;; esac
case "\$*" in *unstarted-$agent*) printf %s "\${!#}" > "\$HOME/prompt-$agent" ;; esac
case "\$*" in *unstarted-$agent*|*"--resume $ID"*) echo "\$*" >> "$STARTS" ;; esac
printf '%s\n' "fake $agent" "? for shortcuts" "0%/200k"
read -r _
EOF
    tmux send-keys -t "=$NAME:" Enter
    until_true 20 test -s "$STARTS" || true
    check "$agent, first start fails: started again with its prompt" "$(count "unstarted-$agent" "$STARTS")" 1
    check "$agent: the whole prompt arrived" \
        "$([ "$(head -1 "$HOME/prompt-$agent")" = "unstarted-$agent $LONG" ] && echo yes || echo no)" yes
    check "$agent, no transcript yet: the prompt file stays" "$(prompt_files)" "$((BEFORE + 1))"
    case "$agent" in
        claude) transcript "$NAME" ;;
        pi) mkdir -p "$HOME/.orchestra/pi-sessions/$ID"; touch "$HOME/.orchestra/pi-sessions/$ID/t.jsonl" ;;
        codex)
            mkdir -p "$HOME/.codex/sessions/2026/12/25"
            printf '{"type":"session_meta","payload":{"id":"t","cwd":"%s","timestamp":"%s","source":"cli"}}\n' \
                "$(field "$NAME" worktree_path)" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
                > "$HOME/.codex/sessions/2026/12/25/rollout-t.jsonl" ;;
    esac
    prompt_file_gone() { [ "$(prompt_files)" = "$BEFORE" ]; }
    until_true 30 prompt_file_gone || true
    check "$agent, with a transcript: the prompt file is deleted" "$(prompt_files)" "$BEFORE"
    if [ "$agent" = claude ]; then
        resumed() { tmux send-keys -t "=$NAME:" Enter; grep -qs -e --resume "$STARTS"; }
        until_true 30 resumed || true
        check "claude, with a transcript: resumed" "$(grep -qs -e --resume "$STARTS" && echo yes || echo no)" yes
        check "claude, with a transcript: the prompt is not sent again" "$(count "unstarted-claude" "$STARTS")" 1
    fi
    tmux kill-session -t "=$NAME"
done
mv "$HOME/bin/claude.good" "$HOME/bin/claude"
rm "$HOME/bin/codex" "$HOME/bin/pi"
# The footer that `orchestra spawn` adds takes this one over the limit.
run_in "$REPO" spawn --from lead-default --title t --project web --model claude \
    "$(head -c 131050 /dev/zero | tr '\0' x)"
check "a prompt over 128 KB: exit 2" "$RC" 2
check "a prompt over 128 KB: says why" "$(has "at most 128 KB" "$OUT")" yes
# A tmux that cannot start a session.
mkdir -p "$HOME/shim"
cat > "$HOME/shim/tmux" <<EOF
#!/bin/bash
for a in "\$@"; do [ "\$a" != new-session ] || exit 1; done
exec "$(type -P tmux)" "\$@"
EOF
chmod +x "$HOME/shim/tmux"
rows() { sql "select (select count(*) from session_log), (select count(*) from task_sessions)"; }
ROWS="$(rows)"
prompts() { ls "$HOME/.orchestra/prompts" | wc -l; }
PROMPTS="$(prompts)"; BEFORE="$(prompt_files)"
# How many tasks, task folders, worktrees and branches there are.
made() { echo "$(sql "select count(*) from tasks") $(ls "$HOME/.orchestra/tasks" | wc -l) $(git -C "$REPO" worktree list | wc -l) $(git -C "$REPO" branch | wc -l)"; }
MADE="$(made)"
RC=0; OUT="$(PATH="$HOME/shim:$PATH" "$BIN" task worker start --task "$MODEL_TASK" \
    --role implementer --parallel --brief "$STATE" 2>&1)" || RC=$?
check "failed start: non-zero exit" "$([ "$RC" -ne 0 ] && echo yes || echo no)" yes
check "failed start: says so" "$(has "spawn failed" "$OUT")" yes
check "failed start: no rows left" "$(rows)" "$ROWS"
check "failed start: no prompt file left" "$(prompts)" "$PROMPTS"
check "failed start: no first prompt left" "$(prompt_files)" "$BEFORE"
check "failed start: no task, folder, worktree or branch left" "$(made)" "$MADE"
STATUS="$("$BIN" task status --task "$MODEL_TASK")"
check "failed start: not in task status" "$(grep -qF deleted <<<"$STATUS" && echo "$STATUS" || echo no)" no
[ "$FAIL" -eq 0 ] || tail -20 "$HOME/.orchestra/logs/watch.log" 2>/dev/null || true

echo "repo_and_prompt: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
