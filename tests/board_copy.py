#!/usr/bin/env python3
"""tests/board_copy.py: drag over a wrapped card title on the Kanban board,
with the side panel open and closed, and check that exactly that title is
copied. Run it through tests/board_copy.sh (private tmux server, temp HOME).
"""
import importlib.util, os, re, subprocess, sys, time

if os.environ.get("ORCHESTRA_TEST") != "1" or not os.environ.get("ORCHESTRA_TMUX_SOCKET"):
    sys.exit("run it through tests/board_copy.sh (needs a private tmux server)")
# By path: a plain `import typing` is the standard library's.
spec = importlib.util.spec_from_file_location(
    "orch_typing", os.path.join(os.path.dirname(os.path.abspath(__file__)), "typing.py"))
orch_typing = importlib.util.module_from_spec(spec)
spec.loader.exec_module(orch_typing)
orch_typing.BIN = BIN = os.environ["BIN"]
HOME, SOCKET = os.environ["HOME"], os.environ["ORCHESTRA_TMUX_SOCKET"]


def tmux(*args, check=True):
    return subprocess.run(["tmux", "-L", SOCKET, *args], check=check, text=True,
                          stdout=subprocess.PIPE, stderr=subprocess.DEVNULL).stdout


def screen():
    return tmux("capture-pane", "-p", "-t", "cards").split("\n")


def find(text):
    """(column, row) of `text`, or None."""
    return next(((r.index(text), y) for y, r in enumerate(screen()) if text in r), None)


def wait(what, cond, secs=10):
    end = time.monotonic() + secs
    while time.monotonic() < end:
        if got := cond():
            return got
        time.sleep(0.1)
    sys.exit(f"FAIL: {what}\n" + "\n".join(screen()))


def mouse(button, at, final):
    tmux("send-keys", "-t", "cards", "-l", f"\x1b[<{button};{at[0] + 1};{at[1] + 1}{final}")
    time.sleep(0.3)


def drag_title(n, state):
    """Drag from the first to the last word of card n's title."""
    first, last = f"Card{n}", f"delta{n}"
    start, end = wait(f"card {n} is not on screen", lambda: find(first) and find(last) and (find(first), find(last)))
    end = (end[0] + len(last) - 1, end[1])
    if end[1] == start[1]:
        sys.exit(f"FAIL: the title of card {n} does not wrap ({state})\n" + "\n".join(screen()))
    tmux("delete-buffer", check=False)
    mouse(0, start, "M")
    mouse(32, end, "M")
    mouse(0, end, "m")
    got = wait(f"nothing copied ({state})", lambda: tmux("show-buffer", check=False), 3)
    # Wrapped rows keep the card's indent; the words are the title's.
    if "│" in got or got.split() != TITLE.format(n).split():
        sys.exit(f"FAIL: copied {got!r} from card {n} ({state})")


TITLE = "Card{0} alpha{0} bravo{0} delta{0}"
orch_typing.seed(HOME, TITLE)
tmux("new-session", "-d", "-s", "cards", "-x", "180", "-y", "45",
     f"HOME={HOME} ORCHESTRA_TEST=1 ORCHESTRA_TMUX_SOCKET={SOCKET} {BIN}")
wait("the board did not start", lambda: find("Card13"))
# Card 13 is in the second column, so it has a neighbour on both sides.
drag_title(13, "panel open")
close = wait("no close button", lambda: find("×"))
mouse(0, close, "M")
mouse(0, close, "m")
wait("the panel did not close", lambda: not find("×"))
drag_title(17, "panel closed")
wait("the press did not reopen the panel", lambda: find("×"))
print("PASS board_copy.py")
