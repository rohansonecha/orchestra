#!/usr/bin/env python3
"""tests/word_delete.py: type into the prompt of a real orchestra TUI under a
pty and delete words, as a terminal with the kitty keyboard protocol (iTerm2)
and as one without it.

The script plays the terminal: it answers orchestra's queries and keeps every
byte written, to check when the protocol is pushed and popped. Run it through
tests/word_delete.sh, which gives it a private tmux server and a temp HOME; it
refuses to run without one.
"""
import fcntl, os, pty, select, signal, struct, sys, termios, time

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "lib"))
from vt import ROWS, COLS, Screen, replay

PUSH, POP = b"\x1b[>1u", b"\x1b[<1u"
KITTY_QUERY, ATTRS_QUERY, LEAVE = b"\x1b[?u", b"\x1b[c", b"\x1b[?1049l"
TYPED = "fix the bug"
failed = []


def check(case, ok, what, detail=""):
    print(f"{'ok' if ok else 'FAIL'} {case} {what}" + ("" if ok else f": {detail}"))
    if not ok:
        failed.append(case)


class Tui:
    def __init__(self, kitty, env=None):
        self.kitty = kitty
        self.out, self.answered = b"", 0
        self.screen, self.tail = Screen(), b""
        self.closed = False
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.environ.pop("ORCHESTRA_NO_KITTY_KEYS", None)
            os.environ.update(TERM="xterm-256color", COLORTERM="truecolor", **(env or {}))
            os.execv(BIN, [BIN])
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))

    def answer(self):
        """Reply to each query once, in the order they were written."""
        while True:
            found = [(self.out.find(q, self.answered), q) for q in (KITTY_QUERY, ATTRS_QUERY)]
            found = [f for f in found if f[0] >= 0]
            if not found:
                return
            at, query = min(found)
            self.answered = at + len(query)
            if query == ATTRS_QUERY:
                os.write(self.fd, b"\x1b[?62;22c")
            elif self.kitty:
                os.write(self.fd, b"\x1b[?0u")

    def pump(self, seconds, stop=None):
        """Read output until stop() is true; False if it never was."""
        end = time.monotonic() + seconds
        while not (stop and stop()):
            left = end - time.monotonic()
            if left <= 0 or self.closed:
                return False
            if select.select([self.fd], [], [], min(left, 0.1))[0]:
                try:
                    data = os.read(self.fd, 65536)
                except OSError:  # EIO: the process has exited
                    data = b""
                if not data:
                    self.closed = True
                    continue
                self.out += data
                self.answer()
                self.tail = replay(self.screen, self.tail + data)
        return True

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

    def close(self):
        if self.pid:
            os.kill(self.pid, signal.SIGKILL)
            os.waitpid(self.pid, 0)
        os.close(self.fd)


def kitty():
    tui = Tui(kitty=True)
    try:
        tui.start()
        asked, pushed = tui.out.find(ATTRS_QUERY), tui.out.find(PUSH)
        check("E1", 0 <= asked < pushed, "kitty: protocol pushed after the queries", f"query at {asked}, push at {pushed}")
        tui.press("E2", "kitty: CSI 127;3u deletes a word", b"\x1b[127;3u", "fix the ")
        tui.press("E3", "kitty: ESC DEL deletes a word", b"\x1b\x7f", "fix ")
        ended = tui.quit(b"\x1b[99;5u")
        popped, left = tui.out.find(POP, max(pushed, 0)), tui.out.rfind(LEAVE)
        check("E4", ended and 0 <= popped < left, "kitty: Ctrl+C exits; popped before leaving the alt screen",
              f"exited {ended}, pop at {popped}, leave at {left}")
    finally:
        tui.close()


def legacy():
    tui = Tui(kitty=False)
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
    tui = Tui(kitty=True, env={"ORCHESTRA_NO_KITTY_KEYS": "1"})
    try:
        tui.start()
        check("E9", PUSH not in tui.out, "ORCHESTRA_NO_KITTY_KEYS=1: protocol never pushed", "push found")
    finally:
        tui.close()


if __name__ == "__main__":
    BIN = os.environ["BIN"]
    if os.environ.get("ORCHESTRA_TEST") != "1" or not os.environ.get("ORCHESTRA_TMUX_SOCKET"):
        sys.exit("run it through tests/word_delete.sh (needs a private tmux server)")
    for case in (kitty, legacy, opted_out):
        try:
            case()
        except AssertionError as e:
            check(case.__name__, False, "setup", e)
    sys.exit(1 if failed else 0)
