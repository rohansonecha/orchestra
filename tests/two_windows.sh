#!/bin/bash
# tests/two_windows.sh — two open boards and other processes change the same
# sessions and settings. Runs on a private tmux server and a temp HOME
# (tests/lib/tmux-isolation.sh).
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

SESSIONS="$HOME/.orchestra/sessions"
CONFIG="$HOME/.orchestra/config.json"
PROJ="$HOME/proj"
mkdir -p "$HOME/bin" "$PROJ" "$SESSIONS" "$HOME/.orchestra/locks"
cat > "$HOME/bin/claude" <<EOS
#!/bin/bash
exec -a claude python3 "$TESTS/lib/fake-claude.py" "\$@"
EOS
cat > "$HOME/bin/codex" <<'EOS'
#!/bin/bash
printf 'fake codex\n%s\nready\n' "$*"
exec sleep 600
EOS
chmod +x "$HOME/bin/claude" "$HOME/bin/codex"
export PATH="$HOME/bin:$PATH"
printf 'PATH=%q\n' "$PATH" > "$HOME/.orchestra/env"
echo '{"default_backend":"claude"}' > "$CONFIG"
echo box > "$HOME/fake-mode"

TRANSCRIPTS="$HOME/.claude/projects/$(sed 's#[^A-Za-z0-9-]#-#g' <<<"$PROJ")"

PASS=0; FAIL=0
check() { # check <name> <got> <want>
    if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "  PASS: $1"
    else FAIL=$((FAIL+1)); echo "  FAIL: $1: got '$2', want '$3'"; fi
}
has() { grep -qF -- "$1" <<<"$2" && echo yes || echo "no: $2"; }
until_true() { # until_true <seconds> <command...>
    local end=$(($(date +%s) + $1)); shift
    until "$@"; do [ "$(date +%s)" -lt "$end" ] || return 1; sleep 0.2; done
}
# becomes <name> <command...>: the command succeeds within 20 seconds.
becomes() { local name="$1"; shift; check "$name" "$(until_true 20 "$@" && echo yes || echo no)" yes; }
session() { # session <name> <id> <created_at>: a stopped Claude session
    mkdir -p "$SESSIONS/$1"
    cat > "$SESSIONS/$1/state.json" <<EOS
{"name":"$1","title":"$1","prompt":"old","worktree_path":"$PROJ","created_at":$3,"last_activity":$3,"state":"Completed","id":"$2","external_id":"$2","backend":"claude"}
EOS
    mkdir -p "$TRANSCRIPTS"
    cat > "$TRANSCRIPTS/$2.jsonl" <<EOS
{"type":"user","uuid":"u0","timestamp":"2026-12-01T00:00:00.000Z","sessionId":"$2","cwd":"$PROJ","message":{"role":"user","content":"old"}}
EOS
}
screen() { tmux capture-pane -p -t "=$1:" 2>/dev/null; }
shows() { grep -qF -- "$2" <<<"$(screen "$1")"; }
# lists <window> <session> [text]: its row in the list, and `text` in that row.
lists() { screen "$1" | grep -E "^ [^ ] $2 " | grep -qF -- "${3:-}"; }
drops() { ! lists "$@"; }
key() { local w="$1"; shift; tmux send-keys -t "=$w:" "$@"; }
# command_in <window> <text>: typed into the prompt, then Enter.
command_in() { key "$1" -l "$2"; until_true 10 shows "$1" "$2" || true; key "$1" Enter; }
window() { # window <name> [command]: an open board on the Sessions list
    tmux new-session -d -s "$1" -x 160 -y 40 -c "$PROJ" "${2:-$BIN}"
    until_true 20 shows "$1" "orchestra · kanban" || true
    key "$1" Tab
    until_true 20 shows "$1" beta || true
}
# selects <window> <session>: move down to it; Ctrl+X once names the selected one.
selects() {
    for _ in 1 2 3 4 5 6; do
        key "$1" C-x
        until_true 20 answered "$1" || return 1
        shows "$1" "to DELETE '$2'" && return
        disarm "$1"
        key "$1" Down
    done
    return 1
}
# What Ctrl+X says on a session, or on the header of a group; any other key
# takes it off the screen.
answered() { grep -qE "to DELETE '|sessions to delete" <<<"$(screen "$1")"; }
unanswered() { ! answered "$1"; }
disarm() { key "$1" Escape; until_true 20 unanswered "$1" || true; }
gone() { [ ! -e "$1" ]; }
config_is() { jq -e "$1" "$CONFIG" > /dev/null 2>&1; }

BETA=bbbbbbbb-1111-2222-3333-444444444444
session alpha aaaaaaaa-1111-2222-3333-444444444444 3
session beta "$BETA" 2
session gamma cccccccc-1111-2222-3333-444444444444 1
window win-a
window win-b

echo "--- a session deleted in the other window ---"
selects win-a beta || true
check "delete: beta is selected in win-a" "$(has "to DELETE 'beta'" "$(screen win-a)")" yes
disarm win-a
key win-b C-x
until_true 20 shows win-b "to DELETE 'alpha'" || true
check "delete: alpha is selected in win-b" "$(has "to DELETE 'alpha'" "$(screen win-b)")" yes
key win-b C-x
becomes "delete: alpha's files are gone" gone "$SESSIONS/alpha"
becomes "delete: win-a drops alpha" drops win-a alpha
becomes "delete: win-a keeps beta" lists win-a beta
becomes "delete: win-a keeps gamma" lists win-a gamma
key win-a C-x
becomes "delete: beta is still selected in win-a" shows win-a "to DELETE 'beta'"
disarm win-a

echo "--- a session deleted by another program ---"
rm -rf "$SESSIONS/gamma"
becomes "rm: win-a drops gamma" drops win-a gamma
becomes "rm: win-b drops gamma" drops win-b gamma
becomes "rm: win-a keeps beta" lists win-a beta
becomes "rm: win-b keeps beta" lists win-b beta

echo "--- settings changed in both windows ---"
command_in win-b "/backend codex"
becomes "settings: win-b saves codex" config_is '.default_backend == "codex"'
becomes "settings: win-a shows codex" shows win-a "⏵ Codex"
key win-a C-p
becomes "settings: win-a saves the pin" config_is ".pinned == [\"session:$BETA\"]"
check "settings: codex is still saved" "$(jq -r .default_backend "$CONFIG")" codex

echo "--- a session another process is switching ---"
LOCK="$HOME/.orchestra/locks/switch-$BETA.lock"
saved() { jq -r "$2" "$SESSIONS/$1/state.json" 2>/dev/null; } # saved <session> <filter>
saved_is() { [ "$(saved "$1" "$2")" = "$3" ]; }
exec 9>"$LOCK"
flock -n 9
command_in win-a "/switch claude:opus"
becomes "switch: win-a refuses" shows win-a "already switching in another window"
check "switch: the model is unchanged" "$(saved beta .model)" null
flock -u 9; exec 9>&-
command_in win-a "/switch claude:opus"
becomes "switch: the model is saved" saved_is beta .model opus
becomes "switch: beta runs" tmux has-session -t =beta
becomes "switch: win-b shows the model" lists win-b beta opus
becomes "switch: the lock is free again" flock -n "$LOCK" true

echo "--- a session is open while another one is switched ---"
DELTA=dddddddd-1111-2222-3333-444444444444
session delta "$DELTA" 4
# Long, so the switch is still running when beta is opened.
python3 - "$TRANSCRIPTS/$DELTA.jsonl" "$DELTA" "$PROJ" <<'EOS'
import json, sys
path, sid, cwd = sys.argv[1:]
with open(path, "a") as f:
    for i in range(1, 60001):
        role = "user" if i % 2 == 0 else "assistant"
        content = f"message {i}" if role == "user" else [{"type": "text", "text": f"message {i}"}]
        f.write(json.dumps({"type": role, "uuid": f"u{i}", "parentUuid": f"u{i-1}",
            "timestamp": "2026-12-01T00:00:00.000Z", "sessionId": sid, "cwd": cwd,
            "message": {"role": role, "content": content}}) + "\n")
EOS
# Without TMUX, or `tmux attach` refuses to run inside the test's own tmux.
window win-c "env -u TMUX $BIN"
LOCK="$HOME/.orchestra/locks/switch-$DELTA.lock"
lock_free() { flock -n "$LOCK" true; }
is_open() { [ -n "$(tmux list-clients -t =beta 2>/dev/null)" ]; }
becomes "open: win-c lists beta as ready" lists win-c beta Ready
selects win-c delta || true
disarm win-c
command_in win-c "/switch codex"
becomes "open: the switch of delta starts" shows win-c "Switching delta"
# beta is pinned: above delta and the header of the group Sessions.
key win-c Up Up
key win-c Enter
becomes "open: beta is open in win-c" is_open
check "open: delta is still being switched" "$(lock_free && echo no || echo yes)" yes
becomes "open: the lock becomes free" lock_free
check "open: delta is saved on codex" "$(saved delta .backend)" codex
becomes "open: delta runs codex" shows delta "fake codex"
check "open: beta is still open" "$(is_open && echo yes || echo no)" yes
tmux detach-client -s =beta || true
becomes "open: win-c shows codex" lists win-c delta Codex

echo "--- a rename right after a switch elsewhere ---"
session zeta eeeeeeee-1111-2222-3333-444444444444 5
becomes "rename: win-a lists zeta" lists win-a zeta
selects win-a zeta || true
disarm win-a
key win-a C-r
until_true 20 shows win-a "enter to save" || true
key win-a -l " two"
until_true 20 shows win-a "zeta two" || true
jq '.backend = "codex" | .model = "gpt-6" | .external_id = "thread-1"' \
    "$SESSIONS/zeta/state.json" > "$HOME/zeta.json"
mv "$HOME/zeta.json" "$SESSIONS/zeta/state.json"
key win-a Enter
becomes "rename: the title is saved" saved_is zeta .title "zeta two"
check "rename: the switch is kept" "$(saved zeta '"\(.backend) \(.model) \(.external_id)"')" "codex gpt-6 thread-1"

echo "--- Enter on a session deleted a moment ago ---"
session eta ffffffff-1111-2222-3333-444444444444 6
becomes "enter: win-a lists eta" lists win-a eta
selects win-a eta || true
check "enter: eta is selected" "$(has "to DELETE 'eta'" "$(screen win-a)")" yes
disarm win-a
rm -rf "$SESSIONS/eta"; key win-a Enter
becomes "enter: win-a drops eta" drops win-a eta
check "enter: no agent was started" "$(tmux has-session -t =eta 2>/dev/null && echo yes || echo no)" no
check "enter: no ready marker is left" "$(gone "$SESSIONS/eta.ready" && echo yes || echo no)" yes

echo "--- both windows stop the same idle session ---"
for w in win-a win-b win-c beta delta; do tmux kill-session -t "=$w" 2>/dev/null || true; done
IOTA=99999999-1111-2222-3333-444444444444
STOPS="$HOME/.orchestra/logs/suspend.log"
stops() { grep -c "session=iota " "$STOPS" 2>/dev/null || true; }
session iota "$IOTA" 7
touch -d 2026-12-01 "$TRANSCRIPTS/$IOTA.jsonl"
"$BIN" resume iota > /dev/null
# Without its ready marker the boards ask for iota's age for another reason too.
becomes "stop: iota is ready" test -e "$SESSIONS/iota.ready"
# win-late's tmux: once iota is old enough to stop, its age is handed over only
# after win-first has stopped iota. So win-late decides on an old answer.
mkdir "$HOME/late"
cat > "$HOME/late/tmux" <<EOS
#!/bin/bash
out="\$("$(type -P tmux)" "\$@")"; rc=\$?
if [[ "\$*" == *"-t =iota: #{session_created}" && -n "\$out" ]] && [ \$((\$(date +%s) - out)) -ge 10 ]; then
    for _ in {1..300}; do
        jq -e .stopped "$SESSIONS/iota/state.json" > /dev/null 2>&1 && break
        sleep 0.2
    done
    flock "$HOME/.orchestra/locks/deliver-iota.lock" true
    touch "$HOME/late-answer"
fi
[ -z "\$out" ] || printf '%s\n' "\$out"
exit \$rc
EOS
chmod +x "$HOME/late/tmux"
# win-late opens first, so its idle clock is the older one.
window win-late "PATH=$HOME/late:$PATH ORCHESTRA_TEST_SUSPEND_SECS=10 $BIN"
sleep 2
window win-first "ORCHESTRA_TEST_SUSPEND_SECS=10 $BIN"
until_true 60 test -e "$HOME/late-answer" || true
check "stop: win-late decided on an old answer" "$([ -e "$HOME/late-answer" ] && echo yes || echo no)" yes
# It takes keys again once it is past the stop.
key win-late C-x
becomes "stop: win-late goes on" answered win-late
check "stop: iota is stopped" "$(tmux has-session -t =iota 2>/dev/null && echo yes || echo no)" no
check "stop: logged once" "$(stops)" 1

echo "two_windows: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
