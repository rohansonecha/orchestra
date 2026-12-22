#!/bin/bash
# tests/agent_env.sh — an agent gets its own part of ~/.orchestra/env, and
# neither its pane nor the tmux server gets any of it. Runs the real binary
# against a fake claude and a fake pi, on a private tmux socket and a temp HOME.
set -euo pipefail
TESTS="$(cd "$(dirname "$0")" && pwd)"
BIN="$(realpath "${BIN:-$TESTS/../tui/target/debug/orchestra}")"
source "$TESTS/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
# This shell may itself be an agent's, with real settings.
unset CLAUDE_CODE_SESSION_ID PI_CODING_AGENT_DIR
unset SAIL_API_KEY LINEAR_TOKEN ORCHESTRA_PROVIDER ORCHESTRA_MODEL

mkdir -p "$HOME/bin" "$HOME/proj" "$HOME/.orchestra" "$HOME/.pi/agent"
cat > "$HOME/.orchestra/env" <<'EOF2'
export PATH="$HOME/bin:$PATH"
export SAIL_API_KEY=fake-sail
LINEAR_TOKEN=fake-linear
ORCHESTRA_PROVIDER=sail
ORCHESTRA_MODEL=m1
EOF2
cat > "$HOME/.pi/agent/models.json" <<'EOF2'
{"providers": {"sail": {"baseUrl": "http://127.0.0.1:9", "apiKey": "!printf %s \"$SAIL_API_KEY\"", "models": []}}}
EOF2
# What a fake agent was started with, then a screen that looks ready.
cat > "$HOME/bin/claude" <<'EOF2'
#!/bin/bash
[ "${1:-}" != agents ] || { echo "[]"; exit 0; }
me="$(basename "$0")"
printf '%s\n' "$@" > "$HOME/$me.args"
env > "$HOME/$me.env.part" && mv "$HOME/$me.env.part" "$HOME/$me.env"
printf '%s\n' "fake $me" "? for shortcuts" "0%/200k"
sleep 600
EOF2
cp "$HOME/bin/claude" "$HOME/bin/pi"
chmod +x "$HOME/bin/claude" "$HOME/bin/pi"

PASS=0; FAIL=0
check() { # check <name> <got> <want>
    if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "  PASS: $1"
    else FAIL=$((FAIL+1)); echo "  FAIL: $1: got '$2', want '$3'"; fi
}
# How many lines of the environment on stdin set one of the names given.
sets() { grep -cE "^($1)=" || true; }
SECRETS="SAIL_API_KEY|LINEAR_TOKEN"

start() { # start <claude|pi> <session id>
    mkdir -p "$HOME/.orchestra/sessions/fake-$1"
    cat > "$HOME/.orchestra/sessions/fake-$1/state.json" <<EOF2
{"name":"fake-$1","prompt":"old","worktree_path":"$HOME/proj","created_at":1,"last_activity":1,"state":"Completed","id":"$2","backend":"$1"}
EOF2
    "$BIN" resume "fake-$1" > "$HOME/$1.out" 2>&1 || { echo "resume fake-$1 failed:"; cat "$HOME/$1.out"; }
    local end=$(($(date +%s) + 30))
    until [ -e "$HOME/$1.env" ]; do
        [ "$(date +%s)" -lt "$end" ] || { echo "$1 did not start"; tmux capture-pane -p -t "=fake-$1:" || true; exit 1; }
        sleep 0.2
    done
}
pane_env() { tr '\0' '\n' < "/proc/$(tmux display-message -p -t "=fake-$1:" '#{pane_pid}')/environ"; }

# As if the shell that starts the tmux server had sourced the file.
export SAIL_API_KEY=fake-sail
start claude aaaaaaaa-1111-2222-3333-444444444444
start pi bbbbbbbb-1111-2222-3333-444444444444
check "claude: orchestra's settings" "$(sets ORCHESTRA_MODEL < "$HOME/claude.env")" 1
check "claude: no other tool's keys" "$(sets "$SECRETS" < "$HOME/claude.env")" 0
check "pi: its provider's key" "$(grep '^SAIL_API_KEY=' "$HOME/pi.env" || true)" "SAIL_API_KEY=fake-sail"
check "pi: no other tool's keys" "$(sets LINEAR_TOKEN < "$HOME/pi.env")" 0
check "pi: provider and model from the file" \
    "$(paste -sd' ' "$HOME/pi.args" | grep -o -- '--provider sail --model m1' || true)" "--provider sail --model m1"
check "tmux server: no keys" "$(tmux show-environment -g | sets "$SECRETS")" 0
for a in claude pi; do
    check "$a: pane environment was read" "$(pane_env "$a" | sets HOME)" 1
    check "$a: no keys in its pane" "$(pane_env "$a" | sets "$SECRETS")" 0
done
echo "agent_env: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
