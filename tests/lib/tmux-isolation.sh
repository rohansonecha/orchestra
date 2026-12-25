# tests/lib/tmux-isolation.sh — source this first in every tests/*.sh that
# runs tmux or the orchestra binary. Afterwards:
#   - TMUX is unset, so nothing falls back to the server you work in;
#   - HOME is a fresh temp dir (the real one is in ORCH_REAL_HOME);
#   - ORCHESTRA_BIN_DIR is in that HOME, so no test links a command for real;
#   - ORCHESTRA_TEST=1 and ORCHESTRA_TMUX_SOCKET=orchestra-test-<pid>, so
#     the orchestra binary uses a private tmux server;
#   - `tmux` is a function that always passes -L "$ORCHESTRA_TMUX_SOCKET".
# Never write `kill-server` in a test: call orch_test_tmux_reset (kills only
# the private server) and, from the EXIT trap, orch_test_cleanup.
ORCH_REAL_HOME="${ORCH_REAL_HOME:-$HOME}"
export ORCH_REAL_HOME
export CARGO_HOME="${CARGO_HOME:-$ORCH_REAL_HOME/.cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-$ORCH_REAL_HOME/.rustup}"
# Only when it is missing: an agent's PATH has orchestra's cargo before it.
command -v cargo > /dev/null || export PATH="$CARGO_HOME/bin:$PATH"
unset TMUX TMUX_PANE
export ORCHESTRA_TEST=1
export ORCHESTRA_TMUX_SOCKET="orchestra-test-$$"
source "$(dirname "${BASH_SOURCE[0]}")/tmp.sh"
ORCH_TEST_HOME="$(orch_test_mktemp)"
if [ ! -d "$ORCH_TEST_HOME" ] || [ "$ORCH_TEST_HOME" -ef "$ORCH_REAL_HOME" ]; then
    echo "tests/lib/tmux-isolation.sh: no temp HOME; refusing to test in $ORCH_REAL_HOME" >&2
    exit 1
fi
export HOME="$ORCH_TEST_HOME"
export ORCHESTRA_BIN_DIR="$ORCH_TEST_HOME/bin"
tmux() { command tmux -L "$ORCHESTRA_TMUX_SOCKET" "$@"; }
export -f tmux
# tmux leaves the socket file behind when its server exits; remove it too.
orch_test_tmux_reset() {
    command tmux -L "$ORCHESTRA_TMUX_SOCKET" kill-server 2>/dev/null || true
    rm -f "${TMUX_TMPDIR:-/tmp}/tmux-$(id -u)/$ORCHESTRA_TMUX_SOCKET"
}
source "$(dirname "${BASH_SOURCE[0]}")/kill-env.sh"
# Whatever still runs could write to HOME while it is removed, or start the
# tmux server again.
orch_test_cleanup() {
    orch_test_kill_env "ORCHESTRA_TMUX_SOCKET=$ORCHESTRA_TMUX_SOCKET"
    orch_test_tmux_reset
    rm -rf "$ORCH_TEST_HOME" || true
}
