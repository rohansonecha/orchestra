#!/bin/bash
# tests/board_copy.sh — a mouse drag in the TUI copies the text it covers:
# the TUI sends OSC 52, tmux (set-clipboard on) turns it into a buffer.
# Runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
source "$DIR/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
export BIN="${BIN:-$DIR/../tui/target/debug/orchestra}"
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
tmux new-session -d -s board -x 120 -y 40 \
    "HOME=$HOME ORCHESTRA_TEST=1 ORCHESTRA_TMUX_SOCKET=$ORCHESTRA_TMUX_SOCKET $BIN"
sleep 3
# Pick the first screen row with a word of 4+ letters starting at a column > 0.
row=""; col=""; word=""
for y in $(seq 0 38); do
    line="$(tmux capture-pane -p -t board -S "$y" -E "$y")"
    if [[ "$line" =~ ^(.*[^[:alnum:]])([[:alpha:]]{4,}) ]]; then
        row=$y; word=${BASH_REMATCH[2]}
        # Not ${#...}: without a UTF-8 locale bash counts bytes, not columns.
        col="$(python3 -c 'import os, sys; print(len(os.fsencode(sys.argv[1]).decode()))' "${BASH_REMATCH[1]}")"
        break
    fi
done
[ -n "$word" ] || { echo "FAIL: no word on screen"; tmux capture-pane -p -t board; exit 1; }
end=$((col + ${#word} - 1))
# SGR mouse: press, drag, release (1-based coordinates).
sgr() { tmux send-keys -t board -l "$(printf '\033[<%s;%d;%d%s' "$1" $(( $2 + 1 )) $(( row + 1 )) "$3")"; }
tmux delete-buffer 2>/dev/null || true
sgr 0 "$col" M; sleep 0.2
sgr 32 "$end" M; sleep 0.2
sgr 0 "$end" m; sleep 0.5
got="$(tmux show-buffer 2>/dev/null || true)"
[ "$got" = "$word" ] || { echo "FAIL: copied '$got', expected '$word' (row $row col $col)"; exit 1; }
# A tiny drag is a click: nothing new copied.
tmux delete-buffer 2>/dev/null || true
sgr 0 "$col" M; sgr 32 $((col + 1)) M; sgr 0 $((col + 1)) m; sleep 0.5
[ -z "$(tmux show-buffer 2>/dev/null || true)" ] || { echo "FAIL: a tiny drag copied"; exit 1; }
tmux kill-session -t board
# Drags on the board itself, over card titles that wrap.
python3 "$DIR/board_copy.py"
echo "PASS board_copy"
