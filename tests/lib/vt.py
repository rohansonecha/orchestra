"""tests/lib/vt.py: a small terminal emulator for tests that read orchestra's
raw output from a pty."""
import re, unicodedata

ROWS, COLS = 53, 214
TOKEN = re.compile(
    rb"\x1b\[(?P<params>[?<>=0-9;]*)(?P<final>[@-~])|\x1b[^\[]|(?P<char>[\x20-\x7e]|[\xc2-\xdf][\x80-\xbf]|[\xe0-\xef][\x80-\xbf]{2}|[\xf0-\xf4][\x80-\xbf]{3})|[\x00-\x1a\x1c-\x1f]"
)


class Screen:
    """Just enough of a terminal for what ratatui writes."""

    def __init__(self):
        self.x = self.y = 0
        self.visible = True
        self.sync = False
        self.cells = [[" "] * COLS for _ in range(ROWS)]

    def feed(self, m):
        if m["char"]:
            ch = m["char"].decode()
            if self.x < COLS:
                self.cells[self.y][self.x] = ch
            self.x += 2 if unicodedata.east_asian_width(ch) in "WF" else 1
        elif m["final"] == b"H":
            p = [int(v or 1) for v in (m["params"] or b"1;1").split(b";")]
            self.y, self.x = p[0] - 1, p[1] - 1
        elif m["final"] == b"J":
            self.cells = [[" "] * COLS for _ in range(ROWS)]
        elif m["params"] == b"?25" :
            self.visible = m["final"] == b"h"
        elif m["params"] == b"?2026":
            self.sync = m["final"] == b"h"

    def text(self):
        return "\n".join("".join(r).rstrip() for r in self.cells)


def replay(screen, data, record=None):
    """Feed `data`; returns the bytes of an unfinished sequence at its end."""
    pos = 0
    while pos < len(data):
        m = TOKEN.match(data, pos)
        if not m:
            break
        pos = m.end()
        screen.feed(m)
        if record is not None:
            record.append((screen.visible, screen.x, screen.y, screen.sync))
    return data[pos:]
