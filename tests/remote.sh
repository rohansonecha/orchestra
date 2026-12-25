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
    echo "  --- link: $(printf '{"cmd":"status"}\n' | python3 -c "
import socket, sys
s = socket.socket(socket.AF_UNIX); s.settimeout(3); s.connect('$O/remote/$ID/link.sock')
s.sendall(sys.stdin.buffer.read()); print(s.recv(4096).decode().strip())" 2>&1 | tail -1)"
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
send() { "$BIN" send "$S" "$1" > "$HOME/sent" 2>&1; }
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

no_secrets() {
    tmux capture-pane -p -S - -t "=$S:" > "$HOME/pane" 2>/dev/null || true
    check "no secret in the pane or the logs" "$(grep -rlE XYZZY "$HOME/pane" "$HOME/started" "$O/logs" "$O/remote" 2>/dev/null || true)" ""
    check "no secret in the box" "$(grep -rl XYZZY "$BOXES" 2>/dev/null || true)" ""
}

part="$1"
"test_$part"
echo "$part: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
