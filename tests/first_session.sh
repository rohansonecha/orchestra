#!/bin/bash
# tests/first_session.sh — the first session on a new install gets its ready
# marker, even when its agent draws before orchestra has saved the session.
# Runs the real binary against a fake Claude Code on a private tmux socket and
# an empty temp HOME. Takes a few seconds.
#   bash tests/first_session.sh
set -euo pipefail
TESTS="$(cd "$(dirname "$0")" && pwd)"
BIN="${BIN:-$TESTS/../tui/target/debug/orchestra}"
BIN="$(realpath "$BIN")"
source "$TESTS/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
export LC_ALL=C.UTF-8
# This shell may itself be an agent's, with real settings.
unset CLAUDE_CODE_SESSION_ID SUBQ_API_KEY ORCHESTRA_WORK_REPO

mkdir -p "$HOME/bin" "$HOME/repo"
cat > "$HOME/bin/claude" <<'EOF'
#!/bin/bash
[ "$1" != -p ] || exit 1
printf '%s\n' a b c d
exec sleep 600
EOF
# Starting a session returns late, so the agent is ready before orchestra
# saves the session.
cat > "$HOME/bin/tmux" <<EOF
#!/bin/bash
rc=0; "$(type -P tmux)" "\$@" || rc=\$?
case " \$* " in *" new-session "*) sleep 3 ;; esac
exit \$rc
EOF
chmod +x "$HOME/bin/claude" "$HOME/bin/tmux"
export PATH="$HOME/bin:$PATH"
git -C "$HOME/repo" init -q -b main
git -C "$HOME/repo" -c user.name=t -c user.email=t@example.com commit -q --allow-empty -m init

SESSIONS="$HOME/.orchestra/sessions"
[ ! -e "$SESSIONS" ] || { echo "FAIL: $SESSIONS exists before the first session"; exit 1; }
"$BIN" spawn --model claude:opus --repo "$HOME/repo" "hello"
name="$(basename "$(dirname "$(ls "$SESSIONS"/*/state.json)")")"
for _ in $(seq 40); do
    [ ! -e "$SESSIONS/$name.ready" ] || { echo "PASS: the first session is ready"; exit 0; }
    sleep 0.5
done
echo "FAIL: no ready marker for $name; its screen:"
tmux capture-pane -p -t "=$name:" | grep . || true
exit 1
