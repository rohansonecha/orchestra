#!/usr/bin/env python3
"""tests/session_flow.py <case>: start a session from a real orchestra TUI
under a pty, open it, leave it, and replace the orchestra binary under it.

The agent is tests/lib/fake-claude.py in mode `wait`: it draws nothing until
$HOME/agent-go exists, so the case decides how long the session is "Starting".
Run it through tests/basic.sh or tests/upgrade.sh, which give every case its
own HOME and a fresh private tmux server; it refuses to run without one.
"""
import os, shutil, subprocess, sys

TESTS = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(TESTS, "lib"))
from tui import Tui

LEFT, RIGHT, ENTER, TAB, CTRL_C = b"\x1b[D", b"\x1b[C", b"\r", b"\t", b"\x03"
PROMPT, TITLE = "write a hello world script", "Write a hello world script"
HINT = "enter opens"  # in the Sessions view's header, on no other screen


class Failed(Exception):
    pass


def check(ok, what, detail=""):
    """Every step needs the one before it, so the first failure ends the case."""
    if not ok:
        raise Failed(f"{what}\n{detail}")
    print(f"  PASS: {what}")


def tmux(*args, socket=None):
    return subprocess.run(["tmux", "-L", socket or os.environ["ORCHESTRA_TMUX_SOCKET"], *args],
                          text=True, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL).stdout


def set_up_home():
    """The fake Claude Code on PATH, and a copy of BIN that can be replaced."""
    home = os.environ["HOME"]
    for d in ("bin", "app", "proj", ".orchestra"):
        os.makedirs(f"{home}/{d}")
    with open(f"{home}/bin/claude", "w") as f:
        f.write(f"""#!/bin/bash
exec -a claude python3 "{TESTS}/lib/fake-claude.py" "$@"
""")
    os.chmod(f"{home}/bin/claude", 0o755)
    with open(f"{home}/fake-mode", "w") as f:
        f.write("wait")
    os.environ["PATH"] = f"{home}/bin:{os.environ['PATH']}"
    with open(f"{home}/.orchestra/env", "w") as f:
        f.write(f"PATH='{os.environ['PATH']}'\n")
    # This shell may be an agent's: the fake session must not be taken for it.
    os.environ.pop("CLAUDE_CODE_SESSION_ID", None)
    os.environ.pop("SUBQ_API_KEY", None)  # no classifier outside this machine
    os.environ["LC_ALL"] = "C.UTF-8"
    shutil.copy2(os.environ["BIN"], f"{home}/app/orchestra")
    os.chdir(f"{home}/proj")


class Flow:
    """One TUI and the one session it starts."""

    def __init__(self):
        set_up_home()
        self.app = f"{os.environ['HOME']}/app/orchestra"
        self.name = ""
        self.tui = Tui(self.app)

    def open_list(self):
        self.shows("Projects:", "the board is drawn")
        self.press(TAB)
        self.shows(HINT, "Tab opens the Sessions view")

    def press(self, key):
        os.write(self.tui.fd, key)

    def until(self, cond, what, secs=15):
        """Check that `cond` becomes true."""
        check(self.tui.pump(secs, cond), what, self.tui.screen.text())

    def shows(self, text, what):
        self.until(lambda: text in self.tui.screen.text(), what)

    def row(self):
        """The session's row in the Sessions view."""
        return next((r for r in self.tui.screen.text().split("\n") if TITLE in r), "")

    def start_session(self):
        self.press(f"/claude {PROMPT}".encode())
        self.shows(f"/claude {PROMPT}", "the prompt shows what is typed")
        self.press(ENTER)
        self.until(lambda: "Starting" in self.row(), "the new session is listed as Starting")
        names = [n for n in tmux("list-sessions", "-F", "#{session_name}").split() if n.startswith("write-hello-world")]
        check(len(names) == 1, "it runs on the private tmux server", names)
        self.name = names[0]
        check(self.name not in tmux("list-sessions", "-F", "#{session_name}", socket="default").split(),
              "it is not on the default tmux server")

    def let_agent_start(self):
        open(f"{os.environ['HOME']}/agent-go", "w").close()
        self.until(lambda: "Ready" in self.row(), "the session is listed as Ready", 30)

    def refuses_to_open(self):
        """Enter on a session that is starting. Repeated: a scan of the tmux
        sessions that began before this one was made shows it as Stopped for
        a moment, and Enter then says "Resuming" (and changes nothing)."""
        before = self.agent_pid()
        for _ in range(10):
            self.press(ENTER)
            if self.tui.pump(1, lambda: "is still starting" in self.tui.screen.text()):
                break
        self.shows("is still starting", "Enter does not open a session that is starting")
        check(not self.attached() and self.agent_pid() == before, "and leaves its agent alone")

    def attached(self):
        return bool(tmux("list-clients", "-t", f"={self.name}"))

    def visit(self, open_key, leave_key, what):
        """Open the session with one key and come back with another."""
        # Right after a start the list shows sessions as they were saved.
        self.until(lambda: "Ready" in self.row(), f"{what}: the session is Ready")
        self.press(open_key)
        self.until(self.attached, f"{what}: opens the session")
        pane = tmux("capture-pane", "-p", "-t", f"={self.name}:")
        check("auto mode on" in pane, f"{what}: the agent is on screen", pane)
        self.press(leave_key)
        self.until(lambda: not self.attached(), f"{what}: leaves the session")
        self.until(lambda: HINT in self.tui.screen.text() and "Ready" in self.row(),
                   f"{what}: the list is back, with the session Ready")

    def agent_pid(self):
        """The process of the session's pane; it changes if the session was
        restarted."""
        return tmux("list-panes", "-t", f"={self.name}", "-F", "#{pane_pid} #{pane_dead}").strip()

    def upgrade(self):
        """Quit the TUI, put a new binary in its place and start it."""
        before = self.agent_pid()
        self.quit()
        self.tui.close()
        new = f"{self.app}.new"
        shutil.copy(self.app, new)
        with open(new, "ab") as f:
            f.write(b"\0")  # another size: another build
        os.replace(new, self.app)
        self.tui = Tui(self.app)
        self.open_list()  # orchestra starts on the board
        self.until(self.row, "the session is listed after the upgrade")
        check(before.endswith(" 0") and self.agent_pid() == before, "the agent ran on through the upgrade",
              f"before '{before}', after '{self.agent_pid()}'")

    def quit(self):
        self.press(CTRL_C)
        self.until(lambda: self.tui.closed, "Ctrl+C quits orchestra", 5)
        check(self.agent_pid().endswith(" 0"), "the agent runs on after orchestra quits")


def basic(flow):
    flow.start_session()
    flow.refuses_to_open()
    flow.let_agent_start()
    flow.visit(RIGHT, LEFT, "Right, then Left")
    flow.visit(ENTER, CTRL_C, "Enter, then Ctrl+C")
    flow.quit()


def upgrade_ready(flow):
    flow.start_session()
    flow.let_agent_start()
    flow.upgrade()
    flow.visit(RIGHT, LEFT, "first visit after the upgrade")


def upgrade_starting(flow):
    flow.start_session()
    flow.upgrade()
    check("Starting" in flow.row(), "it is still Starting", flow.row())
    flow.let_agent_start()
    flow.visit(RIGHT, LEFT, "first visit after the upgrade")


def upgrade_visited(flow):
    flow.start_session()
    flow.let_agent_start()
    flow.visit(RIGHT, LEFT, "visit before the upgrade")
    flow.upgrade()
    flow.visit(RIGHT, LEFT, "visit after the upgrade")


if __name__ == "__main__":
    if os.environ.get("ORCHESTRA_TEST") != "1" or not os.environ.get("ORCHESTRA_TMUX_SOCKET"):
        sys.exit("run it through tests/basic.sh or tests/upgrade.sh (needs a private tmux server)")
    cases = {c.__name__: c for c in (basic, upgrade_ready, upgrade_starting, upgrade_visited)}
    if len(sys.argv) != 2 or sys.argv[1] not in cases:
        sys.exit(f"usage: session_flow.py {'|'.join(cases)}")
    print(f"--- {sys.argv[1]} ---")
    flow = Flow()
    try:
        flow.open_list()
        cases[sys.argv[1]](flow)
    except Failed as e:
        sys.exit(f"  FAIL: {e}")
    finally:
        flow.tui.close()
