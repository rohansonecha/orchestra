#!/usr/bin/env python3
"""tests/slow_git.py: start sessions from a real orchestra TUI while git takes
long, or fails. Keys must show at once, the footer must count the seconds, and
nothing typed may be lost.

Run it through tests/slow_git.sh, which makes the slow git, a private tmux
server and a temp HOME; it refuses to run without them.
"""
import json, os, re, sqlite3, subprocess, sys, time

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "lib"))
from guard import require_test_world
from tui import Tui

HOME = os.environ["HOME"]
SLOW, FAIL, CALLS = (f"{HOME}/{n}" for n in ("slow", "fail", "slow-calls"))
ENTER, CTRL_C, CTRL_U = "\r", "\x03", "\x15"


def write(path, text):
    with open(path, "w") as f:
        f.write(text)


def rows():
    return tui.screen.text().split("\n")


def prompt():
    """What the prompt bar holds."""
    return next((r[2:] for r in reversed(rows()) if r.startswith("❯ ")), "")


def footer():
    return rows()[-1] if rows()[-1].strip() else rows()[-2]


def cards():
    """The screen without the prompt bar and the footer."""
    return "\n".join(rows()[:-4])


def seconds(what):
    """The seconds the footer shows for the start of `what`, or None."""
    m = re.search(rf"Starting “{what}”… (\d+) s", footer())
    return int(m[1]) if m else None


def send(keys):
    os.write(tui.fd, keys.encode())


def check(name, ok):
    if not ok:
        print(f"FAIL {name}\n{tui.screen.text()}")
        sys.exit(1)
    print(f"PASS {name}", flush=True)


def clear_prompt():
    send(CTRL_U)
    check("the prompt is cleared", tui.pump(2, lambda: "Tell an orchestrator" in prompt()))


def type_while_starting(what):
    """Type `abc` while `what` starts: each key shows at once."""
    at = seconds(what)
    typed = ""
    for c in "abc":
        typed += c
        send(c)
        check(f"“{typed}” shows while {what} starts",
              tui.pump(0.5, lambda: prompt() == typed) and seconds(what) is not None)
    check(f"the seconds of {what} go up", tui.pump(3, lambda: (seconds(what) or 0) > at))


def task_worktree(text):
    """The worktree of the task whose prompt is `text`, or None."""
    with sqlite3.connect(f"{HOME}/.orchestra/orchestra.db", timeout=5) as db:
        ids = {r[0] for r in db.execute("select session_id from task_sessions")}
    root = f"{HOME}/.orchestra/sessions"
    for name in os.listdir(root):
        path = f"{root}/{name}/state.json"
        if os.path.exists(path):
            with open(path) as f:
                s = json.load(f)
            if s["prompt"] == text and s["id"] in ids:
                return s["worktree_path"]
    return None


def tmux_sessions():
    out = subprocess.run(["tmux", "-L", os.environ["ORCHESTRA_TMUX_SOCKET"], "list-sessions", "-F", "#S"],
                         capture_output=True, text=True)
    return out.stdout.split()


def quit_while_starting(what):
    """Quit while `what` starts: the TUI waits for it, then exits."""
    before = len(tui.out)
    send(CTRL_C)
    check("quitting waits for the start", tui.pump(5, lambda: b"Waiting for 1 session" in tui.out[before:]))
    tui.pump(25, lambda: False)
    check("the TUI quits after it", tui.closed)
    _, status = os.waitpid(tui.pid, 0)
    tui.pid = 0
    check("with exit code 0", status == 0)
    path = task_worktree(what)
    check("the task is there", path is not None)
    check("its worktree exists", os.path.isdir(path) and "/.orchestra/worktrees/" in path)


def hang():
    """In a repo without origin/HEAD, whose remote stops answering after the
    TUI has started."""
    check("the board is drawn", tui.pump(20, lambda: "Projects:" in tui.screen.text()))
    write(f"{HOME}/hang", "")
    send("/task plan hotel five")
    tui.pump(1, lambda: prompt() == "/task plan hotel five")
    send(ENTER)
    check("a task's start shows within 1 s", tui.pump(1, lambda: seconds("hotel five") is not None))
    check("it starts all the same", tui.pump(25, lambda: "Starting “" not in footer())
          and task_worktree("hotel five") is not None)
    with open(f"{HOME}/hung-calls") as f:
        check("git ls-remote hung", "ls-remote" in f.read())
    send("/task plan foxtrot six")
    tui.pump(1, lambda: prompt() == "/task plan foxtrot six")
    send(ENTER)
    check("a start to quit during", tui.pump(1, lambda: seconds("foxtrot six") is not None))
    quit_while_starting("foxtrot six")


def main():
    check("the board is drawn", tui.pump(20, lambda: "Projects:" in tui.screen.text()))

    write(SLOW, "6")
    send("/task plan alpha one")
    tui.pump(1, lambda: prompt() == "/task plan alpha one")
    send(ENTER)
    check("a task's start shows within 1 s", tui.pump(1, lambda: seconds("alpha one") is not None))
    type_while_starting("alpha one")
    check("its card appears", tui.pump(25, lambda: "alpha one" in cards().lower() and "Starting “" not in footer()))
    check("what was typed is still there", prompt() == "abc")
    with open(CALLS) as f:
        calls = f.read()
    check("git was slow twice", "fetch" in calls and "worktree add" in calls)
    clear_prompt()

    send("/claude beta two")
    tui.pump(1, lambda: prompt() == "/claude beta two")
    send(ENTER)
    check("a session's start shows within 1 s", tui.pump(1, lambda: seconds("beta two") is not None))
    type_while_starting("beta two")
    check("its tmux session exists", tui.pump(25, lambda: "Starting “" not in footer())
          and any(n.startswith("beta-two") for n in tmux_sessions()))
    clear_prompt()

    os.remove(SLOW)
    write(FAIL, "")
    send("/task plan gamma three")
    tui.pump(1, lambda: prompt() == "/task plan gamma three")
    send(ENTER)
    check("a failure is shown", tui.pump(25, lambda: "fake failure" in tui.screen.text()))
    check("the text is back in the prompt", prompt() == "/task plan gamma three")
    worktrees = subprocess.run(["git", "worktree", "list"], capture_output=True, text=True, check=True).stdout
    check("no worktree is left", "gamma" not in worktrees)
    clear_prompt()
    os.remove(FAIL)

    write(SLOW, "6")
    send("/task plan delta four")
    tui.pump(1, lambda: prompt() == "/task plan delta four")
    # In one write they would be a pasted line break and Ctrl+C.
    send(ENTER)
    check("a start to quit during", tui.pump(1, lambda: seconds("delta four") is not None))
    quit_while_starting("delta four")
    os.remove(SLOW)


if __name__ == "__main__":
    require_test_world("tests/slow_git.sh")
    tui = Tui(os.environ["BIN"])
    try:
        hang() if sys.argv[1:] == ["hang"] else main()
    finally:
        tui.close()
