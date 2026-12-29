#!/bin/bash
# tests/remote.sh — an agent on a Sailbox, from start to end, without Sail:
# tests/lib/fake_sail.py makes a "box" out of Linux namespaces and runs
# tests/lib/fake_claude.py in it. Everything of orchestra is real.
# Linux only; needs root, sudo without a password, or user namespaces.
#   bash tests/remote.sh              every part, three at the same time
#   bash tests/remote.sh life lost    only these
#   bash tests/remote.sh --list       the names of the parts
set -euo pipefail
PARTS="done reopened web life promote promote2 promote_pi card unlinked aside heads pair ignored quiet link lost upgrade calls waking busy fetch undone tries cleaned unfilled branch" # the longest first
[ "${1:-}" != --list ] || { echo "$PARTS"; exit 0; }
TESTS="$(cd "$(dirname "$0")" && pwd)"
BIN="${BIN:-$TESTS/../tui/target/debug/orchestra}"
BIN="$(realpath "$BIN")"

if [ $# -ne 1 ]; then
    # Each part has its own HOME, tmux server and Sail.
    out="$(mktemp -d)"; trap 'rm -rf "$out"' EXIT
    cp "$BIN" "$out/orchestra"; BIN="$out/orchestra" # as tests/e2e.sh does
    [ $# -gt 0 ] || set -- $PARTS
    pids=""
    for p in "$@"; do
        # Three at a time: other tests run next to this one.
        [ "$(jobs -rp | wc -l)" -lt 3 ] || wait -n || true
        BIN="$BIN" timeout -k 60 180 bash "$0" "$p" > "$out/$p" 2>&1 & pids="$pids $!"
    done
    bad=0
    for p in $pids; do wait "$p" || bad=1; done
    for p in "$@"; do cat "$out/$p"; done
    exit $bad
fi

source "$TESTS/lib/tmux-isolation.sh"
export LC_ALL=C.UTF-8
unset CLAUDE_CODE_SESSION_ID SUBQ_API_KEY SAIL_API_KEY SAILBOX_ID GH_TOKEN GITHUB_TOKEN CLAUDE_CODE_OAUTH_TOKEN
SAIL_PID=""
cleanup() {
    local code=$?
    # `set -e` says nothing about the command that ended the script.
    [ $code = 0 ] || [ "${FAIL:-1}" != 0 ] || echo "  FAIL: ended with $code at: $BASH_COMMAND"
    # Its boxes first: they hold mounts under HOME.
    if [ -n "$SAIL_PID" ]; then
        kill "$SAIL_PID" 2>/dev/null || true
        until_true 30 sh -c "! kill -0 $SAIL_PID 2>/dev/null" || { echo "the fake Sail does not stop"; kill -9 "$SAIL_PID" || true; }
        wait "$SAIL_PID" 2>/dev/null || true
    fi
    orch_test_cleanup
    rm -rf "$BOXES"
}
stuck() { # the time of `timeout` is up: say where it was
    local i; echo "  FAIL: this part took too long; it was at"
    for i in 0 1 2 3 4 5; do caller $i || break; done
    ps -eo pid,ppid,etimes,stat,args | grep -F -e "$HOME" -e "$ORCHESTRA_TMUX_SOCKET" | grep -v "grep -F" | cut -c1-200
    [ -z "$SAIL_PID" ] || { kill -USR1 "$SAIL_PID" && sleep 1; tail -n 60 "$HOME/sail.err"; }
    tail -n 20 "$HOME/.orchestra/logs/remote.log"
    trouble
    exit 1
}
BOXES="$(mktemp -d)"
trap cleanup EXIT
trap stuck TERM
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }

# --- the main machine ---
O="$HOME/.orchestra"; DB="$O/orchestra.db"
mkdir -p "$O" "$HOME/bin" "$HOME/.claude"
# None of these may show up anywhere.
KEY=sk-test-XYZZYsailkey; CLAUDE_TOKEN=sk-ant-oat01-XYZZYclaude; GITHUB=ghp_XYZZYgithub
cat > "$O/env" <<EOF
SAIL_API_KEY=$KEY
GH_TOKEN=$GITHUB
PATH=$HOME/bin:$PATH
EOF
echo "{\"claudeAiOauth\":{\"accessToken\":\"$CLAUDE_TOKEN\",\"refreshToken\":\"XYZZYrefresh\",\"expiresAt\":99999999999999}}" > "$HOME/.claude/.credentials.json"
echo '{"theme":"dark","oauthAccount":{"emailAddress":"XYZZYmail"}}' > "$HOME/.claude.json"
printf '#!/bin/bash\n[ "$1" = agents ] && echo "[]"; exit 0\n' > "$HOME/bin/claude"
cat > "$HOME/bin/pi" <<'EOF'
#!/bin/bash
case "$*" in *--list-models*) printf 'provider model\nsail zai-org/GLM-5.3\n' ;; *) echo 0.1.0 ;; esac
EOF
chmod +x "$HOME/bin/claude" "$HOME/bin/pi"
export PATH="$HOME/bin:$PATH"
export ORCHESTRA_TEST_SLEEP_SECS=3
git config --global user.name Tester
git config --global user.email tester@example.com
git config --global init.defaultBranch main
REPO="$HOME/proj"
git init -q "$REPO"
( cd "$REPO"; echo one > file; echo ignored > .gitignore; git add .; git commit -qm first
  git remote add origin git@github.com:acme/proj.git; git update-ref refs/remotes/origin/main HEAD
  git symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/main )

# In a session of its own: `timeout` ends the whole group of this script.
FAKE_SAIL_KEY=$KEY setsid python3 "$TESTS/lib/fake_sail.py" "$BOXES" "$TESTS/lib/fake_claude.py" > "$HOME/sail.port" 2> "$HOME/sail.err" &
SAIL_PID=$!
for _ in $(seq 100); do [ ! -s "$HOME/sail.port" ] || break; sleep 0.1; done
[ -s "$HOME/sail.port" ] || { cat "$HOME/sail.err"; exit 1; }
export ORCHESTRA_SAIL_API="http://127.0.0.1:$(cat "$HOME/sail.port")"

# --- helpers ---
PASS=0; FAIL=0
check() { # check <name> <got> <want>
    if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "  PASS: $1"
    else FAIL=$((FAIL+1)); echo "  FAIL: $1: got '$2', want '$3'"; trouble; [ -z "${STOP:-}" ] || exit 1; fi
}
ok() { local name="$1"; shift; if "$@"; then check "$name" yes yes; else check "$name" no yes; fi; }
trouble() {
    tmux capture-pane -p -t "=$S:" 2>/dev/null | grep -v '^\s*$' | tail -15 || true
    echo "  --- last send: $(tail -2 "$HOME/sent" 2>/dev/null)"
    echo "  --- link: $(link_state)"
    echo "  --- outbox"; sql "select kind, state, error, tried_at, substr(text, 1, 60) from outbox"; tail -4 "$O/logs/watch.log" 2>/dev/null || true
    echo "  --- remote.log"; tail -15 "$O/logs/remote.log" 2>/dev/null || true
    echo "  --- sail"; tail -5 "$HOME/sail.err"; sail log | tail -8
}
link_state() { # what the link says of itself
    printf '{"cmd":"status"}\n' | python3 -c "
import os, socket, sys
os.chdir('$O/remote/$ID') # a socket's whole path may be too long
s = socket.socket(socket.AF_UNIX); s.settimeout(3); s.connect('link.sock')
s.sendall(sys.stdin.buffer.read()); print(s.makefile().readline().strip())" 2>&1 | tail -1
}
saving() { link_state | grep -q '"job":"Save"'; }
until_true() { # until_true <seconds> <command...>
    local end=$(($(date +%s) + $1)); shift
    until "$@"; do [ "$(date +%s)" -lt "$end" ] || return 1; sleep 0.2; done
}
sail() { # sail <python on the state s>
    curl -s "$ORCHESTRA_SAIL_API/_test/state" | python3 -c "
import json, sys
s = json.load(sys.stdin)
log = '\n'.join(s['log'])
print($1)"
}
sail_do() { curl -s -X POST -d "${2:-}" "$ORCHESTRA_SAIL_API/_test/$1" > /dev/null; }
box() { sail "s['boxes']['$1']['${2:-status}']"; }
in_box() { # in_box <path>: that file as the box of S has it
    local there; there="$(box "$(last_box)" dir)/home/${1#"$HOME/"}"
    cat "$there" 2>/dev/null || sudo -n cat "$there"
}
same_log() { cmp -s "$LOG" <(in_box "$LOG"); } # byte by byte
is() { [ "$(box "$1")" = "$2" ]; }
sql() { sqlite3 -cmd '.timeout 5000' "$DB" "$1"; }
state() { sql "select state from remote_boxes where session_id='$ID' order by rowid desc limit 1"; }
row_ended() { [ "$(sql "select ended_at > 0 from remote_boxes where box_id='$1'")" = 1 ]; }
filled() { [ "$(sql "select ready_at > 0 from remote_boxes where session_id='$ID' and ended_at = 0")" = 1 ]; }
S=""
start() { # start <prompt> [options]: sets S (session), ID, WT, T (task), LOG
    local prompt="$1"; shift
    spawn_remote "$prompt" "$@" > "$HOME/started" || { cat "$HOME/started"; return 1; }
    use "$(sed -n 's/^Started [a-z-]* "[^"]*" (\([^)]*\)).*/\1/p' "$HOME/started")"
}
spawn_remote() { # spawn_remote <prompt> [options]
    local prompt="$1"; shift
    ( cd "$REPO" && "$BIN" spawn --remote --model claude:haiku --title "${TITLE:-Job}" "$@" "$prompt" ) 2>&1
}
use() { # use <session>: sets what `start` sets
    S="$1"
    ID="$(field id)"; WT="$(field worktree_path)"
    T="$(sql "select task_id from task_sessions where session_id='$ID'")"
    LOG="$HOME/.claude/projects/$(sed 's#[^A-Za-z0-9]#-#g' <<<"$WT")/$ID.jsonl"
}
field() { python3 -c "import json,sys; print(json.load(open('$O/sessions/$S/state.json')).get('$1'))"; }
send() { timeout 40 "$BIN" send "$S" "$1" > "$HOME/sent" 2>&1; }
says() { grep -qF -- "$1" "$LOG" 2>/dev/null; } # in the transcript here
answers() { until_true "${2:-20}" says "$1"; }
lose() { sail_do "lose/$1"; "$BIN" remote wake "$S" > /dev/null || true; } # one that sleeps is only missed when it is needed
calls() { sail "len(s['calls'])"; }
refused() { [ "$(sail "log.count('refused: $1')")" -gt 0 ]; }
retry_now() { tmux send-keys -t "=$S:" Enter; } # the link waits 30 s after an error
serve() { # sets URL, TOKEN and SERVE_PID
    TOKEN="$(python3 -c 'import secrets; print(secrets.token_hex(32))')"
    ( umask 077; echo "$TOKEN" > "$O/web-token" )
    local port; port="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
    URL="http://127.0.0.1:$port"
    "$BIN" serve "127.0.0.1:$port" > "$HOME/serve" 2>&1 & SERVE_PID=$!
    until_true 10 curl -s -o /dev/null "$URL/" || cat "$HOME/serve"
}
api() { # api <path under /api/v2> [curl options]: the answer, and its code on a last line
    local path="$1"; shift
    curl -s -m 60 -w '\n%{http_code}' -H "Authorization: Bearer $TOKEN" "$@" "$URL/api/v2/$path"
}
code() { api "$@" | tail -1; }
asleep() { is "$1" sleeping && [ "$(state)" = sleeping ]; }

# --- parts ---
test_life() {
    echo "--- start, message, sleep, wake, the work comes back ---"
    echo "hidden" > "$REPO/untracked-in-main"
    start "first words"
    ok "it says where it runs" grep -q ' · on a Sailbox$' "$HOME/started"
    ok "the prompt is answered, and the transcript is here" answers "[1] you said: first words" 40
    ok "a message is taken" send "hello there"
    ok "and answered" answers "[2] you said: hello there"
    send "run: echo new > new.txt && git add new.txt && git commit -qm 'from the box' && echo more >> file && echo loose > loose.txt; echo x > ignored; git status --short"
    ok "the agent works in the same directory" answers "?? loose.txt"
    # The files come a moment before the branch moves to their commit.
    ok "a commit reaches the worktree" until_true 20 sh -c "git -C '$WT' log -1 --format=%s | grep -qx 'from the box'"
    ok "with its file" test -f "$WT/new.txt"
    ok "an uncommitted change too" grep -q more "$WT/file"
    ok "and an untracked file" test -f "$WT/loose.txt"
    ok "but no ignored one" test ! -e "$WT/ignored"
    # Only a message that found the box awake counts: a slow machine lets it sleep in between.
    local n was wrong="" awake=0
    for n in 1 2 3 4 5 6; do
        was="$(box sb_1 wakes)"
        echo "awake $n" > "$WT/while-awake.txt"
        send "run: cat while-awake.txt"
        answers "exit 0: awake $n" || wrong="$wrong $n"
        [ "$(box sb_1 wakes)" != "$was" ] || awake=$((awake + 1))
        [ "$awake" -lt 3 ] || break
    done
    check "a message brings what changed here" "$wrong" ""
    ok "also to a box that is awake" test "$awake" -gt 0
    ok "it falls asleep" until_true 25 asleep sb_1
    local wakes; wakes="$(box sb_1 wakes)"
    for _ in 1 2 3 4 5; do "$BIN" task status --task "$T" > "$HOME/status"; tmux resize-window -t "=$S:" -x 130 -y 45; sleep 1; done
    check "looking does not wake it" "$(box sb_1 wakes)" "$wakes"
    echo "from here" > "$WT/here.txt"
    ok "a message wakes it" send "run: cat here.txt; echo asleep no more"
    ok "with what changed here meanwhile" answers "from here\\nasleep no more"
    send ask
    until_true 15 sh -c "command tmux -L $ORCHESTRA_TMUX_SOCKET capture-pane -p -t '=$S:' | grep -q 'Tea or coffee'" || true
    ok "it sleeps on a question too" until_true 25 asleep sb_1
    tmux send-keys -t "=$S:" 2
    ok "an answer typed in the pane wakes it" answers "chose coffee"
    no_secrets
}

test_calls() {
    echo "--- orchestra in the box, and the task's documents ---"
    # More than an argument with the script around it can hold.
    start "begin $(python3 -c "print('it\\'s long ' * 11800)") the end"
    ok "a prompt of 127 KB starts an agent" answers "[1] you said: begin it's long" 40
    ok "and is whole" says "long  the end"
    check "with no copy of it left here" "$(find "$O/sessions" -name 'prompt-*')" ""
    check "or in the box" "$(find "$BOXES/sb_1/home" -name 'start-*.sh')" ""
    send "run: orchestra task status"
    ok "orchestra task status works in the box" answers "Job"
    ok "and says where it runs" says " · Sailbox running"
    send "run: orchestra project notify 'word from the box'"
    ok "orchestra project notify reaches the main machine" answers "The default project has no orchestrator"
    send "run: orchestra spawn 'another one'"
    ok "orchestra spawn is refused" until_true 20 grep -qE '\[4\] exit [1-9]' "$LOG"
    check "and started nothing" "$(sql 'select count(*) from tasks')" 1
    send "run: orchestra task status --task some-other-task"
    ok "another task is refused" until_true 20 grep -qE '\[5\] exit [1-9]' "$LOG"
    local docs="$O/tasks/$T"
    send "run: echo 'from the box' > ~/.orchestra/tasks/$T/there.md"
    ok "a document written in the box appears here" until_true 20 grep -qs "from the box" "$docs/there.md"
    mkdir -p "$docs"
    echo "from the main machine" > "$docs/here.md"
    send "run: cat ~/.orchestra/tasks/$T/here.md"
    ok "and the other way round" answers "[7] exit 0: from the main machine"
    ln -s /etc/passwd "$docs/link.md"
    send "run: ls ~/.orchestra/tasks/$T; ls -a ~/.orchestra; env"
    ok "it sees its documents" answers "there.md"
    ok "but no link out of them" sh -c "! grep -F '[8]' '$LOG' | grep -q link.md"
    send "run: echo '{}' | orchestra ask-hook $ID 2>&1; echo \"hook \$?\""
    ok "the hook for questions runs in the box and says nothing" answers "[9] exit 0: hook 0"
    send "run: orchestra task feedback add --kind none --said \"\$(printf 'a%.0s' \$(seq 3000))\" --proposal x"
    answers "Recorded feedback" || true
    check "a long text comes whole" "$(sql "select max(length(said)) from feedback")" 3000
    no_secrets
}

test_link() {
    echo "--- the link ends and comes back ---"
    start "begin"
    answers "[1] you said: begin" 40 || true
    send "work 6"
    sleep 1
    tmux kill-session -t "=$S"
    sleep 1
    ( cd "$REPO" && "$BIN" resume "$S" "after the break" ) > "$HOME/resumed" 2>&1 || cat "$HOME/resumed"
    ok "work went on without the pane" answers "[2] worked" 30
    ok "a message sent on resume is answered once" answers "[3] you said: after the break" 30
    ok "by the same agent" sh -c "! tmux -L $ORCHESTRA_TMUX_SOCKET capture-pane -p -S - -t '=$S:' | grep -q 'resumed after'"
    sail_do cut/sb_1
    ok "a message after the tunnel broke is taken" send "still there?"
    ok "and answered once" answers "[4] you said: still there?" 30
    # Ended while the box sleeps, too.
    ok "it falls asleep" until_true 25 asleep sb_1
    ok "and wakes" send "good morning"
    ok "to answer" answers "[5] you said: good morning"
    check "no message came twice" "$(grep -c '"type": "user"' "$LOG")" 5
    check "in one box" "$(sail "len(s['boxes'])")" 1
}

test_unlinked() {
    echo "--- the pane ends without a stop: the box sleeps all the same ---"
    start "begin"
    answers "[1] you said: begin" 40 || true
    send "run: (sleep 5; echo late > late.txt) > /dev/null 2>&1 &"
    send "work 8"
    sleep 1
    tmux kill-session -t "=$S"
    sleep 5
    check "not while its agent works" "$(box sb_1)" running
    ok "it sleeps when the agent waits" until_true 40 asleep sb_1
    ok "and its work is here" test -f "$WT/late.txt"
    local wakes; wakes="$(box sb_1 wakes)"
    sleep 6
    check "nothing wakes it" "$(box sb_1 wakes)" "$wakes"
    ( cd "$REPO" && "$BIN" resume "$S" "good morning" ) > "$HOME/resumed" 2>&1 || cat "$HOME/resumed"
    ok "a resume goes on with it" answers "[4] you said: good morning" 40
    echo "--- and one whose box was never filled: the box ends ---"
    sail_do refuse/file/1000
    TITLE="Cut short" start "hello"
    ok "its box cannot be filled" until_true 20 refused file
    local n; n="$(sql "select box_id from remote_boxes where session_id='$ID'")"
    tmux kill-session -t "=$S"
    ok "it ends" until_true 40 is "$n" terminated
    # The row follows the box.
    ok "and its row" until_true 10 row_ended "$n"
    sail_do refuse/file/0
    ( cd "$REPO" && "$BIN" resume "$S" ) > "$HOME/resumed" 2>&1 || cat "$HOME/resumed"
    ok "the next start makes a new one" until_true 40 filled
}
test_ignored() {
    echo "--- the agent commits a file that is ignored and exists here ---"
    start "begin"
    answers "[1] you said: begin" 40 || true
    echo ours > "$WT/ignored"
    send "run: echo theirs > ignored; git add -f ignored; git commit -qm ignored; echo committed"
    ok "the agent is told which file" answers "ignored is ignored on the main machine" 40
    ok "so is the list of boxes" sh -c "'$BIN' remote list | grep -q 'ignored is ignored here'"
    check "the file here stays" "$(cat "$WT/ignored")" ours
    send "run: echo later > later.txt; git add later.txt; git commit -qm later; echo 'and later'"
    answers "exit 0: and later" || true
    sleep 5
    check "it is told once" "$(grep '"type": "user"' "$LOG" | grep -c 'is ignored on the main machine')" 1
    send "run: git rm -q --cached ignored; git commit -qm without; echo removed"
    ok "without the file its work arrives" until_true 40 test -f "$WT/later.txt"
    check "and the file here is as it was" "$(cat "$WT/ignored")" ours
    ok "nothing is left aside" until_true 10 sh -c "! '$BIN' remote list | grep -q 'not in the worktree'"
}

test_lost() {
    echo "--- the box is lost ---"
    start "begin"
    answers "[1] you said: begin" 40 || true
    send "run: echo kept > kept.txt && git add . && git commit -qm kept && echo loose > loose.txt"
    ok "its work is saved" until_true 20 test -f "$WT/loose.txt"
    sail_do reboot/sb_1
    ok "a box that started again without its processes answers" send "after a reboot"
    ok "with its conversation" answers "[3] you said: after a reboot" 40
    lose sb_1
    ok "there is a new box" until_true 40 sh -c "curl -s $ORCHESTRA_SAIL_API/_test/state | grep -q '\"sb_2\"'"
    ok "which tells the agent" answers "Your Sailbox was lost and replaced" 40
    send "run: cat kept.txt loose.txt; git log -1 --format=%s"
    ok "it has the work" answers "kept\\nloose\\nkept" 30
    ok "and the conversation" grep -q '\[5\] exit 0' "$LOG"
    tmux kill-session -t "=$S"
    sql "update remote_boxes set ended_at = 1"
    sail_do age/sb_2/5000
    "$BIN" remote sweep > "$HOME/swept" 2>&1
    check "a box whose row ended is ended too" "$(box sb_2)" terminated
    ok "and the access is taken back" grep -qxF "No token or egress policy of this machine is at Sail." "$HOME/swept"
    # Nothing is noted here now, as when tokens.json is lost.
    sail_do refuse/secret/3
    sail_do refuse/secrets/1
    "$BIN" remote sweep > "$HOME/swept2" 2>&1
    ok "a sweep that could not check does not say so" sh -c "! grep -q 'No token or egress policy' '$HOME/swept2' && grep -q '_CLAUDE_TOKEN' '$HOME/swept2'"
    check "but not without its work: the session is still there" "$(git -C "$REPO" for-each-ref --format='%(refname)' "refs/orchestra/kept/${ID:0:8}/*/wip" | while read -r r; do git -C "$REPO" show "$r:loose.txt"; done)" loose
    no_secrets
}

test_done() {
    echo "--- the end, and boxes nobody owns ---"
    start "begin"
    answers "[1] you said: begin" 40 || true
    send "run: echo committed > c.txt && git add . && git commit -qm c"
    ok "it works" answers "[2] exit 0"
    local mine; mine="$(cat "$O/install-id")"
    sail_do add "{\"external_id\":\"$mine:gone:1\",\"age\":5000}"   # sb_2: an orphan
    sail_do add "{\"external_id\":\"$mine:young:1\",\"age\":5}"     # sb_3: just made
    sail_do add '{"external_id":"other:gone:1","age":5000}'            # sb_4: not ours
    sail_do add "{\"external_id\":\"$mine:gone:2\",\"age\":5000}"   # sb_5: this machine
    # As another version of orchestra would leave the table.
    sql "alter table remote_boxes rename column note to remark"
    # Another installation's access.
    curl -s -X PUT -H "Authorization: Bearer $KEY" -d '{"value":"x"}' "$ORCHESTRA_SAIL_API/user/secrets/ORCHESTRA_00000000_CLAUDE_TOKEN"
    curl -s -H "Authorization: Bearer $KEY" -d '{"name":"orchestra-00000000-0123456789ab"}' "$ORCHESTRA_SAIL_API/egress-policies" > /dev/null
    SAILBOX_ID=sb_5 "$BIN" remote sweep > "$HOME/swept"
    check "an orphan ends; a young, a foreign, the own and a used box do not" \
        "$(for b in 1 2 3 4 5; do box sb_$b; done | sed 's/sleeping/running/' | tr '\n' ' ')" "running terminated running running running "
    ok "remote list shows the box" sh -c "'$BIN' remote list | grep -qE 'sb_1  (running|sleeping)'"
    send "run: echo late > late.txt"
    answers "[3] exit 0" || true
    # Else the worker, in the same worktree, starts without it.
    ok "the file is here" until_true 20 test -f "$WT/late.txt"
    # The phone page's board.
    serve
    ok "the phone page shows the box" until_true 10 sh -c "curl -s -H 'Authorization: Bearer $TOKEN' $URL/api/board | python3 -c \"
import json, sys
t = json.load(sys.stdin)['tasks'][0]
assert t['remote']['box'] == t['agents'][0]['remote']['box'] == 'sb_1'\" 2>/dev/null"
    kill "$SERVE_PID"
    # A worker with a box of its own.
    mkdir -p "$O/tasks/$T"; echo "do it" > "$O/tasks/$T/brief.md"
    "$BIN" task worker start --role tester --task "$T" --brief "$O/tasks/$T/brief.md" --remote > "$HOME/worker" 2>&1 || cat "$HOME/worker"
    ok "a worker gets a box" until_true 40 sh -c "[ \"\$(sqlite3 '$DB' 'select count(*) from remote_boxes where ready_at > 0 and ended_at = 0')\" = 2 ]"
    local worker; worker="$(sed -n 's/^Started tester \([^ ]*\) .*/\1/p' "$HOME/worker")"
    ok "which works" timeout 60 "$BIN" send "$worker" "run: sleep 25; echo last > last.txt"
    "$BIN" task move done --task "$T" --said "test-cleanup rule" > "$HOME/moved" 2>&1 || cat "$HOME/moved"
    sleep 4
    check "not right after the move" "$(box sb_1 | sed 's/sleeping/running/')" running
    sql "update phase_transitions set created_at = created_at - 130"
    ok "nor while the worker works" until_true 20 grep -qs "cleanup waits for $worker (mid-turn)" "$O/logs/cleanup.log"
    check "its box runs" "$(box sb_6)" running
    ok "Done ends every box, with no board open" until_true 40 sh -c "[ \"\$('$BIN' remote list)\" = 'No session has a Sailbox.' ]"
    check "at Sail too" "$(box sb_1) $(box sb_6)" "terminated terminated"
    ok "and the worktree goes" until_true 40 test ! -e "$WT"
    local branch; branch="$(field branch)"
    check "the branch has the commit" "$(git -C "$REPO" show "$branch:c.txt" 2>&1)" committed
    check "and what was not committed" "$(git -C "$REPO" show "$branch:late.txt" 2>&1)" late
    check "and what the worker wrote last" "$(git -C "$REPO" show "$branch:last.txt" 2>&1)" last
    # The access is taken back a moment after the last box.
    ok "remote list is empty" until_true 30 sh -c "[ \"\$('$BIN' remote list)\" = 'No session has a Sailbox.' ]"
    until_true 30 sh -c "! curl -s $ORCHESTRA_SAIL_API/_test/state | grep -q 'ORCHESTRA_${mine:0:8}'" || true
    check "the secrets are taken back, not those of another installation" "$(sail "s['secrets'], s['policies']")" "['ORCHESTRA_00000000_CLAUDE_TOKEN'] ['orchestra-00000000-0123456789ab']"
    echo "--- a message to the chat of that Done task ---"
    printf '#!/bin/sh\ntouch "%s"\n' "$HOME/hooked" > "$REPO/.git/hooks/post-checkout"
    chmod +x "$REPO/.git/hooks/post-checkout"
    timeout 60 "$BIN" send "$S" "back again" > "$HOME/sent" 2>&1 || cat "$HOME/sent"
    # The number counts the messages of the whole conversation; the fourth was
    # the notice of the move.
    ok "the agent goes on with its conversation" answers "[5] you said: back again" 40
    check "the worktree is back on its branch" "$(git -C "$WT" symbolic-ref --short HEAD 2>&1)" "$branch"
    check "with the work" "$(cat "$WT/c.txt" "$WT/late.txt" "$WT/last.txt" 2>&1 | xargs)" "committed late last"
    check "the chat says so" "$(field folder_note)" "Its folder was removed after Done. It was made again from its branch $branch."
    check "no hook ran on the files from the box" "$(ls "$HOME/hooked" 2>/dev/null)" ""
    local new; new="$(sql "select box_id from remote_boxes where session_id='$ID' and ended_at = 0")"
    ok "in one new box" sh -c "echo '$new' | grep -qx 'sb_[0-9]*' && [ '$new' != sb_1 ]"
    send "run: echo again > again.txt && git add . && git commit -qm again"
    ok "it works there" answers "[6] exit 0"
    ok "the box sleeps" until_true 30 asleep "$new"
    sql "update remote_boxes set ran_at = ran_at - 3700, saved_at = saved_at - 3700 where box_id = '$new'"
    ok "after an hour asleep it ends" until_true 40 is "$new" terminated
    ok "and no agent runs" until_true 10 sh -c "! tmux has-session -t '=$S' 2>/dev/null"
    ok "the worktree waits for the next cleanup" test -e "$WT"
    sql "update cleanups set checked_at = checked_at - 3700"
    ok "which removes it" until_true 40 test ! -e "$WT"
    check "the branch has the new commit" "$(git -C "$REPO" show "$branch:again.txt" 2>&1)" again
    check "no box is left" "$("$BIN" remote list)" "No session has a Sailbox."
}

test_upgrade() {
    echo "--- a failed start, three at once, orchestra replaced while an agent runs ---"
    # What the link needs cannot be written: the session does not start.
    touch "$O/remote"
    ok "a start that fails says why" sh -c "! ( cd '$REPO' && '$BIN' spawn --remote --model claude:haiku --title Bad bad ) > '$HOME/bad' 2>&1 && grep -q 'spawn failed: ' '$HOME/bad'"
    check "and leaves no worktree" "$(ls "$REPO/.orchestra/worktrees" 2>/dev/null)" ""
    check "and no session" "$(ls "$O/sessions" 2>/dev/null)" ""
    check "no box and no task" "$(sail "len(s['boxes'])") $(sql 'select count(*) from tasks')" "0 0"
    rm "$O/remote"
    # Each puts its own copy of orchestra in place, also under a link that runs.
    local t pids=""
    for t in one two three; do TITLE=$t spawn_remote "I am $t" > "$HOME/started-$t" & pids="$pids $!"; done
    wait $pids || true
    ok "orchestra watch runs after a plain spawn" tmux has-session -t =orchestra-watch
    for t in one two three; do
        ok "session $t of three started at once answers" until_true 40 grep -rqsF "you said: I am $t" "$HOME/.claude/projects"
    done
    use "$(sed -n 's/^Started [a-z-]* "[^"]*" (\([^)]*\)).*/\1/p' "$HOME/started-one")"
    # As an upgrade does it.
    cp "$BIN" "$O/bin/orchestra.new"; mv "$O/bin/orchestra.new" "$O/bin/orchestra"
    send "run: orchestra task status"
    ok "a call from a box works after an upgrade" answers "Sailbox running"
    lose "$(sql "select box_id from remote_boxes where session_id='$ID'")"
    ok "and a lost box is replaced" answers "Your Sailbox was lost and replaced" 40
    no_secrets
}

test_aside() {
    echo "--- both sides change a file, and the box is lost ---"
    start "begin"
    answers "[1] you said: begin" 40 || true
    send "run: sleep 2; echo theirs > both.txt; echo written"
    echo ours > "$WT/both.txt"
    answers "[2] exit 0: written" || true
    ok "the agent that did the work is told where the other version is" answers "refs/orchestra/in/wip" 45
    check "nobody is told to merge by hand" "$(sql "select count(*) from outbox where text like '%by hand%'")$(grep -c 'by hand' "$LOG" || true)" 00
    check "the worktree keeps its version" "$(cat "$WT/both.txt")" ours
    local n
    for n in 1 2; do
        # The first try to make a new one fails: no box, then a half filled one.
        local what; what="$([ $n = 1 ] && echo create || echo file)"
        "$BIN" remote wake "$S" > /dev/null || true # one that sleeps is only missed later
        sail_do "refuse/$what/1"
        sail_do "lose/$(sql "select box_id from remote_boxes where session_id='$ID' order by rowid desc limit 1")"
        ok "a new box fails ($what)" until_true 20 refused "$what"
        sleep 1; retry_now
        ok "the agent is told that its box was replaced" \
            until_true 40 sh -c "[ \"\$(grep -c '\"type\": \"user\".*lost and replaced' '$LOG')\" = $n ]"
    done
    send "run: cat both.txt; git show refs/orchestra/in/wip:both.txt"
    ok "the new box has the agent's version, and the other one to merge" answers "exit 0: theirs\\nours" 30
    send "run: git add -A && git commit -qm mine && git merge -q -X ours refs/orchestra/in/wip 2>&1; git status --short; cat both.txt; echo merged"
    ok "it merges them" answers "theirs\\nmerged" 30
    ok "and the worktree here gets the result" until_true 25 grep -q theirs "$WT/both.txt"
    # The files come a moment before the branch moves to their commit.
    ok "nothing is left aside" until_true 10 sh -c "! '$BIN' remote list | grep -q 'not in the worktree'"
}

test_branch() {
    echo "--- /branch of an agent on a Sailbox ---"
    start "begin"
    answers "[1] you said: begin" 40 || true
    send "run: echo loose > loose.txt"
    answers "[2] exit 0" || true
    tmux new-session -d -s board -x 200 -y 50 -c "$REPO" "exec $BIN"
    until_true 15 sh -c "command tmux -L $ORCHESTRA_TMUX_SOCKET capture-pane -p -t =board: | grep -q Job" || true
    tmux send-keys -t =board: -l "/branch twin"; sleep 0.5; tmux send-keys -t =board: Enter
    ok "a branch starts" until_true 30 test -f "$O/sessions/twin/state.json"
    [ -f "$O/sessions/twin/state.json" ] || { tmux capture-pane -p -t =board: | grep -v '^\s*$'; return; }
    use twin
    check "on a Sailbox too" "$(field remote)" True
    ok "which is its own" until_true 30 sh -c "curl -s $ORCHESTRA_SAIL_API/_test/state | grep -q '\"sb_2\"'"
    until_true 40 sh -c "command tmux -L $ORCHESTRA_TMUX_SOCKET capture-pane -p -t =twin: | grep -q 'auto mode on'" || true
    LOG="$HOME/.claude/projects/$(sed 's#[^A-Za-z0-9]#-#g' <<<"$WT")/$(field external_id).jsonl"
    send "run: cat loose.txt"
    ok "it has the uncommitted file and the conversation" answers "[3] exit 0: loose" 30
}

test_heads() {
    echo "--- the agent makes branches and a stash ---"
    start "begin"
    answers "[1] you said: begin" 40 || true
    send "run: git checkout -qb feat-a && echo a > a.txt && git add . && git commit -qm A && echo s > file && git stash -q && git checkout -qb feat-b origin/main && echo b > b.txt && git add . && git commit -qm B; git status --short"
    answers "[2] exit 0" || true
    ok "remote end ends the box" "$BIN" remote end "$S"
    check "both branches are here" "$(git -C "$REPO" log -1 --format=%s feat-a 2>&1) $(git -C "$REPO" log -1 --format=%s feat-b 2>&1)" "A B"
    check "the worktree is where the agent was" "$(git -C "$WT" log -1 --format=%s)" B
    "$BIN" resume "$S" "run: git branch --format='%(refname:short) %(subject)'; git branch --show-current; git stash list | wc -l" > "$HOME/resumed" 2>&1 || cat "$HOME/resumed"
    ok "the next box has them, and the stash" answers "feat-a A\nfeat-b B" 40
    ok "on the same branch" says "\nfeat-b\n1\""
    send "run: git checkout -q feat-a && echo a2 > a2.txt && git add . && git commit -qm A2 && git stash drop -q"
    ok "a commit on one moves it here" until_true 20 sh -c "git -C '$REPO' log -1 --format=%s feat-a | grep -qx A2"
    lose sb_2
    ok "there is a third box" answers "Your Sailbox was lost and replaced" 60
    send "run: git log -1 --format=%s feat-b; git log -1 --format=%s; git branch --show-current; git stash list | wc -l"
    ok "it has them too" answers "exit 0: B\nA2\nfeat-a\n0" 30
    "$BIN" task move done --task "$T" --said "test-cleanup rule" > "$HOME/moved" 2>&1 || cat "$HOME/moved"
    sql "update phase_transitions set created_at = created_at - 130"
    ok "Done removes the worktree" until_true 60 test ! -e "$WT"
    check "and leaves the branches" "$(git -C "$REPO" log -1 --format=%s feat-a) $(git -C "$REPO" log -1 --format=%s feat-b)" "A2 B"
}

test_pair() {
    echo "--- two boxes share a worktree, and save at once ---"
    start "begin"
    answers "[1] you said: begin" 40 || true
    local docs="$O/tasks/$T" one="$ID" first="$S" at m
    mkdir -p "$docs"
    echo "do it" > "$docs/brief.md"
    # So many files that a save is slow.
    cat > "$docs/turn.sh" <<'EOF'
while [ $(date +%s) -lt $2 ]; do sleep 0.02; done
mkdir many; for i in $(seq 1500); do echo $i > many/f$i; done
echo $1 > $1.txt; git add .; git commit -qm $1
EOF
    "$BIN" task worker start --role tester --task "$T" --brief "$docs/brief.md" --remote > "$HOME/worker" 2>&1 || cat "$HOME/worker"
    use "$(python3 -c "
import glob, json
every = [json.load(open(p)) for p in glob.glob('$O/sessions/*/state.json')]
print(*(s['name'] for s in every if s['id'] != '$one'))")"
    ok "a worker starts on a box of its own" answers "[1] you said" 40
    check "in the same worktree" "$(sql "select count(distinct worktree) || ' ' || count(*) from remote_boxes")" "1 2"
    at=$(($(date +%s) + 6))
    "$BIN" send "$first" "run: bash $docs/turn.sh one $at" > /dev/null 2>&1 & local sends=$!
    send "run: bash $docs/turn.sh two $at"
    wait $sends || true
    ok "one of them is kept aside" until_true 30 sh -c "[ \"\$('$BIN' remote list | grep -c 'not in the worktree')\" = 1 ]"
    check "the other is in the worktree" "$(git -C "$WT" log -3 --format=%s | grep -cE '^(one|two)$')" 1
    for m in one two; do
        check "commit $m is here" "$(git -C "$WT" log --glob='refs/orchestra/*' --format=%s | grep -cx $m)" 1
    done
}

# What a turn writes at its end, after <seconds>: a file, a line in a document, a new document.
last_words() { # last_words <seconds>
    mkdir -p "$O/tasks/$T"; echo "do it" > "$O/tasks/$T/brief.md"
    local docs="\$HOME/.orchestra/tasks/$T"
    send "run: (sleep $1; echo last > last.txt; echo done >> $docs/brief.md; echo new > $docs/notes.md) > /dev/null 2>&1 &"
}
words_here() { # what `last_words` and the reply after it left here
    echo "$(tail -1 "$O/tasks/$T/brief.md") $(cat "$O/tasks/$T/notes.md" 2>&1) $(grep -c '\] worked' "$LOG")"
}

test_busy() {
    echo "--- Done, while an agent works whose pane is gone ---"
    # Longer than the time between two notes of the box on its agent.
    export ORCHESTRA_TEST_SLEEP_SECS=10
    start "begin"
    answers "[1] you said: begin" 40 || true
    # `work` draws all the time, as a real agent does; `run` is quiet.
    last_words 22
    send "work 26"
    sleep 1
    local branch; branch="$(field branch)"
    tmux kill-session -t "=$S"
    "$BIN" task move done --task "$T" --said "test-cleanup rule" > "$HOME/moved" 2>&1 || cat "$HOME/moved"
    sql "update phase_transitions set created_at = created_at - 130"
    ok "the cleanup waits for its box" until_true 20 grep -qs "cleanup waits for $S (its Sailbox still works)" "$O/logs/cleanup.log"
    check "which runs" "$(box sb_1)" running
    ok "then the box ends" until_true 60 is sb_1 terminated
    ok "and the worktree goes" until_true 30 test ! -e "$WT"
    check "the last of its work is on the branch" "$(git -C "$REPO" show "$branch:last.txt" 2>&1)" last
    check "its documents and its reply are here" "$(words_here)" "done new 1"
    check "no pane is left" "$(tmux has-session -t "=$S" 2>&1 | grep -c "can't find")" 1
}

test_fetch() {
    echo "--- remote end, after the pane of a working agent went ---"
    export ORCHESTRA_TEST_SLEEP_SECS=10 # as in test_busy
    start "begin"
    answers "[1] you said: begin" 40 || true
    last_words 6
    send "work 8"
    sleep 1
    tmux kill-session -t "=$S"
    sleep 10
    local state; state="$(field state)"
    ok "remote end ends the box" "$BIN" remote end "$S"
    check "at Sail" "$(box sb_1)" terminated
    check "its work is here" "$(cat "$WT/last.txt")" last
    check "its documents and its reply too" "$(words_here)" "done new 1"
    check "no pane is left" "$(tmux has-session -t "=$S" 2>&1 | grep -c "can't find")" 1
    check "the session is as it was" "$(field state)" "$state"
    check "the agent got no message" "$(grep -c '"type": "user"' "$LOG")" 3
    echo "--- a message during the fetch ---"
    TITLE=Late start "begin"
    answers "[1] you said: begin" 40 || true
    local late="$S" old; old="$(sql "select box_id from remote_boxes where session_id='$ID'")"
    last_words 3
    send "work 4"
    tmux kill-session -t "=$S"
    sleep 6
    "$BIN" remote end "$S" > "$HOME/ended" 2>&1 & local ending=$!
    ok "the fetch has a pane" until_true 10 tmux has-session -t "=$S"
    ok "a message is taken" send "still there?"
    cat "$HOME/sent"
    wait "$ending" || true
    ok "and answered" answers "you said: still there?" 40
    check "once" "$(grep -c "you said: still there?" "$LOG")" 1
    check "it is in the transcript once" "$(grep '"type": "user"' "$LOG" | grep -c "still there?")" 1
    check "the old box has ended" "$(box "$old")" terminated
    check "it has a new one" "$(sql "select count(*) from remote_boxes where session_id='$ID' and ended_at=0 and box_id<>'$old'")" 1
    check "with its documents and reply" "$(words_here)" "done new 1"
    "$BIN" remote end "$late" > /dev/null 2>&1 || true
    echo "--- the same without the worktree ---"
    TITLE=Gone start "begin"
    answers "[1] you said: begin" 40 || true
    last_words 3
    send "work 4"
    tmux kill-session -t "=$S"
    sleep 6
    git -C "$REPO" worktree remove --force "$WT"
    "$BIN" remote end "$S" > "$HOME/ended" 2>&1 || true
    check "documents and reply are here" "$(words_here)" "done new 1"
    ok "no worktree was made" test ! -e "$WT"
}

test_cleaned() {
    echo "--- a message during the cleanup of a Done task ---"
    export ORCHESTRA_TEST_SLEEP_SECS=10 # as in test_busy
    start "begin"
    answers "[1] you said: begin" 40 || true
    last_words 3
    send "work 4"
    tmux kill-session -t "=$S"
    sleep 6
    "$BIN" task move done --task "$T" --said "test-cleanup rule" > "$HOME/moved" 2>&1 || cat "$HOME/moved"
    sql "update phase_transitions set created_at = created_at - 130"
    ok "the fetch has a pane" until_true 60 tmux has-session -t "=$S"
    timeout 90 "$BIN" send "$S" "still there?" > "$HOME/sent" 2>&1 || cat "$HOME/sent"
    ok "the message waits for its end and is answered" answers "you said: still there?" 40
    check "once" "$(grep -c "you said: still there?" "$LOG")" 1
    check "the cleanup had removed the worktree, which is made again" "$(field folder_note | cut -d. -f1) $(cat "$WT/last.txt" 2>&1)" "Its folder was removed after Done last"
    check "in one new box" "$(box sb_1) $(sql "select count(*) from remote_boxes where ended_at=0 and box_id<>'sb_1'") $(sail "len(s['boxes'])")" "terminated 1 2"
    check "the cleanup will take it again" "$(sql "select kept from cleanups where task_id='$T'")" "$WT: made again for a chat"
    check "its documents and its reply are here" "$(words_here)" "done new 1"
}

test_reopened() {
    # It takes as many seconds as $HOME/slow-fetch says; $HOME/in-fetch: it began.
    printf '#!/bin/bash\nif [[ " $* " == *" fetch "* && -e "%s" ]]; then touch "%s"; sleep "$(cat "%s")"; fi\nexec "%s" "$@"\n' \
        "$HOME/slow-fetch" "$HOME/in-fetch" "$HOME/slow-fetch" "$(command -v git)" > "$HOME/bin/git"
    chmod +x "$HOME/bin/git"
    local notice="Rohan moved this task from Done to Review"
    echo "--- moved out of Done during the fetch of the last files ---"
    export ORCHESTRA_TEST_SLEEP_SECS=10 # as in test_busy
    start "begin"
    answers "[1] you said: begin" 40 || true
    last_words 3
    send "work 4"
    tmux kill-session -t "=$S"
    sleep 6
    "$BIN" task move done --task "$T" --said "test-cleanup rule" > "$HOME/moved" 2>&1 || cat "$HOME/moved"
    sql "update phase_transitions set created_at = created_at - 130"
    ok "the fetch has a pane" until_true 60 tmux has-session -t "=$S"
    timeout 60 "$BIN" task move review --task "$T" > "$HOME/moved" 2>&1 || cat "$HOME/moved"
    ok "the orchestrator has the notice" answers "you said: [orchestra] $notice" 60
    check "once" "$(grep '"type": "user"' "$LOG" | grep -c "$notice")" 1
    ok "it runs" tmux has-session -t "=$S"
    check "its documents and its reply are here" "$(words_here)" "done new 1"
    check "its work too" "$(cat "$WT/last.txt" 2>&1)" last
    check "no row" "$(sql "select count(*) from cleanups where task_id='$T'")" 0
    echo "--- moved back on the board after its box has ended ---"
    ok "the agent is done" until_true 30 asleep "$(sql "select box_id from remote_boxes where session_id='$ID' and ended_at=0")"
    echo 15 > "$HOME/slow-fetch"; rm -f "$HOME/in-fetch"
    "$BIN" task move done --task "$T" --said "test-cleanup rule" > "$HOME/moved" 2>&1 || cat "$HOME/moved"
    sql "update phase_transitions set created_at = created_at - 130"
    ok "the cleanup fetches" until_true 60 test -e "$HOME/in-fetch"
    check "the box has ended" "$(sql "select count(*) from remote_boxes where ended_at=0")" 0
    ok "the board starts the orchestrator" sh -c "cd '$REPO' && BIN='$BIN' SESSION='$S' TITLE=Job python3 '$TESTS/board_move_back.py'"
    rm -f "$HOME/slow-fetch"
    has_both() { [ "$(grep '"type": "user"' "$LOG" | grep -c "$notice")" = 2 ]; }
    ok "it has the notice" until_true 60 has_both
    ok "it runs" tmux has-session -t "=$S"
    ok "its worktree was not removed" test -f "$WT/last.txt"
    check "nor made again" "$(field folder_note)" None
    check "no row" "$(sql "select count(*) from cleanups where task_id='$T'")" 0
}

test_unfilled() {
    echo "--- a box that cannot be filled sleeps between the tries ---"
    sail_do refuse/file/1000
    start "hello"
    for i in 1 2; do
        ok "try $i fails" until_true 25 tried "$i"
        ok "and the box sleeps" until_true 10 asleep sb_1
        ok "its row says why" test -n "$(sql "select error from remote_boxes where session_id='$ID'")"
        sleep 2
        check "it stays asleep" "$(box sb_1)" sleeping
        [ "$i" = 2 ] || retry_now
    done
    sail_do refuse/file/0
    retry_now
    ok "once the file is taken the session starts" answers "[1] you said: hello" 40
    check "in the same box" "$(sql "select count(*) from remote_boxes")" 1
}
tried() { [ "$(sail "log.count(' sb_1 sleeps')")" -ge "$1" ]; }

test_undone() {
    echo "--- Done, while its box cannot be filled ---"
    sail_do refuse/file/100000
    start "hello"
    ok "the box sleeps after a failed try" until_true 30 asleep sb_1
    sleep 1 # the link has noted the failure
    "$BIN" task move done --task "$T" --said "test-cleanup rule" > "$HOME/moved" 2>&1 || cat "$HOME/moved"
    # Not tried again during the test: it stays held.
    sql "update outbox set tried_at = strftime('%s', 'now') + 1000"
    sql "update phase_transitions set created_at = created_at - 130"
    # As a message on its way to it does.
    exec 8>> "$O/locks/deliver-$S.lock"; flock -s 8
    # A session without an agent counts as starting for its first minute.
    ok "the cleanup waits for a message on its way" until_true 110 grep -qs "cleanup waits for $S (a message is on its way to it)" "$O/logs/cleanup.log"
    sleep 16 # one more pass
    ok "the worktree is there" test -e "$WT"
    check "nothing was given up for an hour" "$(grep -c "kept " "$O/logs/cleanup.log")" 0
    exec 8>&-
    ok "the box ends" until_true 40 is sb_1 terminated
    ok "and the worktree goes" until_true 40 test ! -e "$WT"
    check "no pane is left" "$(tmux has-session -t "=$S" 2>&1 | grep -c "can't find")" 1
    check "the notice is still held" "$(sql "select state from outbox where session_id='$ID'")" held
}

test_tries() {
    echo "--- the last files cannot be fetched ---"
    export ORCHESTRA_TEST_SLEEP_SECS=10 # as in test_busy
    TITLE=Held start "begin"
    answers "[1] you said: begin" 40 || true
    last_words 1
    send "work 2"
    tmux kill-session -t "=$S"
    sleep 3
    local n; n="$(sql "select box_id from remote_boxes where session_id='$ID'")"
    # The link that would fetch them cannot start.
    local spec="$O/remote/$ID/start.json"; rm -f "$spec"; mkdir "$spec"
    for i in 1 2; do ok "try $i: the box stays" sh -c "! '$BIN' remote end '$S' 2>&1 | grep -q Ended"; done
    check "and was not ended" "$(box "$n" | sed 's/sleeping/running/')" running
    ok "the third time it ends" "$BIN" remote end "$S"
    check "at Sail" "$(box "$n")" terminated
    check "with its git work" "$(cat "$WT/last.txt")" last
    ok "and says what is missing" grep -q "$S: its last documents or messages could not be fetched" "$O/logs/remote.log"
    check "in its row too" "$(sql "select note from remote_boxes where box_id='$n'")" "its last documents or messages could not be fetched"
}

test_waking() {
    echo "--- a message during the save before a sleep ---"
    # Longer than the time between two looks: the save after the turn comes first.
    export ORCHESTRA_TEST_SLEEP_SECS=6
    start "begin"
    answers "[1] you said: begin" 40 || true
    send "run: echo up > up.txt; echo up"
    ok "the turn is saved" until_true 20 test -f "$WT/up.txt"
    sleep 1
    # The next save waits for this lock.
    exec 8>> "$O/locks/remote-save-$ID.lock"; flock 8
    ok "the save before the sleep has begun" until_true 20 saving
    send "run: echo at once" 8>&- &
    local sending=$!
    sleep 2
    exec 8>&-
    ok "the message is answered at once" answers "exit 0: at once" 15
    wait "$sending" || true
    ok "and the box sleeps after it" until_true 30 asleep sb_1
    echo "--- a wake during that save, its message still to come ---"
    send "run: echo more > more.txt; echo more"
    ok "the next turn is saved" until_true 20 test -f "$WT/more.txt"
    sleep 1
    exec 8>> "$O/locks/remote-save-$ID.lock"; flock 8
    ok "the save before the sleep has begun again" until_true 20 saving
    local slept; slept="$(sail "log.count(' sb_1 sleeps')")"
    "$BIN" remote wake "$S" > /dev/null 8>&- &
    local waking=$!
    sleep 2
    exec 8>&-
    ok "the wake is answered" wait "$waking"
    sleep 3
    check "and the box did not sleep since" "$(sail "log.count(' sb_1 sleeps')")" "$slept"
    ok "it sleeps later" until_true 30 asleep sb_1
    echo "--- a sleeping box and a frozen agent get a message once ---"
    ok "one to the sleeping box is sent" send "to the sleeper"
    check "it is there once" "$(asked "to the sleeper")" 1
    ok "the log has the wake as a step" sh -c "tail -1 '$O/logs/deliver.log' | grep -q 'wake'"
    # Frozen for longer than the box waits before it sleeps.
    send "run: (sleep 2; kill -STOP \$PPID; sleep 20; kill -CONT \$PPID) > /dev/null 2>&1 &"
    sleep 3
    slept="$(sail "log.count(' sb_1 sleeps')")"
    ok "one to the frozen agent is sent" send "to the frozen one"
    ok "and answered" answers "you said: to the frozen one"
    check "it is there once too" "$(asked "to the frozen one")" 1
    check "the box did not sleep with it unread" "$(sail "log.count(' sb_1 sleeps')")" "$slept"
    ok "it sleeps once it is read" until_true 30 asleep sb_1
    tail -3 "$O/logs/deliver.log"
}
asked() { grep '"type": "user"' "$LOG" | grep -c -- "$1"; }

test_quiet() {
    echo "--- Sail does not let the access go: the tokens go first, the rest is tried again ---"
    start "begin"
    answers "[1] you said: begin" 40 || true
    local id before; id="$(head -c 8 "$O/install-id")"
    sail_do refuse/secret/6
    sail_do refuse/secrets/1
    sail_do refuse/policy/1000
    ok "remote end ends the box" "$BIN" remote end "$S"
    # Neither the deletes nor the list: only what was noted may be there.
    ok "watch.log says what may be left" until_true 20 grep -q 'may still be at Sail' "$O/logs/watch.log"
    check "not the Sail key, which this box never had" "$(grep -c _SAIL_KEY "$O/logs/watch.log")" 0
    ok "remote list names the token that is left" until_true 20 sh -c "'$BIN' remote list | grep -q 'ORCHESTRA_${id}_CLAUDE_TOKEN'"
    ok "the tokens go although the policy does not" until_true 40 sh -c "curl -s $ORCHESTRA_SAIL_API/_test/state | python3 -c \"
import json, sys
s = json.load(sys.stdin)
assert s['secrets'] == [] and len(s['policies']) == 1\" 2>/dev/null"
    # Sail forgets them a moment before the watcher has noted it.
    ok "remote list says why the policy is left" until_true 10 sh -c "'$BIN' remote list > '$HOME/list'; ! grep -q _TOKEN '$HOME/list' && grep -q 'egress policies orchestra-$id-.*in use elsewhere' '$HOME/list'"
    before="$(calls)"
    sleep 15
    check "watch.log says it once" "$(grep -c 'may still be at Sail: egress policies' "$O/logs/watch.log")" 1
    ok "it is not asked again and again" test "$(sail "sum(c.startswith('DELETE /egress-policies/') for c in s['calls'][$before:])")" -le 2
    sail_do refuse/policy/0
    ok "the policy goes once Sail lets it" until_true 90 sh -c "curl -s $ORCHESTRA_SAIL_API/_test/state | grep -q '\"policies\": \[\]'"
    ok "remote list is empty" until_true 10 sh -c "[ \"\$('$BIN' remote list)\" = 'No session has a Sailbox.' ]"
    ok "watch.log says that all is gone" until_true 10 grep -q "removed this machine's tokens and egress policies from Sail" "$O/logs/watch.log"
    before="$(calls)"
    sleep 12
    check "and then no call is made" "$(sail "s['calls'][$before:]")" "[]"
    no_secrets
}

test_web() {
    echo "--- the web GUI on an agent on a Sailbox ---"
    start "begin"
    answers "[1] you said: begin" 40 || true
    check "this machine's cargo settings stay here" "$(grep -oiE 'cargo[-_][a-z]*' "$O/remote/$ID/start.json" | sort -u)" ""
    send ask
    ok "it sleeps on a question" until_true 25 asleep sb_1
    serve
    ok "the chat says how its box is" until_true 10 sh -c "curl -s -H 'Authorization: Bearer $TOKEN' $URL/api/v2/state | python3 -c \"
import json, sys
r = json.load(sys.stdin)['chats'][0]['remote']
assert r['box'] == 'sb_1' and r['state'] == 'sleeping' and 'cost_usd' in r\" 2>/dev/null"
    local wakes menu; wakes="$(box sb_1 wakes)"
    curl -sN -m 10 -H "Authorization: Bearer $TOKEN" "$URL/api/v2/events?chat=$ID" > "$HOME/events" & local events=$!
    for _ in 1 2 3 4 5 6 7 8 9; do
        check "looking works" "$(code "chats/$ID")" 200; sleep 1
    done
    wait $events || true
    check "and does not wake it" "$(test -s "$HOME/events" && box sb_1 wakes)" "$wakes"
    menu="$(api "chats/$ID" | head -1 | python3 -c "import json, sys; print(json.load(sys.stdin)['prompt']['id'])")"
    check "keys for another question are refused" "$(code "chats/$ID/keys" -d '{"keys":["2"],"prompt":"other"}')" 409
    ok "it sleeps on" until_true 25 asleep sb_1
    sail_do refuse/wake/1
    check "a box that does not wake is no agent that does not run" "$(api "chats/$ID/keys" -d "{\"keys\":[\"2\"],\"prompt\":\"$menu\"}" | tr '\n' ' ' | grep -oE 'did not wake|409$' | tr '\n' ' ')" "did not wake 409 "
    "$BIN" remote wake "$S" > /dev/null 2>&1 || true # tries again
    ok "it wakes on the next try" until_true 10 is sb_1 running
    ok "it sleeps on" until_true 25 asleep sb_1
    check "an answer is taken while it sleeps" "$(code "chats/$ID/keys" -d "{\"keys\":[\"2\"],\"prompt\":\"$menu\"}")" 200
    ok "and reaches the agent" answers "[2] chose coffee"
    local image; image="$(curl -s -H "Authorization: Bearer $TOKEN" -H 'X-Orchestra-Page: 1' --data-binary $'\xff\xd8\xff\xe0picture\xff\xd9' "$URL/api/uploads" | python3 -c "import json, sys; print(json.load(sys.stdin)['id'])")"
    check "a message with an image is taken" "$(code "chats/$ID/messages" -d "{\"text\":\"look\",\"images\":[\"$image\"],\"msg_id\":\"msg-0001\"}")" 200
    ok "and answered" answers "[3] you said: look" 30
    ok "the image is in the box" sh -c "find '$BOXES/sb_1/home' -name '$image*' | grep -q ."
    check "interrupt works" "$(code "chats/$ID/interrupt" -X POST)" 200
    check "rename works" "$(code "chats/$ID/rename" -d '{"title":"Other"}') $(field title)" "200 Other"
    check "Codex is refused" "$(code "chats/$ID/model" -d '{"model":"codex"}' > /dev/null; sleep 2; api state | head -1 | grep -c 'Codex cannot run on a Sailbox')" 1
    check "a model switch is taken" "$(code "chats/$ID/model" -d '{"model":"claude:sonnet"}')" 200
    ok "and the agent goes on with it" until_true 40 sh -c "tmux -L $ORCHESTRA_TMUX_SOCKET capture-pane -p -t '=$S:' | grep -q 'resumed after 3'"
    check "stop works" "$(code "chats/$ID/stop" -X POST)" 200
    ok "its box sleeps then" until_true 20 asleep sb_1
    check "resume works" "$(code "chats/$ID/resume" -X POST)" 200
    ok "a message is answered" send "back again"
    ok "by the same conversation" answers "[4] you said: back again" 30
    kill "$SERVE_PID"
    no_secrets
}

last_box() { sql "select box_id from remote_boxes where session_id='$ID' order by rowid desc limit 1"; }
brief() { # brief <name>: a brief of the task, with a status line
    mkdir -p "$O/tasks/$T"
    printf '> status: in_progress; waiting_for: none; round: 1\n\n# %s\n' "$1" > "$O/tasks/$T/$1"
}
worker() { # worker <brief> [options]: starts an implementer, and uses it
    sleep 1.1 # workers are named after the current second
    "$BIN" task worker start --task "$T" --role implementer --brief "$O/tasks/$T/$1" --remote "${@:2}" > "$HOME/worker" 2>&1 || cat "$HOME/worker"
    use "$(sed -n 's/^Started implementer \([^ ]*\) .*/\1/p' "$HOME/worker")"
}
pi_log() { # pi_log [seconds]: the transcript of a pi session, once it is here
    until_true "${1:-1}" sh -c "ls '$O/pi-sessions/$ID/'*.jsonl > /dev/null 2>&1" || true
    ls "$O/pi-sessions/$ID/"*.jsonl
}
tasks() { sql "select count(*) from tasks"; }
sessions() { ls -d "$O"/sessions/*/ | wc -l; }
short() { git -C "$1" status --short | paste -sd,; }
top() { git -C "$1" log -1 --format=%s; }

test_card() {
    echo "--- an extra worker on a Sailbox gets its own card ---"
    start "begin"
    answers "[1] you said: begin" 40 || true
    local parent="$T" pwt="$WT" docs="$O/tasks/$T" there="~/.orchestra/tasks/$T" orch="$S"
    brief impl-plan.md; brief part.md
    worker impl-plan.md
    check "the first implementer is on the task's card" "$(tasks) $T" "1 $parent"
    worker part.md --parallel
    check "the second one has its own" "$(tasks) $(sql "select parent_id from tasks where id='$T'")" "2 $parent"
    ok "it says so" grep -q "^It has its own card" "$HOME/worker"
    ok "and what its box gets" grep -q "^Its Sailbox gets only the brief" "$HOME/worker"
    check "its own worktree and branch" "$WT $(field branch)" "$REPO/.orchestra/worktrees/$S worktree-$S"
    ok "it starts" answers "Your brief: $docs/part.md" 40
    check "in a box of its own" "$(sql "select count(distinct box_id) from remote_boxes")" 3
    send "run: ls $there"
    ok "of the parent's documents it has only its brief" answers "[2] exit 0: part.md\"" 30
    # In one turn: the work must be here before the word that it is done.
    send "run: echo part > part.txt; git add .; git commit -qm part; sed -i '1s/in_progress; waiting_for: none/done; waiting_for: orchestrator/' $there/part.md; echo x > $there/plan.md; echo x > $there/evil.md"
    ok "its brief says done here" until_true 30 grep -q '^> status: done; waiting_for: orchestrator' "$docs/part.md"
    check "and its commit is on its branch by then" "$(git -C "$REPO" show "worktree-$S:part.txt" 2>&1)" part
    send "run: echo and after"
    answers "exit 0: and after" || true
    sleep 2
    check "it makes no document in the parent's directory" "$(ls "$docs" | paste -sd' ')" "impl-plan.md part.md"
    # The parent commits in its box and works on: no save brings it here but
    # the one parent-commit makes.
    local sub="$S"
    use "$orch"
    send "run: echo more > parent.txt && git add parent.txt && git commit -qm 'of the parent' && touch ~/committed; sleep 60"
    use "$sub"
    committed() { local f; f="$(box sb_1 dir)/home/committed"; test -e "$f" || sudo -n test -e "$f"; }
    ok "the parent has committed in its box" until_true 30 committed
    ok "which is not here yet" sh -c "! git -C '$pwt' log --format=%s | grep -qx 'of the parent'"
    send "run: git merge -q -m merged \"\$(orchestra task parent-commit)\" && ls parent.txt part.txt"
    ok "it can merge the parent's last commit, from its box" answers "exit 0: parent.txt\\npart.txt" 60
    T="$parent"
    local before; before="$(tasks) $(sessions)"
    echo "do it" > "$HOME/elsewhere.md"
    "$BIN" task worker start --task "$T" --role implementer --brief "$HOME/elsewhere.md" --parallel --remote > "$HOME/worker" 2>&1 && check "a brief elsewhere is refused" no yes
    ok "a brief elsewhere is refused, with the reason" grep -q "must be a file in $docs: its box gets no other files" "$HOME/worker"
    check "and leaves nothing" "$(tasks) $(sessions)" "$before"
    no_secrets
}

test_promote() {
    echo "--- a worker on a Sailbox becomes a sub-task ---"
    start "begin"
    answers "[1] you said: begin" 40 || true
    local parent="$T" pwt="$WT" docs="$O/tasks/$T" there="~/.orchestra/tasks/$T"
    brief part.md
    worker part.md
    local id="$ID"
    check "a worker shares the card and the folder" "$T $WT" "$parent $pwt"
    answers "Your brief: $docs/part.md" 40 || true
    send "run: echo c > c.txt; git add .; git commit -qm c; echo loose > loose.txt; echo kept > ignored; echo line 0 > lines.txt; echo added >> $there/part.md; echo ready"
    answers "exit 0: ready" || true
    # Its agent writes from when the box is woken to be moved, after the last
    # save, until its host is stopped, a second later. HUP ends it between lines.
    send "run: trap s=1 HUP; n=0; while [ -z \"\$s\" ]; do sleep 0.2; [ -e ~/woken ] || continue; n=\$((n+1)); echo line \$n >> lines.txt; echo line \$n >> $there/part.md; done"
    ok "it is at work" until_true 20 says "run: trap"
    sail_do waking/1
    "$BIN" task worker promote "$S" --task "$T" --title Part > "$HOME/promoted" 2>&1 && check "promote works" 0 0 || check "promote works" "$(cat "$HOME/promoted")" 0
    use "$S"
    check "it has a card under its task" "$(tasks) $(sql "select parent_id from tasks where id='$T'")" "2 $parent"
    check "the same session" "$ID" "$id"
    check "in its own worktree and branch" "$WT $(field branch)" "$REPO/.orchestra/worktrees/$S worktree-$S"
    check "with its commit" "$(top "$WT")" c
    check "and its uncommitted files" "$(short "$WT")" "?? lines.txt,?? loose.txt"
    ok "the agent is told" answers "You are now a sub-task with your own card" 40
    ok "it goes on with its conversation" sh -c "tmux -L $ORCHESTRA_TMUX_SOCKET capture-pane -p -t '=$S:' | grep -q 'resumed after 3 messages'"
    check "in the same box" "$(sql "select count(*) from remote_boxes where session_id='$ID'")" 1
    sail_do waking/0
    send "run: pwd; cat loose.txt ignored; git branch --show-current; ls $there; tail -qn 1 lines.txt $there/part.md"
    local last; last="$(in_box "$WT/lines.txt" | tail -1)"
    ok "which has moved, with all its files and the last line of its brief" answers "[5] exit 0: $WT\\nloose\\nkept\\nworktree-$S\\npart.md\\n$last\\n$last" 30
    ok "its transcript here is the one in the box" until_true 20 same_log
    ok "it wrote on after the last save" test "${last#line }" -gt 0
    ok "what it wrote to its brief last is here" until_true 30 sh -c "tail -1 '$docs/part.md' | grep -qx '$last'"
    ok "and all before it" grep -qx added "$docs/part.md"
    ok "and in its worktree" until_true 30 sh -c "tail -1 '$WT/lines.txt' | grep -qx '$last'"
    local was; was="$(git -C "$pwt" rev-parse HEAD) $(short "$pwt")"
    send "run: echo d > d.txt; git add d.txt; git commit -qm d"
    ok "its next commit is on its branch" until_true 30 sh -c "git -C '$REPO' log -1 --format=%s 'worktree-$S' | grep -qx d"
    check "and changes nothing in the parent's folder" "$(git -C "$pwt" rev-parse HEAD) $(short "$pwt")" "$was"
    no_secrets
    local n; n="$(last_box)"
    "$BIN" task move done --task "$T" --said "test-cleanup rule" > "$HOME/moved" 2>&1 || cat "$HOME/moved"
    sql "update phase_transitions set created_at = created_at - 130 where task_id='$T'"
    ok "Done ends its box" until_true 40 is "$n" terminated
    ok "and removes its worktree" until_true 30 test ! -e "$WT"
    check "its branch stays" "$(git -C "$REPO" show "worktree-$S:d.txt" 2>&1)" d
    check "the parent's box runs on" "$(box sb_1 | sed 's/sleeping/running/')" running
    echo "--- a message to the chat of that Done sub-task ---"
    timeout 90 "$BIN" send "$S" "back again" > "$HOME/sent" 2>&1 || cat "$HOME/sent"
    ok "its agent goes on" answers "you said: back again" 40
    check "in its own worktree, on its branch" "$(field worktree_path) $(git -C "$WT" symbolic-ref --short HEAD 2>&1)" "$WT worktree-$S"
    ok "in a new box" test "$(last_box)" != "$n"
    send "run: pwd; cat d.txt loose.txt; ls $there; tail -1 $there/part.md"
    ok "which has its work and its brief" answers "exit 0: $WT\\nd\\nloose\\npart.md\\n$last" 30
    check "the parent's folder is as before" "$(git -C "$pwt" rev-parse HEAD) $(short "$pwt")" "$was"
}

test_promote_pi() {
    echo "--- a pi worker on a Sailbox becomes a sub-task ---"
    start "begin"
    answers "[1] you said: begin" 40 || true
    local parent="$T"
    brief part.md
    worker part.md --model pi:sail/zai-org/GLM-5.3
    LOG="$(pi_log 40)"
    ok "it answers" answers "Your brief: " 40
    send "run: echo one > one.txt; echo written"
    ok "and again" answers "[2] exit 0: written"
    "$BIN" task worker promote "$S" --task "$T" > "$HOME/promoted" 2>&1 || cat "$HOME/promoted"
    use "$S"
    LOG="$(pi_log)"
    check "it has a card" "$(tasks) $(sql "select parent_id from tasks where id='$T'")" "2 $parent"
    send "run: pwd; cat one.txt"
    ok "it goes on in its new folder" answers "[4] exit 0: $WT\\none" 40
    ok "its transcript here is the one in the box" until_true 20 same_log
    ok "every line of it is whole" python3 -c "import json; [json.loads(l) for l in open('$LOG')]"
    check "it names the new folder" "$(head -1 "$LOG" | python3 -c "import json,sys; print(json.load(sys.stdin)['cwd'])")" "$WT"
}

test_promote2() {
    echo "--- both sides changed a file, and the worker is promoted ---"
    start "begin"
    answers "[1] you said: begin" 40 || true
    local parent="$T" pwt="$WT" orch="$S" out
    brief part.md; brief other.md
    worker part.md
    local one="$S"
    answers "Your brief: " 40 || true
    send "run: sleep 2; echo theirs > both.txt; echo written"
    echo ours > "$pwt/both.txt"
    ok "its work is kept aside" until_true 40 sh -c "'$BIN' remote list | grep -q 'not in the worktree'"
    "$BIN" task worker promote "$S" --task "$T" > "$HOME/promoted" 2>&1 || cat "$HOME/promoted"
    use "$S"
    check "the new worktree has the box's version" "$(cat "$WT/both.txt" 2>&1)" theirs
    check "the old folder keeps its own" "$(cat "$pwt/both.txt")" ours
    ok "nothing is left aside" sh -c "! '$BIN' remote list | grep -q 'not in the worktree'"
    echo "--- a promote whose save fails ---"
    T="$parent"
    worker other.md
    answers "Your brief: " 40 || true
    sail_do refuse/fetch/1000
    send "run: echo last > last.txt; echo saved"
    answers "exit 0: saved" || true
    local before; before="$(tasks) $T $WT"
    "$BIN" task worker promote "$S" --task "$T" > "$HOME/promoted" 2>&1 && check "it is refused" no yes
    ok "it says why" grep -q "the work in its Sailbox could not be saved" "$HOME/promoted"
    use "$S"
    check "card and folder are as before" "$(tasks) $T $WT" "$before"
    ok "and the agent runs" send "still there?"
    ok "and answers" answers "you said: still there?" 30
    sail_do refuse/fetch/0
    echo "--- a worker is promoted from the parent's box ---"
    local two="$S"
    use "$orch"
    send "run: orchestra task worker promote $one"
    ok "not one that is no worker of the task" answers "$one is not a worker of this task" 30
    send "run: orchestra task worker promote $two"
    ok "its own worker, on the second try" answers "Promoted $two to sub-task" 60
    use "$two"
    check "which has a card" "$(tasks) $(sql "select parent_id from tasks where id='$T'")" "3 $parent"
    check "and its work" "$(cat "$WT/last.txt" 2>&1)" last
    echo "--- its brief changes here during the promote ---"
    T="$parent"
    brief late.md
    worker late.md
    answers "Your brief: " 40 || true
    local late="$O/tasks/$parent/late.md"
    sail_do waking/3
    "$BIN" task worker promote "$S" --task "$T" > "$HOME/promoted" 2>&1 & local job=$!
    # The card is there once the last files of the box are: now it is stopped or moves.
    ok "it gets a card" until_true 40 sh -c "[ \"\$(sqlite3 '$DB' 'select count(*) from tasks')\" = 4 ]"
    echo "from here" >> "$late"
    wait "$job" || cat "$HOME/promoted"
    sail_do waking/0
    use "$S"
    send "run: tail -1 ~/.orchestra/tasks/$parent/late.md"
    ok "the change is in its box" answers "exit 0: from here" 40
    check "and still here" "$(tail -1 "$late")" "from here"
}

no_secrets() {
    tmux capture-pane -p -S - -t "=$S:" > "$HOME/pane" 2>/dev/null || true
    check "no secret in the pane or the logs" "$(grep -rlE XYZZY "$HOME/pane" "$HOME/started" "$O/logs" "$O/remote" 2>/dev/null || true)" ""
    check "no secret in the box" "$(grep -rl XYZZY "$BOXES" 2>/dev/null || true)" ""
}

part="$1"
"test_$part"
echo "$part: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
