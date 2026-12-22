#!/usr/bin/env python3
"""tests/word_delete.py: type into the prompt of a real orchestra TUI under a
pty and delete words, as a terminal with the kitty keyboard protocol (iTerm2)
and as one without it.

The script plays the terminal: it answers orchestra's queries and keeps every
byte written, to check when the protocol is pushed and popped. Run it through
tests/word_delete.sh, which gives it a private tmux server and a temp HOME; it
refuses to run without one. Arguments name the cases to run (kitty, legacy,
opted_out, session_visit); none runs them all.
"""
import json, os, subprocess, sys, time

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "lib"))
from tui import ATTRS_QUERY, Tui

PUSH, POP = b"\x1b[>1u", b"\x1b[<1u"
ENTER, LEAVE, MOUSE_OFF = b"\x1b[?1049h", b"\x1b[?1049l", b"\x1b[?1000l"
TYPED = "fix the bug"
failed = []


def check(case, ok, what, detail=""):
    print(f"{'ok' if ok else 'FAIL'} {case} {what}" + ("" if ok else f": {detail}"))
    if not ok:
        failed.append(case)


class PromptTui(Tui):
    """A TUI whose prompt holds TYPED."""

    def row(self):
        """The prompt row: the one that starts with what was typed."""
        rows = [r for r in self.screen.text().split("\n") if "fix" in r]
        return rows[-1] if rows else ""

    def start(self):
        """Wait for the first frame, then type into the prompt."""
        drawn = self.pump(10, lambda: self.screen.text().strip())
        assert drawn, "orchestra drew nothing"
        self.pump(1)
        os.write(self.fd, TYPED.encode())
        assert self.pump(5, lambda: TYPED in self.row()), "typed text not shown:\n" + self.screen.text()

    def press(self, case, what, key, left):
        """Press key; the prompt must then hold exactly `left`."""
        os.write(self.fd, key)

        def shown():
            rest = self.row().partition("fix")[2]
            want = left[len("fix"):]
            # Nothing of the deleted text may follow; the box's border may.
            return rest.startswith(want.rstrip()) and not any(
                c.isalnum() for c in rest[len(want.rstrip()):])

        check(case, self.pump(3, shown), what, repr(self.row()))

    def quit(self, key):
        """Press Ctrl+C; True if the process then exits by itself."""
        os.write(self.fd, key)
        self.pump(5, lambda: False)
        end = time.monotonic() + 5
        while time.monotonic() < end:
            if os.waitpid(self.pid, os.WNOHANG)[0]:
                self.pid = 0
                return True
            time.sleep(0.05)
        return False


def kitty():
    tui = PromptTui(BIN, kitty=True)
    try:
        tui.start()
        asked, pushed = tui.out.find(ATTRS_QUERY), tui.out.find(PUSH)
        check("E1", 0 <= asked < pushed, "kitty: protocol pushed after the queries", f"query at {asked}, push at {pushed}")
        tui.press("E2", "kitty: CSI 127;3u deletes a word", b"\x1b[127;3u", "fix the ")
        tui.press("E3", "kitty: ESC DEL deletes a word", b"\x1b\x7f", "fix ")
        # Cmd+Delete clears everything, also after the cursor (ESC b moves it back a
        # word). The prompt is then empty, so only the retyped "fix " may show.
        for name, what, key in (("E11", "CSI 127;9u", b"\x1b[127;9u"), ("E12", "Ctrl+U", b"\x15")):
            os.write(tui.fd, b"the bug")
            assert tui.pump(3, lambda: TYPED in tui.row()), "retyped text not shown: " + tui.row()
            os.write(tui.fd, b"\x1bb")
            tui.pump(0.5)
            tui.press(name, f"kitty: {what} clears the whole text from mid-line", key + b"fix ", "fix ")
        ended = tui.quit(b"\x1b[99;5u")
        popped, left = tui.out.find(POP, max(pushed, 0)), tui.out.rfind(LEAVE)
        check("E4", ended and 0 <= popped < left, "kitty: Ctrl+C exits; popped before leaving the alt screen",
              f"exited {ended}, pop at {popped}, leave at {left}")
    finally:
        tui.close()


def legacy():
    tui = PromptTui(BIN, kitty=False)
    try:
        tui.start()
        check("E5", PUSH not in tui.out, "legacy: protocol never pushed", "push found")
        tui.press("E6", "legacy: ESC DEL deletes a word", b"\x1b\x7f", "fix the ")
        os.write(tui.fd, b"bug")
        assert tui.pump(3, lambda: TYPED in tui.row()), "retyped text not shown: " + tui.row()
        tui.press("E7", "legacy: DEL deletes one character", b"\x7f", "fix the bu")
        ended = tui.quit(b"\x03")
        check("E8", ended and POP not in tui.out and PUSH not in tui.out, "legacy: Ctrl+C exits; nothing popped",
              f"exited {ended}, pop at {tui.out.find(POP)}, push at {tui.out.find(PUSH)}")
    finally:
        tui.close()


def opted_out():
    tui = PromptTui(BIN, kitty=True, env={"ORCHESTRA_NO_KITTY_KEYS": "1"})
    try:
        tui.start()
        check("E9", PUSH not in tui.out, "ORCHESTRA_NO_KITTY_KEYS=1: protocol never pushed", "push found")
    finally:
        tui.close()


def seed_session():
    """One idle session, orch-0, whose pane shows AGENT PANE."""
    home = os.environ["HOME"]
    root, now = f"{home}/.orchestra", int(time.time())
    os.makedirs(f"{root}/sessions/orch-0")
    with open(f"{root}/sessions/orch-0/state.json", "w") as f:
        json.dump(dict(name="orch-0", prompt="Make a widget", worktree_path=home, created_at=now,
                       last_activity=now, state="Idle", id="aaaaaaaa-1111-2222-3333-000000000000",
                       backend="claude"), f)
    open(f"{root}/sessions/orch-0.ready", "w").close()  # else "still starting"
    subprocess.run(["tmux", "-L", os.environ["ORCHESTRA_TMUX_SOCKET"], "new-session", "-d", "-s", "orch-0",
                    "printf 'AGENT PANE\\n'; exec sleep 600"], check=True)


def session_visit():
    """Open a session and detach: the protocol is off while tmux has the terminal."""
    seed_session()
    tui = PromptTui(BIN, kitty=True)
    try:
        assert tui.pump(10, lambda: "Sessions (1)" in tui.screen.text()), "session not loaded:\n" + tui.screen.text()
        os.write(tui.fd, b"\t")  # from the board to the Sessions view
        assert tui.pump(5, lambda: "Make a widget" in tui.screen.text()), "session not listed:\n" + tui.screen.text()
        tui.pump(1)
        before = len(tui.out)
        os.write(tui.fd, b"\r")
        assert tui.pump(10, lambda: "AGENT PANE" in tui.screen.text()), "session not opened:\n" + tui.screen.text()
        visit = tui.out[before:]
        pop, mouse, alt = visit.find(POP), visit.find(MOUSE_OFF), visit.find(ENTER)
        check("E10a", 0 <= pop < mouse and pop < alt and PUSH not in visit,
              "opening a session pops before tmux has the terminal",
              f"pop at {pop}, mouse off at {mouse}, tmux at {alt}, push at {visit.find(PUSH)}")
        tui.pump(1)
        before = len(tui.out)
        os.write(tui.fd, b"\x02d")  # Ctrl+B d
        assert tui.pump(10, lambda: ENTER in tui.out[before:]), "still in the session:\n" + tui.screen.text()
        tui.pump(1)
        back = tui.out[before:]
        check("E10b", back.count(PUSH) == 1 and back.rfind(ENTER) < back.find(PUSH),
              "coming back pushes on the alt screen", f"alt screen at {back.rfind(ENTER)}, push at {back.find(PUSH)}")
        os.write(tui.fd, TYPED.encode())
        assert tui.pump(5, lambda: TYPED in tui.row()), "typed text not shown:\n" + tui.screen.text()
        tui.press("E10c", "after the visit CSI 127;3u deletes a word", b"\x1b[127;3u", "fix the ")
        ended = tui.quit(b"\x1b[99;5u")
        pushes, pops = tui.out.count(PUSH), tui.out.count(POP)
        check("E10d", ended and pushes == pops == 2, "Ctrl+C exits; every push is popped",
              f"exited {ended}, {pushes} pushes, {pops} pops")
    finally:
        tui.close()


if __name__ == "__main__":
    BIN = os.environ["BIN"]
    if os.environ.get("ORCHESTRA_TEST") != "1" or not os.environ.get("ORCHESTRA_TMUX_SOCKET"):
        sys.exit("run it through tests/word_delete.sh (needs a private tmux server)")
    cases = (kitty, legacy, opted_out, session_visit)
    for case in [c for c in cases if c.__name__ in sys.argv[1:]] or cases:
        try:
            case()
        except AssertionError as e:
            check(case.__name__, False, "setup", e)
    sys.exit(1 if failed else 0)
