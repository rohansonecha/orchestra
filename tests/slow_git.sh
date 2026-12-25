#!/bin/bash
# tests/slow_git.sh — starting a session never holds up the board or the web
# GUI while git is slow, and a failed start gives the typed text back
# (tui/src/starts.rs). Takes about a minute: every slow git call sleeps 6 s.
# Runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
source "$DIR/lib/tmux-isolation.sh"
SERVE=""
cleanup() { [ -z "$SERVE" ] || kill "$SERVE" 2>/dev/null || true; orch_test_cleanup; }
trap cleanup EXIT
export BIN="${BIN:-$DIR/../tui/target/debug/orchestra}"
BIN="$(realpath "$BIN")"
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
unset CLAUDE_CODE_SESSION_ID SUBQ_API_KEY ORCHESTRA_WORK_REPO
export LC_ALL=C.UTF-8

# Never start a real agent.
mkdir -p "$HOME/bin" "$HOME/.orchestra"
for agent in claude codex pi; do
    printf '#!/bin/sh\nexec sleep 600\n' > "$HOME/bin/$agent"
    chmod +x "$HOME/bin/$agent"
done

# A long path must not push the reason of a failure out of the footer.
LONG="$(printf 'long-path-%.0s' 1 2 3 4 5 6)"
REPO="$HOME/$LONG/repo"
mkdir "$HOME/$LONG"
git init -q --bare -b main "$HOME/origin.git"
git clone -q "$HOME/origin.git" "$REPO" 2>/dev/null
git -C "$REPO" checkout -q -B main
git -C "$REPO" -c user.name=t -c user.email=t@t commit -q --allow-empty -m one
git -C "$REPO" push -q origin main
git -C "$REPO" remote set-head origin main
# Without origin/HEAD orchestra asks the remote for its default branch.
REPO2="$HOME/no-head"
git clone -q "$HOME/origin.git" "$REPO2"
git -C "$REPO2" remote set-head origin -d

# In $REPO, slow while $HOME/slow holds a number of seconds, and `worktree add`
# fails while $HOME/fail exists. `ls-remote` hangs while $HOME/hang exists.
cat > "$HOME/bin/git" <<EOF
#!/bin/bash
args=" \$* "
if [ -e "$HOME/hang" ] && [[ "\$args" == *" ls-remote "* ]]; then
    echo "\$*" >> "$HOME/hung-calls"
    exec sleep 600
fi
[[ "\$PWD" == "$REPO"* ]] || exec "$(command -v git)" "\$@"
if [ -e "$HOME/slow" ] && [[ "\$args" == *" fetch "* || "\$args" == *" worktree add "* ]]; then
    echo "\$*" >> "$HOME/slow-calls"
    sleep "\$(cat "$HOME/slow")"
fi
if [ -e "$HOME/fail" ] && [[ "\$args" == *" worktree add "* ]]; then
    echo "fake failure" >&2
    exit 1
fi
exec "$(command -v git)" "\$@"
EOF
chmod +x "$HOME/bin/git"
export PATH="$HOME/bin:$PATH"
printf 'PATH=%q\n' "$PATH" > "$HOME/.orchestra/env"

# Both at once, each with its own board.
(cd "$REPO2" && exec python3 "$DIR/slow_git.py" hang) > "$HOME/hang.log" 2>&1 &
HANG=$!
cd "$REPO"
python3 "$DIR/slow_git.py"
echo "--- a remote that never answers ---"
wait "$HANG" || { cat "$HOME/hang.log"; exit 1; }
cat "$HOME/hang.log"

echo "--- the web GUI ---"
fail() { echo "FAIL $1"; tail -20 "$HOME/serve.log"; exit 1; }
TOKEN="$(printf '0123456789abcdef%.0s' 1 2 3 4)"
(umask 077; echo "$TOKEN" > "$HOME/.orchestra/web-token")
PORT="${PORT:-$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')}"
# api <method> <path> <curl's -w> [body]
api() {
    curl -s -m 60 -o "$HOME/answer-$1" -X "$1" -H "Authorization: Bearer $TOKEN" ${4:+-d "$4"} \
        -w "$3" "http://127.0.0.1:$PORT/api/v2/$2"
}
"$BIN" serve "127.0.0.1:$PORT" > "$HOME/serve.log" 2>&1 &
SERVE=$!
for _ in $(seq 40); do
    curl -sf -o /dev/null "http://127.0.0.1:$PORT/manifest.json" && break
    sleep 0.25
done
[ "$(api POST projects '%{http_code}' '{"name":"web","repo":"~/'"$LONG"'/repo"}')" = 200 ] || fail "no project: $(cat "$HOME/answer-POST")"
rm -f "$HOME/slow-calls"
echo 6 > "$HOME/slow"
api POST tasks '%{http_code}' '{"project":"web","text":"echo five","title":"Echo five","msg_id":"slow-0001"}' > "$HOME/posted" &
POST=$!
for _ in $(seq 40); do [ ! -e "$HOME/slow-calls" ] || break; sleep 0.25; done
[ -e "$HOME/slow-calls" ] || fail "the task did not call git"
for _ in 1 2 3; do
    GOT="$(api GET state '%{http_code} %{time_total}')"
    kill -0 "$POST" 2>/dev/null || fail "the task started before the state was read"
    python3 -c 'import sys; sys.exit(not (sys.argv[1] == "200" and float(sys.argv[2]) < 2))' $GOT \
        || fail "GET state while a task starts: $GOT"
    sleep 1
done
echo "PASS GET state answers while a task starts (last: $GOT s)"
wait "$POST"
[ "$(cat "$HOME/posted")" = 200 ] || fail "POST tasks answered $(cat "$HOME/posted"): $(cat "$HOME/answer-POST")"
echo "PASS the slow start answers 200"
