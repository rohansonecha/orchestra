#!/bin/bash
# tests/web/push_real.sh — a real notification: Chromium subscribes at Google's
# push service, orchestra sends through it, and the notification shows.
# NOT IN CI: it needs the internet and depends on Google. Under a minute.
# Needs Playwright with its full Chromium: `npm i playwright && npx playwright
# install chromium` in some folder, and PLAYWRIGHT= that folder. BIN: the binary.
set -euo pipefail
WEB="$(cd "$(dirname "$0")" && pwd)"
TESTS="$(dirname "$WEB")"
BIN="$(realpath "${BIN:-$TESTS/../tui/target/debug/orchestra}")"
export PLAYWRIGHT_BROWSERS_PATH="${PLAYWRIGHT_BROWSERS_PATH:-$HOME/.cache/ms-playwright}"
source "$TESTS/lib/tmux-isolation.sh"
SERVE=""
cleanup() { kill $SERVE 2>/dev/null || true; orch_test_cleanup; }
trap cleanup EXIT
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
unset CLAUDE_CODE_SESSION_ID
mkdir -p "$HOME/bin" "$HOME/.orchestra"
printf '#!/bin/bash\necho "{}"\n' > "$HOME/bin/tailscale" # never this machine's
chmod +x "$HOME/bin/tailscale"
export PATH="$HOME/bin:$PATH" ORCHESTRA_WEB_DIR="$TESTS/../tui/web"

PORT="$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')"
"$BIN" serve "127.0.0.1:$PORT" > "$HOME/serve.log" 2>&1 & SERVE=$!
URL="http://127.0.0.1:$PORT"
for _ in $(seq 100); do curl -sf -o /dev/null "$URL/manifest.json" && break; sleep 0.1; done
TOKEN="$("$BIN" web token)"
export URL TOKEN
timeout 100 node "$WEB/push_real.mjs"
