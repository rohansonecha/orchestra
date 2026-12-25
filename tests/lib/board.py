"""tests/lib/board.py: the Kanban board of a real orchestra TUI, for tests."""
import os, sys

from tui import Tui

LEFT, RIGHT, UP, DOWN, ENTER, CTRL_O = "\x1b[D", "\x1b[C", "\x1b[A", "\x1b[B", "\r", "\x0f"
ALT_LEFT = "\x1b[1;3D"


class Board(Tui):
    def __init__(self):
        super().__init__(os.environ["BIN"])

    def text(self):
        return self.screen.text()

    def check(self, name, ok):
        """The first failure ends the test, with what the board shows."""
        if not ok:
            print(f"FAIL {name}\n{self.text()}")
            sys.exit(1)
        print(f"  ok: {name}", flush=True)

    def send(self, keys):
        os.write(self.fd, keys.encode())

    def panel(self):
        """The chat panel: what is right of the last column separator."""
        return "\n".join(r.rsplit("│", 1)[-1] for r in self.text().split("\n"))

    def select(self, title):
        """Go to the card in the last column, which Ctrl+O shows."""
        self.check("the board is drawn", self.pump(20, lambda: "Projects:" in self.text()))
        self.send(CTRL_O)
        self.pump(1)
        for key in [RIGHT] * 9 + [DOWN] * 4:
            if title in self.panel():
                break
            self.send(key)
            self.pump(0.3)
        self.check("the card is selected", title in self.panel())
