#!/usr/bin/env python3
"""tests/done_resume_race.py: a message through the web GUI has the folder of a
Done task made again, slowly; Enter on its card must not make the board wait.

Run it through tests/done_resume_race.sh, which sets TITLE, URL and TOKEN.
"""
import os, sys, time, urllib.request

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "lib"))
from guard import require_test_world
from board import Board, ENTER

HOME = os.environ["HOME"]
# The longest wait for the board to answer a key; git takes 8 s.
SOON = 1


def main():
    board.select(os.environ["TITLE"])
    began = f"{HOME}/in-smudge"
    if os.path.exists(began):
        os.remove(began)
    body = b'{"text":"from the web"}'
    ask = urllib.request.Request(os.environ["URL"], body, {"Authorization": f"Bearer {os.environ['TOKEN']}"})
    urllib.request.urlopen(ask, timeout=20).read()
    board.check("git fills the folder", board.pump(20, lambda: os.path.exists(began)))
    start = time.monotonic()
    board.send(ENTER)
    board.pump(0.3)
    typed = ""
    for c in "qwxzqwxz":
        typed += c
        board.send(c)
        board.check(f"“{typed}” shows", board.pump(SOON, lambda: typed in board.text()))
        board.pump(0.2)
    board.check("git was still at it", time.monotonic() - start < 7)


if __name__ == "__main__":
    require_test_world("tests/done_resume_race.sh")
    board = Board()
    try:
        main()
    finally:
        board.close()
