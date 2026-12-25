#!/bin/bash
# tests/hung_agents.sh — a pi or claude that hangs, or a slow gh, never
# freezes the TUI: /model and /issue open at once, and an issue is filed in the
# background (tui/src/proc.rs).
# Runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
source "$DIR/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
export BIN="${BIN:-$DIR/../tui/target/debug/orchestra}"
BIN="$(realpath "$BIN")"
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
mkdir "$HOME/bin"
for agent in pi claude; do
    printf '#!/bin/sh\necho $$ >> "$HOME/pids-$1"\nexec sleep 600\n' > "$HOME/bin/$agent"
done
printf '#!/bin/sh\necho "codex 9.9"\n' > "$HOME/bin/codex"
cat > "$HOME/bin/gh" <<'GH'
#!/bin/sh
echo "$@" > "$HOME/gh-args"
while [ $# -gt 0 ]; do
    [ "$1" = --body-file ] && cp "$2" "$HOME/gh-body.new" && mv "$HOME/gh-body.new" "$HOME/gh-body"
    shift
done
until [ -e "$HOME/gh-go" ]; do sleep 0.1; done
echo https://example.test/issues/1
GH
chmod +x "$HOME"/bin/*
export PATH="$HOME/bin:$PATH"
# The real gh would file a public issue.
[ "$(command -v gh)" = "$HOME/bin/gh" ] || { echo "the fake gh is not first on PATH"; exit 1; }
cd "$HOME"
python3 "$DIR/hung_agents.py" "$@"
