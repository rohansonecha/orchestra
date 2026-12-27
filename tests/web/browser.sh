#!/bin/bash
# tests/web/browser.sh — the web GUI in real browsers against the real server,
# with fake agents and a fake Sail (browser.mjs has the steps).
#   tests/web/browser.sh                    Chromium and WebKit, laptop and iPhone, all at once
#   tests/web/browser.sh chromium laptop    one of them
# Playwright's WebKit for Linux crashes now and then (exit status 3): such a
# run is repeated once, and says so. A failed step never is.
# Needs Playwright: `npm i playwright@1.49.1` in some folder, and PLAYWRIGHT=
# that folder. SHOTS=<dir> keeps a picture of every step. BIN: the binary; the
# page comes from tui/web/, so an edit there needs no build.
set -euo pipefail
WEB="$(cd "$(dirname "$0")" && pwd)"
TESTS="$(dirname "$WEB")"
BIN="$(realpath "${BIN:-$TESTS/../tui/target/debug/orchestra}")"
export BIN
if [ $# = 0 ]; then
    LOGS="$(mktemp -d)"
    trap 'rm -rf "$LOGS"' EXIT
    trap 'kill $(jobs -p) 2>/dev/null; wait; exit 130' INT TERM
    ALL=("chromium laptop" "chromium phone" "webkit laptop" "webkit phone")
    failed=0; pids=()
    for one in "${ALL[@]}"; do
        ( rc=0; bash "$0" $one || rc=$?
          [ "$rc" != 3 ] || { echo "=== the browser crashed; once more"; rc=0; bash "$0" $one || rc=$?; }
          exit "$rc" ) > "$LOGS/$one" 2>&1 < /dev/null & pids+=($!)
    done
    for i in "${!ALL[@]}"; do
        if wait "${pids[$i]}"; then
            grep "^=== the browser crashed" "$LOGS/${ALL[$i]}" || true
            tail -1 "$LOGS/${ALL[$i]}"
        else failed=1; echo "=== FAILED: ${ALL[$i]}"; cat "$LOGS/${ALL[$i]}"; fi
    done
    exit "$failed"
fi

export PLAYWRIGHT_BROWSERS_PATH="${PLAYWRIGHT_BROWSERS_PATH:-$HOME/.cache/ms-playwright}"
source "$TESTS/lib/tmux-isolation.sh"
SERVE=""; SAIL=""
cleanup() { kill $SERVE $SAIL 2>/dev/null || true; orch_test_cleanup; }
trap cleanup EXIT
trap 'exit 143' INT TERM
[ "$HOME" = "$ORCH_TEST_HOME" ] && [ "$HOME" != "$ORCH_REAL_HOME" ] || { echo "not in the real HOME"; exit 1; }
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
export LC_ALL=C.UTF-8
unset CLAUDE_CODE_SESSION_ID SUBQ_API_KEY ORCHESTRA_WORK_REPO ORCHESTRA_MODEL ORCHESTRA_PROVIDER

mkdir -p "$HOME/bin" "$HOME/.orchestra" "$HOME/repo" "$HOME/sail"
echo chat > "$HOME/fake-mode"
printf '#!/bin/bash\nexec -a claude python3 "%s/lib/fake-claude.py" "$@"\n' "$TESTS" > "$HOME/bin/claude"
printf '#!/bin/bash\necho "{}"\n' > "$HOME/bin/tailscale" # never this machine's
printf '#!/bin/bash\n' > "$HOME/bin/pi"
chmod +x "$HOME/bin/"*
mkdir -p "$HOME/.pi/agent"
echo '{"defaultProvider":"sail","defaultModel":"zai-org/GLM-5.3"}' > "$HOME/.pi/agent/settings.json"
export PATH="$HOME/bin:$PATH"
git -C "$HOME/repo" init -q -b main
git -C "$HOME/repo" -c user.name=t -c user.email=t@t commit -q --allow-empty -m one

KEY=test-key-1234567890
printf 'PATH=%q\nSAIL_API_KEY=%s\n' "$PATH" "$KEY" > "$HOME/.orchestra/env"
python3 "$TESTS/lib/fake-sail.py" "$HOME/sail" "$KEY" & SAIL=$!
for _ in $(seq 100); do [ -s "$HOME/sail/port" ] && break; sleep 0.1; done
ORCHESTRA_SAIL_API="http://127.0.0.1:$(cat "$HOME/sail/port")"
export ORCHESTRA_SAIL_API SAILBOX_ID=sb_self ORCHESTRA_WEB_DIR="$TESTS/../tui/web"

free_port() { python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'; }
PUSH_PORT="$(free_port)" # browser.mjs has the push service
export PUSH_PORT ORCHESTRA_PUSH_TEST_ORIGIN="http://127.0.0.1:$PUSH_PORT"
PORT="$(free_port)"
"$BIN" serve "127.0.0.1:$PORT" > "$HOME/serve.log" 2>&1 & SERVE=$!
URL="http://127.0.0.1:$PORT"
for _ in $(seq 100); do curl -sf -o /dev/null "$URL/manifest.json" && break; sleep 0.1; done
TOKEN="$("$BIN" web token)"
export URL TOKEN SERVE
rc=0; node "$WEB/browser.mjs" "$@" || rc=$?
[ "$rc" = 0 ] || { echo "--- serve.log"; tail -20 "$HOME/serve.log"; }
exit "$rc"
