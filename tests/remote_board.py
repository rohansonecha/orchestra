#!/usr/bin/env python3
"""tests/remote_board.py: move the card of a Done task back on the board, which
stays open until the agent runs again. Run through tests/remote.sh reopened."""
import os, subprocess, sys

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "lib"))
from guard import require_test_world
from board import ALT_LEFT, Board


def runs():
    tmux = ["tmux", "-L", os.environ["ORCHESTRA_TMUX_SOCKET"], "has-session", "-t", f"={os.environ['SESSION']}"]
    return subprocess.run(tmux, stderr=subprocess.DEVNULL).returncode == 0


if __name__ == "__main__":
    require_test_world("tests/remote.sh")
    board = Board()
    try:
        board.select(os.environ["TITLE"])
        board.check("no agent runs yet", not runs())
        board.send(ALT_LEFT)
        board.check("the card is moved", board.pump(3, lambda: "Moved '" in board.text()))
        board.check("the agent is started", board.pump(60, runs))
    finally:
        board.close()
