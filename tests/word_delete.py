#!/usr/bin/env python3
"""tests/word_delete.py: type into the prompt of a real orchestra TUI under a
pty and delete words, as a terminal with the kitty keyboard protocol (iTerm2)
and as one without it.

The script plays the terminal: it answers orchestra's queries and keeps every
byte written, to check when the protocol is pushed and popped. Run it through
tests/word_delete.sh, which gives it a private tmux server and a temp HOME; it
refuses to run without one. Arguments name the cases to run (kitty, legacy,
opted_out, session_visit, session_keys); none runs them all.
"""
import fcntl, json, os, pty, re, struct, subprocess, sys, termios, time

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "lib"))
from tui import ATTRS_QUERY, Tui
from vt import COLS, ROWS

PUSH, POP = b"\x1b[>1u", b"\x1b[<1u"
ENTER, LEAVE = b"\x1b[?1049h", b"\x1b[?1049l"
CTRL_C = b"\x1b[99;5u"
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


def tmux(*args):
    """Run tmux on the private server; its stdout."""
    return subprocess.run(["tmux", "-L", os.environ["ORCHESTRA_TMUX_SOCKET"], *args],
                          check=True, capture_output=True, text=True).stdout


def seed_session():
    """One idle session, orch-0, whose pane shows AGENT PANE and an empty
    input box, then every byte it receives (cat -v). Made once."""
    home = os.environ["HOME"]
    root, now = f"{home}/.orchestra", int(time.time())
    if os.path.exists(f"{root}/sessions/orch-0"):
        return
    os.makedirs(f"{root}/sessions/orch-0")
    with open(f"{root}/sessions/orch-0/state.json", "w") as f:
        json.dump(dict(name="orch-0", prompt="Make a widget", worktree_path=home, created_at=now,
                       last_activity=now, state="Idle", id="aaaaaaaa-1111-2222-3333-000000000000",
                       backend="claude"), f)
    open(f"{root}/sessions/orch-0.ready", "w").close()  # else "still starting"
    rule = "─" * 30
    tmux("new-session", "-d", "-s", "orch-0",
         f"printf '%s\\n' 'AGENT PANE' '{rule}' '❯ ' '{rule}'; stty raw -echo; exec cat -v")
    subprocess.run([BIN, "tmux-setup"], check=True, stdout=subprocess.DEVNULL)


def open_session(tui):
    """Open orch-0 from the board; what orchestra wrote while doing so."""
    assert tui.pump(10, lambda: "Sessions (1)" in tui.screen.text()), "session not loaded:\n" + tui.screen.text()
    os.write(tui.fd, b"\t")  # from the board to the Sessions view
    assert tui.pump(5, lambda: "Make a widget" in tui.screen.text()), "session not listed:\n" + tui.screen.text()
    tui.pump(1)
    before = len(tui.out)
    os.write(tui.fd, b"\r")
    assert tui.pump(10, lambda: "AGENT PANE" in tui.screen.text()), "session not opened:\n" + tui.screen.text()
    tui.pump(1)
    return tui.out[before:]


def session_visit():
    """Open a session and detach: the protocol stays on while tmux has the terminal."""
    seed_session()
    tui = PromptTui(BIN, kitty=True)
    try:
        visit = open_session(tui)
        check("E10a", PUSH not in visit and POP not in visit, "opening a session keeps the protocol on",
              f"push at {visit.find(PUSH)}, pop at {visit.find(POP)}")
        before = len(tui.out)
        os.write(tui.fd, CTRL_C)  # detaches
        assert tui.pump(10, lambda: ENTER in tui.out[before:]), "still in the session:\n" + tui.screen.text()
        tui.pump(1)
        back = tui.out[before:]
        alt, popped, pushed = back.rfind(ENTER), back.find(POP), back.find(PUSH)
        check("E10b", back.count(POP) == back.count(PUSH) == 1 and alt < popped < pushed,
              "coming back pops, then pushes, on the alt screen",
              f"alt screen at {alt}, pop at {popped}, push at {pushed}")
        os.write(tui.fd, TYPED.encode())
        assert tui.pump(5, lambda: TYPED in tui.row()), "typed text not shown:\n" + tui.screen.text()
        tui.press("E10c", "after the visit CSI 127;3u deletes a word", b"\x1b[127;3u", "fix the ")
        ended = tui.quit(b"\x1b[99;5u")
        pushes, pops = tui.out.count(PUSH), tui.out.count(POP)
        check("E10d", ended and pushes == pops == 2, "Ctrl+C exits; every push is popped",
              f"exited {ended}, {pushes} pushes, {pops} pops")
    finally:
        tui.close()


def received(session):
    """What the session's pane received: the text after its input box."""
    return tmux("capture-pane", "-p", "-J", "-t", session).rpartition("─\n")[2].rstrip()


def key_case(case, what, session, fd, key, ok, wait):
    """Send key; what the pane then receives must satisfy ok within 3 s, and
    still do so a moment later. wait(seconds) lets the terminal run."""
    before = len(received(session))
    os.write(fd, key)
    end = time.monotonic() + 3
    while not ok(received(session)[before:]) and time.monotonic() < end:
        wait(0.05)
    wait(0.3)
    got = received(session)[before:]
    check(case, ok(got), what, repr(got))


def session_keys():
    """The delete keys and Esc inside an opened session, then Ctrl+U in a
    tmux session that is not orchestra's."""
    seed_session()
    tui = PromptTui(BIN, kitty=True)
    try:
        open_session(tui)
        for case, what, key, want in (
            ("E13", "Option+Delete (CSI 127;3u) deletes a word", b"\x1b[127;3u", "^[^?"),
            ("E14", "Ctrl+Delete (CSI 127;5u) deletes a word", b"\x1b[127;5u", "^[^?"),
            ("E15", "Ctrl+Delete without kitty (0x08) deletes a word", b"\x08", "^[^?"),
            ("E16", "Esc (CSI 27u) arrives as Esc", b"\x1b[27u", "^["),
            ("E17", "Shift+Delete (CSI 127;2u) arrives as Delete", b"\x1b[127;2u", "^?"),
            ("E22", "Shift+Tab (CSI 9;2u) arrives as Shift+Tab", b"\x1b[9;2u", "^[[Z"),
            ("E23", "Ctrl+_ (CSI 45;6u) arrives as Ctrl+_", b"\x1b[45;6u", "^_"),
            ("E28", "Ctrl+/ (CSI 47;5u) arrives as Ctrl+_", b"\x1b[47;5u", "^_"),
        ):
            key_case(case, f"session: {what}", "orch-0", tui.fd, key, lambda got: got == want, tui.pump)
        key_case("E18", "session: Cmd+Delete (0x15) clears the input before the next key", "orch-0", tui.fd,
                 b"\x15z", lambda got: got.startswith("^K") and got.endswith("^U^?z"), tui.pump)
        # Keys in one burst, as after ssh lag: tmux must not take them for a paste.
        key_case("E20", "session: Esc and Ctrl+Delete keep working in a burst of keys", "orch-0", tui.fd,
                 b"abc\x1b[27ude\x1b[127;5ufg", lambda got: got == "abc^[de^[^?fg", tui.pump)
        key_case("E21", "session: a pasted text arrives; the client stays attached", "orch-0", tui.fd,
                 b"\x1b[200~one two\nthree\x1b[201~",
                 lambda got: "one two" in got and "three" in got and tmux("list-clients", "-t", "orch-0"), tui.pump)
        # cat -v prints Ctrl+J as a line break; the raw terminal then indents "cd".
        key_case("E24", "session: Shift+Enter (CSI 13;2u) arrives as Ctrl+J", "orch-0", tui.fd,
                 b"ab\x1b[13;2ucd", lambda got: re.fullmatch(r"ab\n *cd", got), tui.pump)

        def scrolled_up():
            return tmux("display-message", "-p", "-t", "orch-0", "#{pane_in_mode}").strip() != "0"

        for case, what, key, want in (
            ("E25", "Option+Delete (CSI 127;3u) deletes a word", b"\x1b[127;3u", r"\^\[\^\?"),
            ("E26", "Ctrl+Delete (CSI 127;5u) deletes a word", b"\x1b[127;5u", r"\^\[\^\?"),
            ("E27", "Shift+Enter (CSI 13;2u) arrives as Ctrl+J", b"\x1b[13;2ucd", r"\n *cd"),
        ):
            tmux("copy-mode", "-t", "orch-0")
            assert scrolled_up(), "not in copy mode"
            key_case(case, f"scrolled up: {what}", "orch-0", tui.fd, key,
                     lambda got: re.fullmatch(want, got) and not scrolled_up(), tui.pump)
    finally:
        tui.close()

    tmux("new-session", "-d", "-s", "plain", "stty raw -echo; exec cat -v")
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
    client = subprocess.Popen(["tmux", "-L", os.environ["ORCHESTRA_TMUX_SOCKET"], "attach", "-t", "plain"],
                              stdin=slave, stdout=slave, stderr=slave, start_new_session=True,
                              env={**os.environ, "TERM": "xterm-256color"})
    try:
        end = time.monotonic() + 5
        while not tmux("list-clients", "-t", "plain") and time.monotonic() < end:
            time.sleep(0.05)
        time.sleep(0.5)
        key_case("E19", "a session that is not orchestra's gets Ctrl+U alone", "plain", master, b"\x15",
                 lambda got: got == "^U", time.sleep)
    finally:
        client.kill()
        client.wait()
        os.close(master)
        os.close(slave)
        tmux("kill-session", "-t", "=plain")


if __name__ == "__main__":
    BIN = os.environ["BIN"]
    if os.environ.get("ORCHESTRA_TEST") != "1" or not os.environ.get("ORCHESTRA_TMUX_SOCKET"):
        sys.exit("run it through tests/word_delete.sh (needs a private tmux server)")
    cases = (kitty, legacy, opted_out, session_visit, session_keys)
    for case in [c for c in cases if c.__name__ in sys.argv[1:]] or cases:
        try:
            case()
        except AssertionError as e:
            check(case.__name__, False, "setup", e)
    sys.exit(1 if failed else 0)
