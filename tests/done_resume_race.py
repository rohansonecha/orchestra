#!/usr/bin/env python3
"""tests/done_resume_race.py: a message through the web GUI has the folder of a
Done task made again, slowly; Enter on its card must not make the board wait.

Run it through tests/done_resume_race.sh, which sets TITLE, URL and TOKEN.
"""
import os, sys, time, urllib.request

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "lib"))
from guard import require_test_world
from tui import Tui

HOME, TITLE = os.environ["HOME"], os.environ["TITLE"]
LEFT, RIGHT, UP, DOWN, ENTER, CTRL_O = "\x1b[D", "\x1b[C", "\x1b[A", "\x1b[B", "\r", "\x0f"
# The longest wait for the board to answer a key; git takes 8 s.
SOON = 1


def check(name, ok):
    if not ok:
        print(f"FAIL {name}\n{tui.screen.text()}")
        sys.exit(1)
    print(f"  ok: {name}", flush=True)


def send(keys):
    os.write(tui.fd, keys.encode())


def panel():
    """The chat panel: what is right of the last column separator."""
    return "\n".join(r.rsplit("│", 1)[-1] for r in tui.screen.text().split("\n"))


def select_card():
    """Go to the card in the last column, which Ctrl+O shows."""
    send(CTRL_O)
    tui.pump(1)
    for key in [RIGHT] * 9 + [DOWN] * 4:
        if TITLE in panel():
            return
        send(key)
        tui.pump(0.3)


def main():
    check("the board is drawn", tui.pump(20, lambda: "Projects:" in tui.screen.text()))
    select_card()
    check("the card is selected", TITLE in panel())
    began = f"{HOME}/in-smudge"
    if os.path.exists(began):
        os.remove(began)
    body = b'{"text":"from the web"}'
    ask = urllib.request.Request(os.environ["URL"], body, {"Authorization": f"Bearer {os.environ['TOKEN']}"})
    urllib.request.urlopen(ask, timeout=20).read()
    check("git fills the folder", tui.pump(20, lambda: os.path.exists(began)))
    start = time.monotonic()
    send(ENTER)
    tui.pump(0.3)
    typed = ""
    for c in "qwxzqwxz":
        typed += c
        send(c)
        check(f"“{typed}” shows", tui.pump(SOON, lambda: typed in tui.screen.text()))
        tui.pump(0.2)
    check("git was still at it", time.monotonic() - start < 7)


if __name__ == "__main__":
    require_test_world("tests/done_resume_race.sh")
    tui = Tui(os.environ["BIN"])
    try:
        main()
    finally:
        tui.close()
