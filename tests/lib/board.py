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
        """Go to the card in the last column. Ctrl+O shows that, or hides it
        when an earlier board left it shown."""
        self.check("the board is drawn", self.pump(20, lambda: "Projects:" in self.text()))
        for key in ([CTRL_O] + [RIGHT] * 9 + [DOWN] * 6) * 2:
            self.send(key)
            self.pump(0.3)
            if title in self.panel():
                break
        self.check("the card is selected", title in self.panel())
