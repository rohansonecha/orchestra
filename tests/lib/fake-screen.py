"""An agent's terminal under a test's control, for tests/web_chat.sh: draws
what is in `$HOME/screen` whenever it changes, and appends every byte typed
into it to `$HOME/typed`."""

import os
import select
import sys
import tty

HOME = os.path.expanduser("~")
tty.setraw(0)
# Ask for pastes between brackets.
sys.stdout.write("\x1b[?2004h")
shown = None
while True:
    with open(f"{HOME}/screen") as f:
        screen = f.read()
    if screen != shown:
        shown = screen
        sys.stdout.write("\x1b[2J\x1b[3J\x1b[H" + screen.replace("\n", "\r\n"))
        sys.stdout.flush()
    if select.select([0], [], [], 0.05)[0]:
        data = os.read(0, 65536)
        if not data:
            break
        with open(f"{HOME}/typed", "ab") as f:
            f.write(data)
