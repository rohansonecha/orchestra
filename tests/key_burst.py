#!/usr/bin/env python3
"""tests/key_burst.py: write many keystrokes to a real orchestra TUI at once,
as a paste without bracketed paste or a slow ssh connection does, and send
nothing after them. Every key must be handled. Two cases stall the TUI in the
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
# the bytes, or "stall" the TUI between the halves of the paste: at any moment,
# or "stall after a wait", just after a wait for input ended without any)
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
# Built by key_burst.sh, on Linux only: stops the TUI at that moment.
STOP_LIB = os.environ.get("STOP_LIB")
if STOP_LIB:
    CASES["a paste cut by a stall after a wait"] = (PASTE, 0, 40, "stall after a wait")
STOP_FILE = f"{os.environ['HOME']}/stop-now"
GIVE_UP = 0.5  # INCOMPLETE_TIMEOUT in mio.rs
TRIES = 3  # of a case whose stall came too late to prove anything
TOO_LATE = "the TUI rightly gave up on the paste: it was stopped too late"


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


def wait_for(tui, want, seconds):
    """Wait until status(tui) is want. Returns whether it was, and what the
    TUI reported on the way: keys that are late still grow at the end, keys
    that are lost do not."""
    start, seen = time.monotonic(), []

    def done():
        now = status(tui)
        if not seen or seen[-1][1] != now:
            seen.append((time.monotonic() - start, now))
        return now == want

    ok = tui.pump(seconds, done)
    return ok, ", ".join(f"{at:.1f} s: {counts}" for at, counts in seen)


def stopped(tui):
    return os.waitpid(tui.pid, os.WUNTRACED | os.WNOHANG)[0] == tui.pid


def stall(tui, data, after_wait):
    """Write data in two halves; the second arrives while the TUI is stopped,
    for longer than it waits for the end of a sequence. Returns the seconds
    from the first half to the stop, or None if the TUI never stopped."""
    start = time.monotonic()
    os.write(tui.fd, data[:CUT])
    tui.pump(0.1)  # let it read the first half
    if after_wait:
        open(STOP_FILE, "w").close()
    else:
        os.kill(tui.pid, signal.SIGSTOP)
    if not tui.pump(10, lambda: stopped(tui)):
        return None
    took = time.monotonic() - start
    try:
        os.write(tui.fd, data[CUT:])
        time.sleep(GIVE_UP + 0.3)
    finally:
        os.kill(tui.pid, signal.SIGCONT)
    return took


def start(name):
    if CASES[name][3] != "stall after a wait":
        return Tui(os.environ["BIN"])
    return Tui(os.environ["BIN"], env={"LD_PRELOAD": STOP_LIB, "STOP_FILE": STOP_FILE})


def run(name, tui):
    data, keys, chars, how = CASES[name]
    if not tui.pump(20, lambda: status(tui)):
        return name, "the TUI wrote no status"
    took = 0
    if how.startswith("stall"):
        took = stall(tui, data, how == "stall after a wait")
        if took is None:
            return name, "the TUI did not stop"
    else:
        left = burst(tui, data, how == "resize")
        if left:
            return name, f"the TUI stopped reading: {left} of {len(data)} bytes not taken; {status(tui)}"
    ok, seen = wait_for(tui, (keys, chars), 30)
    if ok:
        print(f"{name}: (keys, prompt characters) at {seen}")
        return name, ""
    if took >= GIVE_UP:
        return name, TOO_LATE
    return name, f"(keys, prompt characters) are not {(keys, chars)} after 30 s; at {seen}"


def run_all(names):
    """{name: what is wrong, or ""}. Forks every TUI before any thread exists."""
    tuis = {name: start(name) for name in names}
    try:
        with ThreadPoolExecutor(len(tuis)) as pool:
            return dict(pool.map(run, tuis, tuis.values()))
    finally:
        for tui in tuis.values():
            tui.close()


if __name__ == "__main__":
    require_test_world("tests/key_burst.sh")
    results = run_all(CASES)
    for _ in range(TRIES - 1):
        late = [name for name, problem in results.items() if problem == TOO_LATE]
        if late:
            print(f"again, stopped too late: {', '.join(late)}")
            results.update(run_all(late))
    for name, problem in results.items():
        print(f"FAIL {name}: {problem}" if problem else f"ok {name}")
    sys.exit(any(results.values()))
