#!/bin/bash
# tests/done_resume_race.sh — a message to the chat of a Done task while
# orchestra cleans the task up, or while git still fills the folder it makes
# again (tui/src/folder.rs): the agent always starts in a whole folder, the
# folder is cleaned up again later, and the board never waits. Also a change of
# the model and a move out of Done during the cleanup, and a message while
# another resume starts the agent.
# Runs the real binary against a fake Claude Code (tests/lib/fake-claude.py)
# on a private tmux socket and a temp HOME. Takes about three minutes.
set -euo pipefail
TESTS="$(cd "$(dirname "$0")" && pwd)"
export BIN="${BIN:-$TESTS/../tui/target/debug/orchestra}"
BIN="$(realpath "$BIN")"
source "$TESTS/lib/tmux-isolation.sh"
SERVE=""
cleanup() { [ -z "$SERVE" ] || kill "$SERVE" 2>/dev/null || true; orch_test_cleanup; }
trap cleanup EXIT
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
export LC_ALL=C.UTF-8
unset CLAUDE_CODE_SESSION_ID SUBQ_API_KEY ORCHESTRA_WORK_REPO

DB="$HOME/.orchestra/orchestra.db"
REPO="$HOME/repo"
mkdir -p "$HOME/bin" "$REPO" "$HOME/.orchestra/sessions"
# Each start of an agent notes which files its folder has.
cat > "$HOME/bin/claude" <<EOT2
#!/bin/bash
[ "\$1" != -p ] || exit 1
case " \$* " in *" --resume "*) echo "\$(basename "\$PWD") \$(ls | xargs)" >> "$HOME/started" ;; esac
exec -a claude python3 "$TESTS/lib/fake-claude.py" "\$@"
EOT2
# While $HOME/slow-<name> holds a number of seconds, the command takes that
# long; $HOME/in-<name> says that it began.
slow() { # slow <name>: the lines that wait
    echo "if [ -e '$HOME/slow-$1' ]; then touch '$HOME/in-$1'; sleep \"\$(cat '$HOME/slow-$1')\"; fi"
}
cat > "$HOME/bin/git" <<EOT2
#!/bin/bash
[[ " \$* " != *" fetch "* ]] || { $(slow fetch); }
if [[ " \$* " == *" worktree remove "* ]]; then
    "$(command -v git)" "\$@" || exit
    $(slow remove)
    exit 0
fi
exec "$(command -v git)" "\$@"
EOT2
cat > "$HOME/bin/smudge" <<EOT2
#!/bin/bash
$(slow smudge)
cat
EOT2
chmod +x "$HOME/bin/"*
export PATH="$HOME/bin:$PATH"
printf 'PATH=%q\n' "$PATH" > "$HOME/.orchestra/env"
echo '{"default_backend":"claude"}' > "$HOME/.orchestra/config.json"
echo chat > "$HOME/fake-mode"
git -C "$REPO" init -q
git -C "$REPO" config filter.slow.smudge "$HOME/bin/smudge"
git -C "$REPO" config filter.slow.clean cat
echo '*.slow filter=slow' > "$REPO/.gitattributes"
for f in a.txt b.slow z.txt; do echo one > "$REPO/$f"; done
git -C "$REPO" add .
git -C "$REPO" -c user.name=t -c user.email=t@t commit -q -m first
git init -q --bare "$HOME/origin.git"
git -C "$REPO" remote add origin "$HOME/origin.git"
git -C "$REPO" push -q origin HEAD:main
git -C "$REPO" fetch -q origin
git -C "$REPO" remote set-head origin main
ALL="a.txt b.slow left.txt z.txt"

PASS=0; FAIL=0
check() { # check <name> <got> <want>
    if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "  PASS: $1"
    else FAIL=$((FAIL+1)); echo "  FAIL: $1: got '$2', want '$3'"; fi
}
until_true() { # until_true <seconds> <command...>
    local end=$(($(date +%s) + $1)); shift
    until "$@"; do [ "$(date +%s)" -lt "$end" ] || return 1; sleep 0.2; done
}
yes_if() { "$@" && echo yes || echo no; }
sql() { sqlite3 -cmd '.timeout 5000' "$DB" "$1"; }
field() { python3 -c 'import json, sys; print(json.load(open(sys.argv[1])).get(sys.argv[2]))' "$HOME/.orchestra/sessions/$1/state.json" "$2"; }
ready() { [ -e "$HOME/.orchestra/sessions/$1.ready" ]; }
runs() { tmux has-session -t "=$1" 2>/dev/null; }
gone() { [ ! -e "$1" ]; }
kept() { sql "select kept from cleanups where task_id = '$1'"; }
has_row() { [ -n "$(sql "select task_id from cleanups where task_id = '$1'")" ]; }
api() { local path="$1"; shift; curl -s -m 60 -H "Authorization: Bearer $TOKEN" "$@" "http://127.0.0.1:$PORT/api/v2/chats/$path"; }
say() { api "$(field "$1" id)/messages" -d "{\"text\":\"$2\"}" >/dev/null; } # say <session> <text>
answered() { grep -qsF "You said: $2" "$HOME"/.claude/projects/*/"$(field "$1" id).jsonl"; }
# in_folder <session> <folder>: its agent's folder is there, and is that one.
in_folder() { [ "$(tmux display-message -p -t "=$1:" '#{pane_current_path}')" = "$2" ] && [ -d "$2" ]; }
starts() { grep -c "^$(basename "$1") " "$HOME/started" 2>/dev/null || true; }
slowly() { rm -f "$HOME/in-$1"; echo "$2" > "$HOME/slow-$1"; } # slowly <name> <seconds>
quick() { rm -f "$HOME/slow-$1"; }
new_task() { # new_task <title>: sets ORCH, TASK and WT; its branch is not merged
    local out
    out="$(cd "$REPO" && "$BIN" spawn --phase implementation --title "$1" --autopilot "build it")"
    ORCH="$(sed -n "s/^Started .* \"$1\" (\([^)]*\)).*/\1/p" <<<"$out")"
    [ -n "$ORCH" ] || { echo "no task $1: $out"; exit 1; }
    TASK="$(sql "select task_id from task_sessions where session_id = '$(field "$ORCH" id)'")"
    WT="$(field "$ORCH" worktree_path)"
    until_true 20 ready "$ORCH" || { echo "$ORCH did not start"; exit 1; }
    echo left > "$WT/left.txt"
}
finish() { # finish <task>: Done, and old enough to be cleaned up
    "$BIN" task move done --task "$1" >/dev/null
    sql "update phase_transitions set created_at = created_at - 200 where task_id = '$1'"
}

new_task fetching; ORCH1="$ORCH" TASK1="$TASK" WT1="$WT"
new_task counting; ORCH2="$ORCH" TASK2="$TASK" WT2="$WT"
new_task moved; ORCH4="$ORCH" TASK4="$TASK" WT4="$WT"
new_task leaving; ORCH6="$ORCH" TASK6="$TASK" WT6="$WT"
new_task model; ORCH5="$ORCH" TASK5="$TASK" WT5="$WT"
git -C "$WT5" checkout -q -b mine
git -C "$WT5" add left.txt
git -C "$WT5" -c user.name=t -c user.email=t@t commit -q -m left
new_task filling; ORCH3="$ORCH" TASK3="$TASK" WT3="$WT"
BRIEF="$HOME/.orchestra/tasks/$TASK3/impl-plan.md"
mkdir -p "$(dirname "$BRIEF")"
printf '> status: done; waiting_for: none; round: 1\n\n# the brief\n' > "$BRIEF"
OUT="$("$BIN" task worker start --task "$TASK3" --role implementer --brief "$BRIEF" --parallel --same-card)"
WORKER="$(sed -n 's/^Started implementer \([^ ]*\) .*/\1/p' <<<"$OUT")"
[ -n "$WORKER" ] || { echo "no worker: $OUT"; exit 1; }
until_true 20 ready "$WORKER" || { echo "$WORKER did not start"; exit 1; }
PORT="${PORT:-$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')}"
"$BIN" serve "127.0.0.1:$PORT" > "$HOME/serve.log" 2>&1 &
SERVE=$!
until_true 10 curl -sf -o /dev/null "http://127.0.0.1:$PORT/manifest.json"
TOKEN="$("$BIN" web token)"

echo "--- a message while the cleanup fetches ---"
slowly fetch 10
finish "$TASK1"
check "fetch: the cleanup is at it" "$(yes_if until_true 40 test -e "$HOME/in-fetch")" yes
say "$ORCH1" "during the fetch"
check "fetch: the message is answered" "$(yes_if until_true 50 answered "$ORCH1" "during the fetch")" yes
quick fetch
until_true 30 has_row "$TASK1" || true # the end of the cleanup
check "fetch: the agent runs in its folder" "$(yes_if in_folder "$ORCH1" "$WT1")" yes
check "fetch: the work is there" "$(cd "$WT1" && ls | xargs)" "$ALL"
check "fetch: the row names the folder" "$(kept "$TASK1")" "$WT1: made again for a chat"

echo "--- moved out of Done while the cleanup fetches ---"
slowly fetch 10
finish "$TASK4"
check "moved: the cleanup is at it" "$(yes_if until_true 40 test -e "$HOME/in-fetch")" yes
check "moved: the agent is stopped" "$(yes_if runs "$ORCH4")" no
"$BIN" task move review --task "$TASK4" >/dev/null
quick fetch
check "moved: the orchestrator runs again" "$(yes_if until_true 30 in_folder "$ORCH4" "$WT4")" yes
check "moved: it was started once" "$(starts "$WT4")" 1
left_done() { grep -q "task ${TASK4:0:8} left Done during its cleanup" "$HOME/.orchestra/logs/cleanup.log"; }
check "moved: the cleanup has ended" "$(yes_if until_true 20 left_done)" yes
check "moved: the folder was not made again" "$(field "$ORCH4" folder_note)" None
check "moved: the uncommitted file stays so" "$(git -C "$WT4" status --porcelain)" "?? left.txt"
check "moved: no row" "$(yes_if has_row "$TASK4")" no
until_true 20 ready "$ORCH4" || true
finish "$TASK4"
check "moved: Done again removes the folder" "$(yes_if until_true 60 gone "$WT4")" yes
until_true 10 has_row "$TASK4" || true
check "moved: and writes one row" "$(sql "select count(*) || ':' || max(kept) from cleanups where task_id = '$TASK4'")" "1:"

echo "--- moved on a board that ends before the cleanup does ---"
slowly fetch 20
finish "$TASK6"
check "gone board: the cleanup is at it" "$(yes_if until_true 40 test -e "$HOME/in-fetch")" yes
RC=0
(cd "$REPO" && SESSION="$ORCH6" TITLE=leaving LEAVE=1.5 python3 "$TESTS/board_move_back.py") || RC=$?
check "gone board: the card is moved" "$RC" 0
check "gone board: the orchestrator runs again" "$(yes_if until_true 40 in_folder "$ORCH6" "$WT6")" yes
quick fetch
NOTICE="Rohan moved this task from Done to Review"
check "gone board: it has the notice" "$(yes_if until_true 30 answered "$ORCH6" "[orchestra] $NOTICE")" yes
sleep 5 # a second start or notice would come by now
check "gone board: once" "$(grep -hF "You said: [orchestra] $NOTICE" "$HOME"/.claude/projects/*/"$(field "$ORCH6" id).jsonl" | wc -l)" 1
check "gone board: one agent is started" "$(starts "$WT6")" 1
check "gone board: the folder was not made again" "$(field "$ORCH6" folder_note)" None
check "gone board: the uncommitted file stays so" "$(git -C "$WT6" status --porcelain)" "?? left.txt"
check "gone board: no row" "$(yes_if has_row "$TASK6")" no

echo "--- another model while the cleanup fetches ---"
slowly fetch 10
finish "$TASK5"
check "model: the cleanup is at it" "$(yes_if until_true 40 test -e "$HOME/in-fetch")" yes
api "$(field "$ORCH5" id)/model" -d '{"model":"claude:haiku"}' >/dev/null
until_true 30 has_row "$TASK5" || true
quick fetch
check "model: the agent runs in its folder" "$(yes_if until_true 30 in_folder "$ORCH5" "$WT5")" yes
check "model: on the branch it was on" "$(git -C "$WT5" symbolic-ref --short HEAD)" mine
check "model: with its work" "$(cd "$WT5" && ls | xargs)" "$ALL"
check "model: it is the new one" "$(field "$ORCH5" model)" haiku

echo "--- a message after the folder is removed, before the row ---"
slowly remove 8
finish "$TASK2"
check "removed: the folder is removed" "$(yes_if until_true 40 gone "$WT2")" yes
check "removed: the row is not written yet" "$(yes_if has_row "$TASK2")" no
say "$ORCH2" "before the row"
check "removed: the message is answered" "$(yes_if until_true 50 answered "$ORCH2" "before the row")" yes
quick remove
check "removed: the row names the folder" "$(kept "$TASK2")" "$WT2: made again for a chat"
api "$(field "$ORCH2" id)/stop" -X POST >/dev/null
sql "update cleanups set checked_at = checked_at - 3700 where task_id = '$TASK2'"
check "removed: once stopped, the folder is removed" "$(yes_if until_true 40 gone "$WT2")" yes

echo "--- a message while another resume starts the agent ---"
until_true 10 has_row "$TASK2" || true
BEFORE="$(starts "$WT2")"
started_again() { [ "$(starts "$WT2")" -gt "$BEFORE" ] && ready "$ORCH2"; }
# Shorter than the 6 s that a start of its own is watched for.
slowly smudge 2
api "$(field "$ORCH2" id)/resume" -X POST >/dev/null & RESUME=$!
check "resume: git fills the folder" "$(yes_if until_true 20 test -e "$HOME/in-smudge")" yes
say "$ORCH2" "a quick reply" & SAY=$!
check "resume: the agent is ready" "$(yes_if until_true 30 started_again)" yes
check "resume: the message is there within 3 s" "$(yes_if until_true 3 answered "$ORCH2" "a quick reply")" yes
quick smudge
wait "$RESUME" "$SAY"
until_true 20 answered "$ORCH2" "a quick reply" || true
check "resume: one agent is started" "$(starts "$WT2")" "$((BEFORE + 1))"
check "resume: the message is entered once" "$(grep -cF "a quick reply" "$HOME/fake-entered")" 1

echo "--- two sessions of a folder that git still fills ---"
finish "$TASK3"
until_true 40 has_row "$TASK3" || true
check "filter: the folder is removed" "$(yes_if gone "$WT3")" yes
slowly smudge 8
say "$WORKER" "to the worker"
check "filter: the folder is half made" "$(yes_if until_true 20 test -e "$HOME/in-smudge")" yes
check "filter: a file is missing yet" "$(yes_if test -e "$WT3/b.slow")" no
say "$ORCH3" "to the orchestrator"
check "filter: the worker answers" "$(yes_if until_true 40 answered "$WORKER" "to the worker")" yes
check "filter: the orchestrator answers" "$(yes_if until_true 40 answered "$ORCH3" "to the orchestrator")" yes
quick smudge
check "filter: both started with all files" "$(grep "^$(basename "$WT3") " "$HOME/started")" \
    "$(printf "$(basename "$WT3") $ALL\n%.0s" 1 2)"

echo "--- the board meanwhile ---"
# Its folder goes again, by the same way as above.
api "$(field "$ORCH3" id)/stop" -X POST >/dev/null
api "$(field "$WORKER" id)/stop" -X POST >/dev/null
sql "update cleanups set checked_at = checked_at - 3700 where task_id = '$TASK3'"
check "board: the folder is removed" "$(yes_if until_true 40 gone "$WT3")" yes
until_true 10 has_row "$TASK3" || true
slowly smudge 8
RC=0
(cd "$REPO" && TITLE=filling TOKEN="$TOKEN" URL="http://127.0.0.1:$PORT/api/v2/chats/$(field "$ORCH3" id)/messages" \
    python3 "$TESTS/done_resume_race.py") || RC=$?
check "board: shows keys while git works" "$RC" 0
quick smudge
check "board: the message is answered" "$(yes_if until_true 40 answered "$ORCH3" "from the web")" yes
check "board: one agent more started, with all files" "$(starts "$WT3") $(tail -1 "$HOME/started")" "3 $(basename "$WT3") $ALL"

if [ "$FAIL" -ne 0 ]; then
    for log in watch cleanup resume; do
        echo "$log.log:"; tail -30 "$HOME/.orchestra/logs/$log.log" 2>/dev/null || true
    done
    echo "started:"; cat "$HOME/started"
fi
echo "done_resume_race: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
