#!/bin/bash
# tests/remote.sh — an agent on a Sailbox, from start to end, without Sail:
# tests/lib/fake_sail.py makes a "box" out of Linux namespaces and runs
# tests/lib/fake_claude.py in it. Everything of orchestra is real.
# Linux only; needs root, sudo without a password, or user namespaces.
#   bash tests/remote.sh              every part, at the same time
#   bash tests/remote.sh life lost    only these
#   bash tests/remote.sh --list       the names of the parts
set -euo pipefail
PARTS="life calls link lost done"
[ "${1:-}" != --list ] || { echo "$PARTS"; exit 0; }
TESTS="$(cd "$(dirname "$0")" && pwd)"
BIN="${BIN:-$TESTS/../tui/target/debug/orchestra}"
BIN="$(realpath "$BIN")"

if [ $# -ne 1 ]; then
    # Each part has its own HOME, tmux server and Sail.
    out="$(mktemp -d)"; trap 'rm -rf "$out"' EXIT
    [ $# -gt 0 ] || set -- $PARTS
    for p in "$@"; do BIN="$BIN" bash "$0" "$p" > "$out/$p" 2>&1 & echo $! > "$out/$p.pid"; done
    bad=0
    for p in "$@"; do wait "$(cat "$out/$p.pid")" || bad=1; cat "$out/$p"; done
    exit $bad
fi

source "$TESTS/lib/tmux-isolation.sh"
export LC_ALL=C.UTF-8
unset CLAUDE_CODE_SESSION_ID SUBQ_API_KEY SAIL_API_KEY SAILBOX_ID GH_TOKEN GITHUB_TOKEN CLAUDE_CODE_OAUTH_TOKEN
SAIL_PID=""
cleanup() {
    # Its boxes first: they hold mounts under HOME.
    if [ -n "$SAIL_PID" ]; then kill "$SAIL_PID" 2>/dev/null || true; wait "$SAIL_PID" 2>/dev/null || true; fi
    orch_test_cleanup
    rm -rf "$BOXES"
}
BOXES="$(mktemp -d)"
trap cleanup EXIT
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
chmod +x "$HOME/bin/claude"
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

FAKE_SAIL_KEY=$KEY python3 "$TESTS/lib/fake_sail.py" "$BOXES" "$TESTS/lib/fake_claude.py" > "$HOME/sail.port" 2> "$HOME/sail.err" &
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
    echo "  --- link: $(printf '{"cmd":"status"}\n' | python3 -c "
import socket, sys
s = socket.socket(socket.AF_UNIX); s.settimeout(3); s.connect('$O/remote/$ID/link.sock')
s.sendall(sys.stdin.buffer.read()); print(s.recv(4096).decode().strip())" 2>&1 | tail -1)"
    echo "  --- outbox"; sql "select kind, state, error, tried_at, substr(text, 1, 60) from outbox"; tail -4 "$O/logs/watch.log" 2>/dev/null || true
    echo "  --- remote.log"; tail -15 "$O/logs/remote.log" 2>/dev/null || true
    echo "  --- sail"; tail -5 "$HOME/sail.err"; sail log | tail -5
}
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
is() { [ "$(box "$1")" = "$2" ]; }
sql() { sqlite3 -cmd '.timeout 5000' "$DB" "$1"; }
state() { sql "select state from remote_boxes where session_id='$ID' order by rowid desc limit 1"; }
S=""
start() { # start <prompt> [options]: sets S (session), ID, WT, T (task), LOG
    local prompt="$1"; shift
    ( cd "$REPO" && "$BIN" spawn --remote --model claude:haiku --title "${TITLE:-Job}" "$@" "$prompt" ) > "$HOME/started" || { cat "$HOME/started"; return 1; }
    S="$(sed -n 's/^Started [a-z-]* "[^"]*" (\([^)]*\)).*/\1/p' "$HOME/started")"
    ID="$(field id)"; WT="$(field worktree_path)"
    T="$(sql "select task_id from task_sessions where session_id='$ID'")"
    LOG="$HOME/.claude/projects/$(sed 's#[^A-Za-z0-9]#-#g' <<<"$WT")/$ID.jsonl"
}
field() { python3 -c "import json,sys; print(json.load(open('$O/sessions/$S/state.json')).get('$1'))"; }
send() { timeout 40 "$BIN" send "$S" "$1" > "$HOME/sent" 2>&1; }
says() { grep -qF -- "$1" "$LOG" 2>/dev/null; } # in the transcript here
answers() { until_true "${2:-20}" says "$1"; }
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
    ok "a commit reaches the worktree" until_true 20 test -f "$WT/new.txt"
    check "with its message" "$(git -C "$WT" log -1 --format=%s)" "from the box"
    ok "an uncommitted change too" grep -q more "$WT/file"
    ok "and an untracked file" test -f "$WT/loose.txt"
    ok "but no ignored one" test ! -e "$WT/ignored"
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
    start "begin"
    answers "[1] you said: begin" 40 || true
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

test_lost() {
    echo "--- the box is lost ---"
    start "begin"
    answers "[1] you said: begin" 40 || true
    send "run: echo kept > kept.txt && git add . && git commit -qm kept && echo loose > loose.txt"
    ok "its work is saved" until_true 20 test -f "$WT/loose.txt"
    sail_do reboot/sb_1
    ok "a box that started again without its processes answers" send "after a reboot"
    ok "with its conversation" answers "[3] you said: after a reboot" 40
    sail_do lose/sb_1
    ok "there is a new box" until_true 40 sh -c "curl -s $ORCHESTRA_SAIL_API/_test/state | grep -q '\"sb_2\"'"
    ok "which tells the agent" answers "Your Sailbox was lost and replaced" 40
    send "run: cat kept.txt loose.txt; git log -1 --format=%s"
    ok "it has the work" answers "kept\\nloose\\nkept" 30
    ok "and the conversation" grep -q '\[5\] exit 0' "$LOG"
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
    SAILBOX_ID=sb_5 "$BIN" remote sweep > "$HOME/swept"
    check "an orphan ends; a young, a foreign, the own and a used box do not" \
        "$(for b in 1 2 3 4 5; do box sb_$b; done | tr '\n' ' ')" "running terminated running running running "
    ok "remote list shows the box" sh -c "'$BIN' remote list | grep -q 'sb_1  running'"
    send "run: echo late > late.txt"
    answers "[3] exit 0" || true
    # The phone page's board.
    local port; port="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
    "$BIN" serve "127.0.0.1:$port" > "$HOME/serve" 2>&1 & local serve=$!
    ok "the phone page shows the box" until_true 10 sh -c "curl -s http://127.0.0.1:$port/api/board | python3 -c \"
import json, sys
t = json.load(sys.stdin)['tasks'][0]
assert t['remote']['box'] == t['agents'][0]['remote']['box'] == 'sb_1'\" 2>/dev/null"
    kill $serve
    "$BIN" task move done --task "$T" --said "test-cleanup rule" > "$HOME/moved" 2>&1 || cat "$HOME/moved"
    # The board cleans up two minutes after the move.
    sql "update phase_transitions set created_at = created_at - 130"
    tmux new-session -d -s board -x 200 -y 50 -c "$HOME" "exec $BIN"
    ok "Done ends the box" until_true 40 is sb_1 terminated
    ok "and removes the worktree" until_true 20 test ! -e "$WT"
    local branch; branch="$(field branch)"
    check "the branch has the commit" "$(git -C "$REPO" show "$branch:c.txt" 2>&1)" committed
    check "and what was not committed" "$(git -C "$REPO" show "$branch:late.txt" 2>&1)" late
    check "remote list is empty" "$("$BIN" remote list)" "No session has a Sailbox."
    ok "the secrets are taken back" until_true 30 sh -c "curl -s $ORCHESTRA_SAIL_API/_test/state | grep -q '\"secrets\": \[\]'"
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
