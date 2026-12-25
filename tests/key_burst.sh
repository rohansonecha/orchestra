#!/bin/bash
# tests/key_burst.sh — many keys that arrive at once are all handled, without
# waiting for another key (tui/vendor/crossterm/src/event/source/unix/mio.rs).
# Runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
source "$DIR/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
export BIN="${BIN:-$DIR/../tui/target/debug/orchestra}"
BIN="$(realpath "$BIN")"
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
# Without the fix, one case submits its prompt: never start a real agent.
mkdir "$HOME/bin"
for agent in claude codex pi; do
    printf '#!/bin/sh\nexec sleep 600\n' > "$HOME/bin/$agent"
    chmod +x "$HOME/bin/$agent"
done
export PATH="$HOME/bin:$PATH"
cd "$HOME"
if [ "$(uname)" = Linux ]; then
    cc -shared -fPIC -o "$HOME/stop_after_wait.so" "$DIR/lib/stop_after_wait.c" -ldl
    export STOP_LIB="$HOME/stop_after_wait.so"
fi
python3 "$DIR/key_burst.py" "$@"
