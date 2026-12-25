#!/usr/bin/env python3
"""tests/key_burst.py: write many keystrokes to a real orchestra TUI at once,
as a paste without bracketed paste or a slow ssh connection does, and send
nothing after them. Every key must be handled. One case stalls the TUI in the
middle of a paste.

The counts come from the TUI's own status file (tui/src/health.rs), which it
rewrites every 2 s. Each case has its own TUI, and all run at the same time.
Run it through tests/key_burst.sh, which gives it a private tmux server and a
temp HOME; it refuses to run without one.
"""
import fcntl, os, re, signal, struct, sys, termios, time
from concurrent.futures import ThreadPoolExecutor

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "lib"))
from guard import require_test_world
from tui import Tui
from vt import COLS, ROWS

READ = 1024  # TTY_BUFFER_SIZE in mio.rs: the most bytes of one read
text = lambda n: (b"the quick brown fox " * (n // 20 + 1))[:n]

PASTE = b"\x1b[200~" + text(40) + b"\x1b[201~"
CUT = len(b"\x1b[200~") + 20  # half of the pasted text

# name: (bytes, keys in them, characters the prompt then holds, "resize" with
# the bytes, or "stall" the TUI between the halves of the paste)
CASES = {
    "one read": (text(500), 500, 500, ""),
    "one byte more than a read": (text(READ + 1), READ + 1, READ + 1, ""),
    "3,000 keys": (text(3000), 3000, 3000, ""),
    "10,000 keys": (text(10000), 10000, 10000, ""),
    # More text follows, so this Enter is a pasted line break.
    "Enter as the last byte of a read": (text(READ - 1) + b"\r" + text(500), READ + 500, READ + 500, ""),
    "3,000 keys and a resize": (text(3000), 3000, 3000, "resize"),
    "a paste cut by a stall": (PASTE, 0, 40, "stall"),
}


def status(tui):
    """(keys handled, characters in the prompt), or None before the first."""
    try:
        with open(f"{os.environ['HOME']}/.orchestra/logs/{tui.pid}.status") as f:
            s = f.read()
    except FileNotFoundError:
        return None
    keys, chars = re.search(r"\((\d+) keys so far", s), re.search(r"prompt (\d+) chars", s)
    return (int(keys[1]), int(chars[1])) if keys and chars else None


def burst(tui, data, resize):
    """Write data as fast as the terminal takes it, reading output meanwhile."""
    os.set_blocking(tui.fd, False)
    end = time.monotonic() + 10
    if resize:
        fcntl.ioctl(tui.fd, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS - 1, COLS, 0, 0))
    while data and time.monotonic() < end:
        try:
            data = data[os.write(tui.fd, data):]
        except BlockingIOError:
            tui.pump(0.01)
    os.set_blocking(tui.fd, True)
    return len(data)


def stall(tui, data):
    """Write data in two halves; the second arrives while the TUI is stopped,
    for longer than it waits for the end of a sequence (500 ms)."""
    os.write(tui.fd, data[:CUT])
    tui.pump(0.2)
    os.kill(tui.pid, signal.SIGSTOP)
    try:
        os.write(tui.fd, data[CUT:])
        time.sleep(0.8)
    finally:
        os.kill(tui.pid, signal.SIGCONT)
    return 0


def run(name):
    data, keys, chars, how = CASES[name]
    tui = tuis[name]
    if not tui.pump(20, lambda: status(tui)):
        return name, "the TUI wrote no status"
    left = stall(tui, data) if how == "stall" else burst(tui, data, how == "resize")
    if left:
        return name, f"the TUI stopped reading: {left} of {len(data)} bytes not taken; {status(tui)}"
    if not tui.pump(30, lambda: status(tui) == (keys, chars)):
        return name, f"(keys, prompt characters) are {status(tui)}, not {(keys, chars)}"
    return name, ""


if __name__ == "__main__":
    require_test_world("tests/key_burst.sh")
    # Fork before any thread exists.
    tuis = {name: Tui(os.environ["BIN"]) for name in CASES}
    try:
        with ThreadPoolExecutor(len(CASES)) as pool:
            results = list(pool.map(run, CASES))
    finally:
        for tui in tuis.values():
            tui.close()
    for name, problem in results:
        print(f"FAIL {name}: {problem}" if problem else f"ok {name}")
    sys.exit(any(problem for _, problem in results))
