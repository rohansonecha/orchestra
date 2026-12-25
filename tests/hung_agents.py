#!/usr/bin/env python3
"""tests/hung_agents.py: use /model and /issue in a real orchestra TUI while
`pi` and `claude` hang and `gh` waits. Nothing may freeze the TUI.

Run it through tests/hung_agents.sh, which gives it a private tmux server, a
temp HOME and the fake programs; it refuses to run without one.
"""
import os, sys

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "lib"))
from guard import require_test_world
from tui import Tui


def step(name, ok):
    """Print the step's result; stop at the first that fails."""
    if not ok:
        print(f"FAIL {name}\n{tui.screen.text()}")
        sys.exit(1)
    print(f"PASS {name}")


def shows(seconds, *texts):
    """Whether every text is on the screen within `seconds`."""
    return tui.pump(seconds, lambda: all(t in tui.screen.text() for t in texts))


def command(text):
    """Type text, wait until it is drawn, then press Enter: an Enter that
    arrives with the text is a pasted line break."""
    os.write(tui.fd, text.encode())
    step(f"{text} is typed", shows(5, text))
    tui.pump(0.3)
    os.write(tui.fd, b"\r")


def read(path):
    try:
        with open(path) as f:
            return f.read()
    except FileNotFoundError:
        return ""


if __name__ == "__main__":
    require_test_world("tests/hung_agents.sh")
    home = os.environ["HOME"]
    tui = Tui(os.environ["BIN"])
    try:
        step("the board is drawn", shows(20, "Projects:"))

        command("/model")
        step("/model opens while pi hangs", shows(3, "Claude Code · opus"))
        os.write(tui.fd, b"\x1b")
        step("Esc closes it", tui.pump(5, lambda: "Claude Code · opus" not in tui.screen.text()))

        command("/issue it froze")
        step("/issue opens while pi and claude hang", shows(2, "File a GitHub issue"))
        step("the versions appear without a key", shows(10, "pi: unknown", "claude: unknown", "codex: codex 9.9"))
        pids = read(f"{home}/pids---version").split()
        gone = lambda: not any(os.path.exists(f"/proc/{p}") for p in pids)
        step("the hung programs are gone", len(pids) == 2 and tui.pump(5, gone))

        os.write(tui.fd, b"\r")
        step("Enter files the issue", tui.pump(10, lambda: "pi: unknown" in read(f"{home}/gh-body")))
        os.write(tui.fd, b"abc")
        step("typing works while gh waits", shows(2, "abc"))
        open(f"{home}/gh-go", "w").close()
        step("the issue's link is shown", shows(10, "Filed https://example.test/issues/1"))
    finally:
        tui.close()
