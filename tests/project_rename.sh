#!/bin/bash
# tests/project_rename.sh — `orchestra project rename`: the project's
# orchestrator keeps running in the same conversation. Runs the real binary
# against a fake Claude Code (tests/lib/fake-claude.py) on a private tmux
# socket and a temp HOME. Takes about half a minute.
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
SESSIONS="$HOME/.orchestra/sessions"
REPO="$HOME/repo"
mkdir -p "$HOME/bin" "$REPO" "$HOME/.orchestra"
cat > "$HOME/bin/claude" <<EOS
#!/bin/bash
exec -a claude python3 "$TESTS/lib/fake-claude.py" "\$@"
EOS
chmod +x "$HOME/bin/claude"
export PATH="$HOME/bin:$PATH"
printf 'PATH=%q\n' "$PATH" > "$HOME/.orchestra/env"
echo '{"default_backend":"claude"}' > "$HOME/.orchestra/config.json"
echo box > "$HOME/fake-mode"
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
# run <orchestra arguments...>: sets RC and OUT.
run() { RC=0; OUT="$("$BIN" "$@" 2>&1)" || RC=$?; }
run_as() { local id="$1"; shift; RC=0; OUT="$(CLAUDE_CODE_SESSION_ID="$id" "$BIN" "$@" 2>&1)" || RC=$?; }
alive() { tmux has-session -t "=$1" 2>/dev/null && echo yes || echo no; }
exists() { [ -e "$1" ] && echo yes || echo no; }
pane_pid() { tmux display-message -p -t "=$1:" '#{pane_pid}'; }
shows_box() { tmux capture-pane -p -t "=$1:" 2>/dev/null | grep -q '^❯'; }
session() { # session <name> <id> <dir> <title>
    mkdir -p "$SESSIONS/$1"
    cat > "$SESSIONS/$1/state.json" <<EOS
{"name":"$1","title":"$4","prompt":"old","worktree_path":"$3","created_at":1,"last_activity":1,"state":"Completed","id":"$2","external_id":"$2","backend":"claude"}
EOS
}

echo "--- the orchestrator renames its own project ---"
WEB=bbbbbbbb-1111-2222-3333-444444444444
"$BIN" project create web --repo "$REPO" > /dev/null
session lead-web "$WEB" "$REPO" "web orchestrator"
TRANSCRIPT="$HOME/.claude/projects/$(sed 's#[^A-Za-z0-9-]#-#g' <<<"$REPO")/$WEB.jsonl"
mkdir -p "$(dirname "$TRANSCRIPT")"
cat > "$TRANSCRIPT" <<EOF2
{"type":"user","uuid":"u0","timestamp":"2026-12-01T00:00:00.000Z","sessionId":"$WEB","cwd":"$REPO","message":{"role":"user","content":"old"}}
EOF2
sql "insert or replace into project_leads (project, session_id, repo, created_at) values ('web', '$WEB', '$REPO', 1);"
"$BIN" resume lead-web > /dev/null
until_true 20 shows_box lead-web || true
AGENT="$(pane_pid lead-web)"
run_as "$WEB" project rename web "web site"
check "own: exit 0" "$RC" 0
check "own: says so" "$(has "Renamed project web to web site" "$OUT")" yes
check "own: names the tmux session" "$(has "your tmux session is lead-web-site" "$OUT")" yes
check "own: new tmux name" "$(alive lead-web-site)" yes
check "own: old tmux name is gone" "$(alive lead-web)" no
check "own: the same process" "$(pane_pid lead-web-site)" "$AGENT"
check "own: files moved" "$(exists "$SESSIONS/lead-web-site/state.json")" yes
check "own: old files are gone" "$(exists "$SESSIONS/lead-web")" no
check "own: project status" "$(has "lead: lead-web-site" "$("$BIN" project status --project "web site")")" yes
check "own: not typed into its pane" "$(grep -qsF "is now named" "$HOME/fake-entered" && echo typed || echo no)" no

echo "--- Rohan renames it from his shell ---"
run project rename "web site" site
check "shell: exit 0" "$RC" 0
check "shell: told" "$(has "Told its orchestrator (lead-site)" "$OUT")" yes
check "shell: told once" "$(count "Project web site is now named site" "$HOME/fake-entered")" 1

echo "--- the next message goes to the same conversation ---"
run project start --project site "hello again"
check "message: sent" "$(has "Sent to the site orchestrator (lead-site)" "$OUT")" yes
check "message: in the transcript" "$(count "hello again" "$TRANSCRIPT")" 1
check "message: one orchestrator" "$(tmux list-sessions -F '#{session_name}' | grep -c '^lead-')" 1

echo "--- a resume rewrites the system prompt ---"
tmux kill-session -t =lead-site
"$BIN" resume lead-site > /dev/null
until_true 20 shows_box lead-site || true
PROMPT="$(cat "$HOME/.orchestra/prompts/$WEB.md" 2>/dev/null || true)"
check "resume: the new name" "$(grep -qF "project orchestrator of site" <<<"$PROMPT" && echo yes || echo no)" yes

echo "--- into a project that exists ---"
TASK=cccccccc-1111-2222-3333-444444444444
ORCH=dddddddd-1111-2222-3333-444444444444
"$BIN" project create stand-in --repo "$REPO" > /dev/null
session fix-it "$ORCH" "$REPO" "Fix it"
sql "insert into tasks (id, project, kind, phase, created_at, updated_at) values ('$TASK', 'stand-in', 'feature', 'investigate', 1, 1);
     insert into task_sessions (session_id, task_id, role, created_at) values ('$ORCH', '$TASK', 'orchestrator', 1);"
run project rename site stand-in
check "no --merge: exit 2" "$RC" 2
check "no --merge: says why" "$(has "already exists" "$OUT")" yes
check "no --merge: names --merge" "$(has "--merge" "$OUT")" yes
check "no --merge: still runs" "$(alive lead-site)" yes
run project rename site stand-in --merge
check "--merge: exit 0" "$RC" 0
check "--merge: the task stays" "$(sql "select project from tasks where id = '$TASK'")" stand-in
check "--merge: the orchestrator" "$(has "lead: lead-stand-in" "$("$BIN" project status --project stand-in)")" yes
check "--merge: it runs" "$(alive lead-stand-in)" yes
check "--merge: the old project is gone" "$(sql "select count(*) from projects where name = 'site'")" 0

echo "--- refused ---"
run project rename default x
check "default: exit 2" "$RC" 2
check "default: says why" "$(has "cannot be renamed" "$OUT")" yes
run project rename nope x
check "unknown: exit 2" "$RC" 2
check "unknown: says why" "$(has "no project named nope" "$OUT")" yes
run_as "$ORCH" project rename stand-in x
check "a task's session: exit 2" "$RC" 2
check "a task's session: says why" "$(has "only Rohan or a project orchestrator" "$OUT")" yes

LOCK="$HOME/.orchestra/locks/lead-stand-in.lock"
exec 9>>"$LOCK"
flock 9
run project rename stand-in x 9>&-
exec 9>&-
check "while a message is sent: exit 2" "$RC" 2
check "while a message is sent: says why" "$(has "try again in a few seconds" "$OUT")" yes
check "nothing changed" "$(alive lead-stand-in) $(sql "select count(*) from projects where name = 'stand-in'")" "yes 1"

echo "--- during a delivery ---"
# The agent is on a question, so the message waits.
tmux kill-session -t =lead-stand-in
rm -f "$SESSIONS/lead-stand-in.ready"
echo menu > "$HOME/fake-mode"
"$BIN" resume lead-stand-in > /dev/null
asks() { tmux capture-pane -p -t "=$1:" 2>/dev/null | grep -qF "I trust this folder"; }
until_true 20 asks lead-stand-in || true
"$BIN" resume lead-stand-in "hello waiting" > "$HOME/sender.out" 2>&1 &
SENDER=$!
sleep 1
run project rename stand-in shop
check "delivery: exit 2" "$RC" 2
check "delivery: says why" "$(has "try again in a few seconds" "$OUT")" yes
tmux send-keys -t =lead-stand-in: Enter
SENT=0; wait "$SENDER" || SENT=$?
check "delivery: the sender ends well" "$SENT $(cat "$HOME/sender.out")" "0 lead-stand-in is already running."
check "delivery: arrived once" "$(count "hello waiting" "$TRANSCRIPT")" 1
one_agent() { echo "$(grep -lF "$WEB" "$SESSIONS"/*/state.json | wc -l) $(tmux list-sessions -F '#{session_name}' | grep -c '^lead-')"; }
check "delivery: one directory, one agent" "$(one_agent)" "1 1"
run project rename stand-in shop
check "after it: exit 0" "$RC" 0
check "after it: renamed" "$(alive lead-shop)" yes
check "after it: one directory, one agent" "$(one_agent)" "1 1"

echo "--- Enter on a board that still has the old name ---"
echo box > "$HOME/fake-mode"
echo "{\"mode\":\"kanban\",\"project\":\"shop\",\"phase\":\"orchestrate\",\"task\":\"$WEB\"}" > "$HOME/.orchestra/view.json"
# Before the orchestrator is stopped: a new tmux server may show the errors of
# ~/.tmux.conf over its first pane, which then takes the keys. Not with exec:
# tmux wakes a stopped process it started itself.
tmux new-session -d -s board -x 200 -y 50 -c "$HOME" "$BIN; true"
board_shows() { tmux capture-pane -p -t =board: 2>/dev/null | grep -qF "$1"; }
until_true 20 board_shows "lead-shop" || true
tmux kill-session -t =lead-shop
rm -f "$SESSIONS/lead-shop.ready"
until_true 20 board_shows "Enter restarts it" || true
BOARD="$(pgrep -P "$(pane_pid board)" || true)"
kill -STOP "$BOARD"
run project rename shop store
check "board: renamed meanwhile" "$RC" 0
tmux send-keys -t =board: Enter
kill -CONT "$BOARD"
until_true 20 shows_box lead-store || true
check "board: starts it under the new name" "$(alive lead-store)" yes
check "board: not under the old one" "$(alive lead-shop) $(exists "$SESSIONS/lead-shop")" "no no"
check "board: one directory, one agent" "$(one_agent)" "1 1"
tmux kill-session -t =board

echo "project_rename: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
