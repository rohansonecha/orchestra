"""Stands in for Claude Code in a pane, for tests/delivery.sh.

Draws what Claude Code draws and writes the transcript rows it writes, as
`$HOME/fake-mode` says (read once, at the start):

  box            an input box; Enter appends a `user` row and clears the box
  late [secs]    blank for 4 s, or text that changes for `secs`; then `box`
  summary        the resume menu; typed text is dropped; Enter waits 3 s,
                 appends a `compact_boundary` row, then `box`
  summary-moved  the resume menu with its second line highlighted
  menu           the trust question; Enter writes $HOME/menu-answered
  busy           `box`, but the row is a `queue-operation` enqueue
  drop           `box`, but the text is cleared and nothing is written
  panel          `box`, but Enter draws a panel over the box, writes nothing
  slow-enter     `box`, but the first Enter is ignored

Every text entered with Enter in a box is also appended to $HOME/fake-entered.
"""

import datetime
import glob
import json
import os
import sys
import time
import tty

HOME = os.path.expanduser("~")
RULE = "─" * 60


def session_id(argv):
    for flag, value in zip(argv, argv[1:]):
        if flag in ("--resume", "--session-id"):
            return value
    sys.exit("fake-claude: no session id")


def draw(*lines):
    sys.stdout.write("\x1b[2J\x1b[H" + "\r\n".join(lines) + "\r\n")
    sys.stdout.flush()


def write(sid, **row):
    path = glob.glob(f"{HOME}/.claude/projects/*/{sid}.jsonl")[0]
    now = datetime.datetime.now(datetime.timezone.utc)
    row["timestamp"] = now.strftime("%Y-%m-%dT%H:%M:%S.") + f"{now.microsecond // 1000:03d}Z"
    row["sessionId"] = sid
    with open(path, "a") as f:
        f.write(json.dumps(row, ensure_ascii=False) + "\n")


def keys():
    """Each character typed into the pane."""
    while True:
        data = os.read(0, 65536)
        if not data:
            return
        yield from data.decode(errors="ignore")


def resume_menu(highlighted):
    options = [
        "Resume from summary (instant, recommended)",
        "Resume full session as-is",
        "Don't ask again",
    ]
    draw(
        "old conversation",
        RULE,
        "  This session is 18h 40m old and 350k tokens.",
        "  Resuming the full session uses a lot of your usage limits. "
        "Resuming from a summary uses less.",
        *(
            f"  {'❯' if i == highlighted else ' '} {i}. {o}"
            for i, o in enumerate(options, 1)
        ),
        "  enter to confirm · esc to cancel",
    )


def wait_for_enter(typed):
    for c in typed:
        if c == "\r":
            return


def box(sid, mode, typed):
    text, enters = "", 0

    def show():
        first, *rest = text.split("\n")
        draw("hello", "", RULE, f"❯ {first}", *(f"  {r}" for r in rest), RULE, "  ⏵⏵ auto mode on")

    show()
    for c in typed:
        if c == "\r":
            enters += 1
            if mode == "slow-enter" and enters == 1:
                continue
            with open(f"{HOME}/fake-entered", "a") as f:
                f.write(text + "\n")
            if mode == "panel":
                draw("hello", RULE, "  Usage", "  Total cost: $0.00", "  esc to cancel")
                continue
            if mode == "busy":
                write(sid, type="queue-operation", operation="enqueue", content=text)
            elif mode != "drop":
                write(sid, type="user", uuid="u", message={"role": "user", "content": text})
            text = ""
        elif c == "\n" or c >= " ":
            text += c
        show()


def main():
    if sys.argv[1:2] == ["agents"]:
        print("[]")
        return
    sid = session_id(sys.argv)
    with open(f"{HOME}/fake-mode") as f:
        mode, *arg = f.read().split()
    tty.setraw(0)
    typed = keys()
    if mode == "late" and arg:
        end = time.time() + float(arg[0])
        while time.time() < end:
            draw("loading", "a", "b", f"c {time.time()}")
            time.sleep(0.3)
    elif mode == "late":
        draw("")
        time.sleep(4)
    elif mode == "summary":
        resume_menu(1)
        wait_for_enter(typed)
        draw("old conversation", "", "Preparing the summary")
        time.sleep(3)
        write(sid, type="system", subtype="compact_boundary", content="Conversation compacted")
    elif mode == "summary-moved":
        resume_menu(2)
        wait_for_enter(typed)
    elif mode == "menu":
        draw(
            RULE,
            " Accessing workspace:",
            " /tmp/x",
            " ❯ No, exit",
            "   Yes, I trust this folder",
            " enter to confirm · esc to cancel",
        )
        wait_for_enter(typed)
        open(f"{HOME}/menu-answered", "w").close()
    box(sid, mode, typed)


main()
