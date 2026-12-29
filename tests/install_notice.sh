#!/bin/bash
# tests/install_notice.sh — a task whose merged PR of orchestra's own
# repository is in the build that runs is told once, by `orchestra watch`,
# which resumes its orchestrator; also when only GitHub knows of the merge. A
# task that waits for a later build is not told, and its orchestrator is not
# stopped for being idle. When the orchestrator cannot be told, the project's is.
# Runs the real binary against a fake Claude Code (tests/lib/fake-claude.py)
# and a fake gh, on a private tmux server and a temp HOME
# (tests/lib/tmux-isolation.sh). Takes about a minute.
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="${BIN:-$DIR/../tui/target/debug/orchestra}"
BIN="$(realpath "$BIN")"
source "$DIR/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
# tmux replaces box characters with `_` outside a UTF-8 locale.
export LC_ALL=C.UTF-8
# This shell may itself be an agent's: the fake sessions must not be taken for it.
unset CLAUDE_CODE_SESSION_ID
# No classifier outside this machine, and nothing listens at Sail's address.
unset SUBQ_API_KEY
export ORCHESTRA_SAIL_API="http://127.0.0.1:9"
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t

STATE="$HOME/.orchestra"
DB="$STATE/orchestra.db"
ENTERED="$HOME/fake-entered"
PRS="https://github.com/o/r/pull"

PASS=0; FAIL=0
check() { # check <name> <command...>
    local name="$1"; shift
    if "$@"; then PASS=$((PASS+1)); echo "  PASS: $name"; return; fi
    FAIL=$((FAIL+1)); echo "  FAIL: $name"
    tail -n 20 "$STATE/logs/watch.log" "$STATE/logs/suspend.log" "$ENTERED" 2>/dev/null || true
}
within() { # within <seconds> <command...>: until it succeeds
    local end=$((SECONDS + $1)); shift
    until "$@"; do [ "$SECONDS" -lt "$end" ] || return 1; sleep 0.5; done
}
sql() { sqlite3 -cmd '.timeout 5000' "$DB" "$1"; }
runs() { tmux has-session -t "=$1" 2>/dev/null; }
told() { # told <PR number> <times>
    [ "$(grep -cF "[orchestra] Installed: $PRS/$1 " "$ENTERED" 2>/dev/null || true)" = "$2" ]
}
row_is() { [ "$(sql "select state from install_waits where task_id='$(task_id "$1")'")" = "$2" ]; }
status_says() { "$BIN" task status --task "$(task_id "$1")" | grep -qF "$2"; }
stopped_idle() { grep -q "session=$1 .*reason=idle" "$STATE/logs/suspend.log" 2>/dev/null; }

# The checkout, with the commit the binary was built from and one after it.
git clone -q "$DIR/.." "$HOME/orchestra"
BUILT="$("$BIN" version | grep -oE '[0-9a-f]{7,40}(-dirty)?' | tail -1)"
BUILT="$(git -C "$HOME/orchestra" rev-parse -q --verify "${BUILT%-dirty}^{commit}")" \
    || { echo "the checkout lacks the commit of BIN ($("$BIN" version)); build it again"; exit 1; }
NEXT="$(git -C "$HOME/orchestra" commit-tree "$BUILT^{tree}" -p "$BUILT" -m next)"
git -C "$HOME/orchestra" worktree add -q -b fix/looped "$HOME/looped" "$BUILT"

mkdir -p "$HOME/bin" "$HOME/proj" "$STATE"
cat > "$HOME/bin/claude" <<SH
#!/bin/bash
[[ "\$*" != *5b5b5b5b* ]] || { echo "cannot start"; exit 1; }
exec -a claude python3 "$DIR/lib/fake-claude.py" "\$@"
SH
cat > "$HOME/bin/gh" <<SH
#!/bin/bash
echo "\$*" >> "\$HOME/gh-args"
case "\$*" in
"pr list --head fix/looped "*)
    echo '[{"url":"$PRS/4","isCrossRepository":false,"mergeCommit":{"oid":"$BUILT"},"mergedAt":"2026-10-01T10:00:00Z"}]' ;;
*) echo "unexpected: \$*" >&2; exit 1 ;;
esac
SH
chmod +x "$HOME/bin/claude" "$HOME/bin/gh"
export PATH="$HOME/bin:$PATH"
printf 'PATH=%q\n' "$PATH" > "$STATE/env"
echo box > "$HOME/fake-mode"
"$BIN" phase list > /dev/null # creates the database

declare -A N=([merged]=1 [later]=2 [closed]=3 [looped]=4 [free]=5 [broken]=6 [boss]=7)
task_id() { echo "${N[$1]}0000000-aaaa-4aaa-8aaa-aaaaaaaaaaaa"; }
# A stopped orchestrator with an old conversation, and its task.
task() { # task <name> <phase> <worktree>
    local id="${N[$1]}1111111-bbbb-4bbb-8bbb-bbbbbbbbbbbb" folder
    [ "$1" != broken ] || id="5b5b5b5b-bbbb-4bbb-8bbb-bbbbbbbbbbbb" # its agent does not start
    folder="$HOME/.claude/projects/$(sed 's#[^A-Za-z0-9-]#-#g' <<<"$3")"
    mkdir -p "$STATE/sessions/$1" "$folder"
    cat > "$STATE/sessions/$1/state.json" <<JSON
{"name":"$1","prompt":"old","worktree_path":"$3","created_at":1,"last_activity":1,"state":"Completed","id":"$id","external_id":"$id","backend":"claude"}
JSON
    cat > "$folder/$id.jsonl" <<JSON
{"type":"user","uuid":"u0","timestamp":"2026-12-01T00:00:00.000Z","sessionId":"$id","cwd":"$3","message":{"role":"user","content":"old"}}
JSON
    touch -d 2026-12-01 "$folder/$id.jsonl"
    sql "insert into tasks (id, project, kind, phase, created_at, updated_at)
             values ('$(task_id "$1")', 'default', 'feature', '$2', 1, 1);
         insert into task_sessions (task_id, session_id, role, created_at)
             values ('$(task_id "$1")', '$id', 'orchestrator', 1);"
}
waits() { # waits <name> <commit>
    sql "insert into install_waits (task_id, url, merge_commit, merged_at, state, at)
         values ('$(task_id "$1")', '$PRS/${N[$1]}', '$2', '2026-10-01T10:00:00Z', 'waiting', 1)"
}
task merged review "$HOME/proj"; waits merged "$BUILT"
task later review "$HOME/proj"; waits later "$NEXT"
task closed done "$HOME/proj"; waits closed "$BUILT"
task looped review "$HOME/looped"
sql "insert into approvals (task_id, point, said, created_at) values ('$(task_id looped)', 'merge', 'ok', 1)"
task free review "$HOME/proj"
# Its notice failed twice before.
task broken review "$HOME/proj"; waits broken "$BUILT"
sql "update install_waits set tries = 2 where task_id = '$(task_id broken)'"
# The project's orchestrator, which has no task.
task boss review "$HOME/proj"
sql "delete from tasks where id = '$(task_id boss)';
     insert into project_leads (project, session_id, repo, created_at)
         values ('default', '71111111-bbbb-4bbb-8bbb-bbbbbbbbbbbb', '$HOME/proj', 1)"
for s in later free; do "$BIN" resume "$s" > /dev/null; done
check "later and free run, merged and looped do not" \
    eval 'runs later && runs free && ! runs merged && ! runs looped'

tmux new-session -d -s orchestra-watch -e "PATH=$PATH" -e "HOME=$HOME" \
    -e ORCHESTRA_TEST_SUSPEND_SECS=10 "exec '$BIN' watch"
STARTED=$SECONDS

echo "--- the build has the PR ---"
check "merged: told" within 40 told 1 1
check "looped: told of the PR that only GitHub knew" within 40 told 4 1
check "looped: GitHub was asked for its branch" grep -q "^pr list --head fix/looped --state merged" "$HOME/gh-args"
check "merged: status says so" status_says merged "is in the build that runs; told"
TOLD=$SECONDS

echo "--- the orchestrator cannot be told ---"
boss_told() { [ "$(grep -cE "^\[orchestra\] .*$PRS/6 is in the orchestra build that now runs, but its orchestrator broken could not be told: " "$ENTERED" || true)" = 1 ]; }
check "broken: the project's orchestrator is told" within 60 boss_told
check "broken: its row says failed" row_is broken failed

echo "--- the build does not have it, or the task is over ---"
check "later: status says what it waits for" status_says later "Install: waits for a build with $PRS/2"
check "closed: its row is closed" within 10 row_is closed closed

echo "--- idle ---"
check "free: stopped" within 60 stopped_idle free
# At least 12 s after the notices, and 45 s after the start.
while [ $((SECONDS - TOLD)) -lt 12 ] || [ $((SECONDS - STARTED)) -lt 45 ]; do sleep 1; done
check "later: still runs" runs later
check "later: still waits" row_is later waiting
check "later: not told" told 2 0
check "closed: not told" told 3 0
check "merged: told once" told 1 1
check "looped: told once" told 4 1
check "broken: the project's orchestrator is told once" boss_told

echo "install_notice: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
