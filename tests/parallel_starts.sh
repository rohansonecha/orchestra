#!/bin/bash
# tests/parallel_starts.sh — tasks started at the same time on an empty HOME
# all get their agent at once: none finds ~/.orchestra/bin/orchestra still open
# for writing ("Text file busy"), which costs it a 30 s retry. Runs the real
# server with a fake Claude Code, on a private tmux socket and a temp HOME.
# Takes about 10 seconds.
#   bash tests/parallel_starts.sh
set -euo pipefail
TESTS="$(cd "$(dirname "$0")" && pwd)"
BIN="$(realpath "${BIN:-$TESTS/../tui/target/debug/orchestra}")"
source "$TESTS/lib/tmux-isolation.sh"
SERVE=""
cleanup() { [ -z "$SERVE" ] || kill "$SERVE" 2>/dev/null || true; orch_test_cleanup; }
trap cleanup EXIT
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
export LC_ALL=C.UTF-8
# This shell may itself be an agent's, with real settings.
unset CLAUDE_CODE_SESSION_ID SUBQ_API_KEY ORCHESTRA_WORK_REPO

N=8
ROUNDS=2
REPO="$HOME/repo"
mkdir -p "$HOME/bin" "$HOME/started" "$HOME/.orchestra" "$REPO"
cat > "$HOME/bin/claude" <<'EOF2'
#!/bin/bash
case "${1:-}" in -p) exit 1 ;; agents) echo "[]"; exit 0 ;; esac
touch "$HOME/started/$$"
printf '%s\n' a b c d
exec sleep 600
EOF2
chmod +x "$HOME/bin/claude"
export PATH="$HOME/bin:$PATH"
printf 'PATH=%q\n' "$PATH" > "$HOME/.orchestra/env"
TOKEN="$(printf '0123456789abcdef%.0s' 1 2 3 4)"
(umask 077; echo "$TOKEN" > "$HOME/.orchestra/web-token")
git -C "$REPO" init -q -b main
git -C "$REPO" -c user.name=t -c user.email=t@example.com commit -q --allow-empty -m init

PORT="$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')"
"$BIN" serve "127.0.0.1:$PORT" > "$HOME/serve.log" 2>&1 &
SERVE=$!
api() { # api <method> <path> <body>: prints the answer, also of a refusal
    curl -sS --fail-with-body -m 40 -X "$1" -H "Authorization: Bearer $TOKEN" -d "$3" "http://127.0.0.1:$PORT/api/v2/$2"
}
for _ in $(seq 50); do
    ! curl -sf -o /dev/null "http://127.0.0.1:$PORT/manifest.json" || break
    sleep 0.2
done
api PUT default-model '{"model":"claude:opus"}' > /dev/null
api POST projects '{"name":"web","repo":"~/repo"}' > /dev/null
[ ! -e "$HOME/.orchestra/bin/orchestra" ] || { echo "FAIL: the copy exists before the first start"; exit 1; }

# Each round starts with no copy, as on a new install.
for round in $(seq "$ROUNDS"); do
    rm -rf "$HOME/.orchestra/bin" "$HOME/started"; mkdir "$HOME/started"
    posts=()
    for i in $(seq "$N"); do
        api POST tasks '{"project":"web","text":"t","title":"t'"$round-$i"'","msg_id":"start-'"$round-$i"'"}' > "$HOME/answer-$i" 2>&1 &
        posts+=($!)
    done
    refused=0
    for i in $(seq "$N"); do
        wait "${posts[i - 1]}" || { refused=1; echo "FAIL: round $round: start $i was refused: $(cat "$HOME/answer-$i")"; }
    done
    [ "$refused" = 0 ] || { cat "$HOME/serve.log"; exit 1; }
    # A failed agent starts again only after 30 s.
    for _ in $(seq 30); do
        [ "$(ls "$HOME/started" | wc -l)" -lt "$N" ] || break
        sleep 0.5
    done
    got="$(ls "$HOME/started" | wc -l)"
    screens="$(for s in $(tmux list-sessions -F '#{session_name}'); do
        echo "--- $s"; tmux capture-pane -p -t "=$s:" | grep . || true
    done)"
    if [ "$got" -ne "$N" ] || grep -q "Text file busy" <<<"$screens"; then
        echo "FAIL: round $round: $got of $N agents started within 15 s; their screens:"
        echo "$screens"
        exit 1
    fi
    # A start that could not install the copy runs $BIN itself. The
    # orchestra-watch session always does.
    if tmux list-panes -a -f '#{!=:#{session_name},orchestra-watch}' -F '#{pane_start_command}' \
        | grep -F "$BIN" > /dev/null; then
        echo "FAIL: round $round: a session runs $BIN, not the copy in ~/.orchestra/bin"; exit 1
    fi
    left="$(ls "$HOME/.orchestra/bin")"
    [ "$left" = orchestra ] || { echo "FAIL: left in ~/.orchestra/bin: $left"; exit 1; }
    for s in $(tmux list-sessions -F '#{session_name}' | grep '^t'); do tmux kill-session -t "=$s"; done
done
echo "PASS: $N agents started at once, $ROUNDS times"
