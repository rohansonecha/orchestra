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
chmod +x "$HOME/bin/claude"
export PATH="$HOME/bin:$PATH"
printf 'PATH=%q\n' "$PATH" > "$HOME/.orchestra/env"
echo '{"default_backend":"claude"}' > "$CONFIG"
echo box > "$HOME/fake-mode"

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
# becomes <name> <command...>: the command succeeds within 10 seconds.
becomes() { local name="$1"; shift; check "$name" "$(until_true 10 "$@" && echo yes || echo no)" yes; }
session() { # session <name> <id> <created_at>: a stopped Claude session
    mkdir -p "$SESSIONS/$1"
    cat > "$SESSIONS/$1/state.json" <<EOS
{"name":"$1","title":"$1","prompt":"old","worktree_path":"$PROJ","created_at":$3,"last_activity":$3,"state":"Completed","id":"$2","external_id":"$2","backend":"claude"}
EOS
    local transcript="$HOME/.claude/projects/$(sed 's#[^A-Za-z0-9-]#-#g' <<<"$PROJ")/$2.jsonl"
    mkdir -p "$(dirname "$transcript")"
    cat > "$transcript" <<EOS
{"type":"user","uuid":"u0","timestamp":"2026-12-01T00:00:00.000Z","sessionId":"$2","cwd":"$PROJ","message":{"role":"user","content":"old"}}
EOS
}
screen() { tmux capture-pane -p -t "=$1:"; }
shows() { grep -qF -- "$2" <<<"$(screen "$1")"; }
# lists <window> <session> [text]: its row in the list, and `text` in that row.
lists() { screen "$1" | grep -E "^ [^ ] $2 " | grep -qF -- "${3:-}"; }
drops() { ! lists "$@"; }
lacks() { ! shows "$1" "$2"; }
key() { local w="$1"; shift; tmux send-keys -t "=$w:" "$@"; }
# command_in <window> <text>: typed into the prompt, then Enter.
command_in() { key "$1" -l "$2"; until_true 10 shows "$1" "$2" || true; key "$1" Enter; }
window() { # window <name>: an open board on the Sessions list
    tmux new-session -d -s "$1" -x 160 -y 40 -c "$PROJ" "$BIN"
    until_true 20 shows "$1" "orchestra · kanban" || true
    key "$1" Tab
    until_true 20 shows "$1" gamma || true
}
gone() { [ ! -e "$1" ]; }
config_is() { jq -e "$1" "$CONFIG" > /dev/null 2>&1; }

BETA=bbbbbbbb-1111-2222-3333-444444444444
session alpha aaaaaaaa-1111-2222-3333-444444444444 3
session beta "$BETA" 2
session gamma cccccccc-1111-2222-3333-444444444444 1
window win-a
window win-b

echo "--- a session deleted in the other window ---"
for _ in 1 2 3 4; do
    key win-a C-x
    until_true 2 shows win-a "to DELETE 'beta'" && break
    key win-a Down
done
check "delete: beta is selected in win-a" "$(has "to DELETE 'beta'" "$(screen win-a)")" yes
key win-a Escape
key win-b C-x
until_true 5 shows win-b "to DELETE 'alpha'" || true
check "delete: alpha is selected in win-b" "$(has "to DELETE 'alpha'" "$(screen win-b)")" yes
key win-b C-x
becomes "delete: alpha's files are gone" gone "$SESSIONS/alpha"
becomes "delete: win-a drops alpha" drops win-a alpha
becomes "delete: win-a keeps beta" lists win-a beta
becomes "delete: win-a keeps gamma" lists win-a gamma
until_true 5 lacks win-a "to DELETE 'beta'" || true
key win-a C-x
becomes "delete: beta is still selected in win-a" shows win-a "to DELETE 'beta'"
key win-a Escape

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
STATE="$SESSIONS/beta/state.json"
model_is() { [ "$(jq -r .model "$STATE" 2>/dev/null)" = "$1" ]; }
exec 9>"$LOCK"
flock -n 9
command_in win-a "/switch claude:opus"
becomes "switch: win-a refuses" shows win-a "already switching in another window"
check "switch: the model is unchanged" "$(jq -r .model "$STATE")" null
flock -u 9; exec 9>&-
command_in win-a "/switch claude:opus"
becomes "switch: the model is saved" model_is opus
becomes "switch: beta runs" tmux has-session -t =beta
becomes "switch: win-b shows the model" lists win-b beta opus
becomes "switch: the lock is free again" flock -n "$LOCK" true

echo "two_windows: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
