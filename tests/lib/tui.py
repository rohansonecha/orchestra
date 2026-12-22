"""tests/lib/tui.py: run a real orchestra TUI under a pty and play its
terminal. It answers orchestra's queries and keeps every byte written."""
import fcntl, os, pty, select, signal, struct, termios, time

from vt import ROWS, COLS, Screen, replay

KITTY_QUERY, ATTRS_QUERY = b"\x1b[?u", b"\x1b[c"


class Tui:
    def __init__(self, binary, kitty=False, env=None):
        self.kitty = kitty
        self.out, self.answered = b"", 0
        self.screen, self.tail = Screen(), b""
        self.closed = False
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.environ.pop("ORCHESTRA_NO_KITTY_KEYS", None)
            os.environ.update(TERM="xterm-256color", COLORTERM="truecolor", **(env or {}))
            os.execv(binary, [binary])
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

    def close(self):
        """Kill the TUI, if it still runs, and close its terminal."""
        if self.pid:
            os.kill(self.pid, signal.SIGKILL)
            os.waitpid(self.pid, 0)
            self.pid = 0
        os.close(self.fd)
