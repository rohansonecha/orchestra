"""Stands in for Claude Code in a pane, for tests/delivery.sh.

Draws what Claude Code draws and writes the transcript rows it writes, as
`$HOME/fake-mode` says (read once, at the start):

  box            an input box; Enter appends a `user` row and clears the box
  quotes         `box`, with the wrapper's "exited" message on the screen
  late [secs]    blank for 4 s, or text that changes for `secs`; then `box`
  wait           blank until $HOME/agent-go exists; then `box`
  summary        the resume menu; typed text is dropped; Enter waits 3 s,
                 appends a `compact_boundary` row, then `box`
  summary-moved  the resume menu with its second line highlighted
  menu           the trust question; Enter writes $HOME/menu-answered
  offer          the LSP plugin recommendation; Esc writes $HOME/offer-closed,
                 Enter $HOME/offer-installed; then `box`
  asks           `box`, but the first Enter also opens a permission prompt, with
                 the message above it; an Enter there goes in $HOME/fake-approved
  chat           `box`, and it answers "You said: <text>", also to the prompt
                 a new session starts with; while the file $HOME/fake-drop
                 exists it is `drop`. The text "open a panel" opens one
                 without options until a lone Esc closes it; what else is
                 typed there goes in $HOME/fake-panel-keys
  busy           `box`, but the row is a `queue-operation` enqueue
  drop           `box`, but the text is cleared and nothing is written
  panel          `box`, but Enter draws a panel over the box, writes nothing
  slow-enter     `box`, but the first Enter is ignored
  stalled        `box`, but once input arrives it reads nothing for 3 s, so
                 everything typed arrives in one read

Like Claude Code, it tells pasted from typed text by how it arrives (see
`keys`) and puts long pastes between tags in the row it writes.

Every text entered with Enter in a box is also appended to $HOME/fake-entered.
"""

import codecs
import datetime
import glob
import json
import os
import re
import select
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


def say(sid, text):
    write(sid, type="user", uuid="u", message={"role": "user", "content": text})
    answer = [{"type": "text", "text": f"You said: {text}"}]
    write(sid, type="assistant", uuid="a", message={"role": "assistant", "content": answer})


def start_chat(sid, argv):
    """A new session's transcript."""
    if glob.glob(f"{HOME}/.claude/projects/*/{sid}.jsonl"):
        return
    folder = f"{HOME}/.claude/projects/" + re.sub("[^A-Za-z0-9-]", "-", os.getcwd())
    os.makedirs(folder, exist_ok=True)
    open(f"{folder}/{sid}.jsonl", "w").close()
    if "--" in argv:
        say(sid, argv[-1])


# An escape sequence: End, arrows, and the brackets around a paste.
ESCAPE = re.compile("(\x1b\\[[0-9;?]*[A-Za-z~])")
LONG_PASTE = 800
TAG = 'pasted_content id="f00d"'


def keys():
    """What is typed into the pane, as (text, pasted) runs; Enter is ("\\r",
    False). Escape sequences split a read into runs, and a run of more than
    `LONG_PASTE` characters counts as a paste even without brackets."""
    decoder = codecs.getincrementaldecoder("utf-8")(errors="ignore")
    paste = None  # the text of the bracketed paste being read
    partial = ""  # an escape sequence cut by the end of a read
    while True:
        data = os.read(0, 65536)
        if not data:
            return
        data = partial + decoder.decode(data)
        cut = re.search("\x1b(\\[[0-9;?]*)?$", data)
        partial = cut.group() if cut else ""
        data = data[: len(data) - len(partial)]
        for run in ESCAPE.split(data):
            if run == "\x1b[200~":
                paste = ""
            elif run == "\x1b[201~":
                if paste is not None:
                    yield paste.replace("\r\n", "\n").replace("\r", "\n"), True
                paste = None
            elif paste is not None:
                paste += run
            elif not run or ESCAPE.fullmatch(run):
                continue
            elif len(run) > LONG_PASTE:
                yield run.replace("\r", "\n"), True
            else:
                for piece in re.split("(\r)", run):
                    if piece:
                        yield piece, False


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
    for run, pasted in typed:
        if run == "\r" and not pasted:
            return


def permission_prompt(message, typed):
    """Stays open; records each Enter."""
    draw(
        "Working",
        *(f"  {line}" for line in message.split("\n")),
        RULE,
        " Bash command",
        "   rm -rf build",
        " Do you want to proceed?",
        " ❯ 1. Yes",
        "   2. No",
        " Esc to cancel · Tab to amend",
    )
    for run, pasted in typed:
        if run == "\r" and not pasted:
            with open(f"{HOME}/fake-approved", "a") as f:
                f.write("Enter\n")


def chat_panel(sid, text):
    """A panel without options, open until a lone Esc."""
    write(sid, type="user", uuid="u", message={"role": "user", "content": text})
    draw(f"❯ {text}", "", RULE, "  Usage", "  Total cost: $1.23", "  esc to cancel")
    # Not through `keys`, which holds a lone Esc back.
    while (key := os.read(0, 64)) != b"\x1b":
        with open(f"{HOME}/fake-panel-keys", "ab") as f:
            f.write(key)
    answer = [{"type": "text", "text": "Panel closed"}]
    write(sid, type="assistant", uuid="a", message={"role": "assistant", "content": answer})


def box(sid, mode, typed):
    # `text` goes in the transcript, `shown` on the screen.
    text, shown, enters, pastes = "", "", 0, 0

    def show():
        first, *rest = shown.split("\n")
        top = "The agent exited right after starting." if mode == "quotes" else "hello"
        draw(top, "", RULE, f"❯ {first}", *(f"  {r}" for r in rest), RULE, "  ⏵⏵ auto mode on")

    show()
    if mode == "stalled":
        # Not from the start: orchestra waits a few seconds before it types.
        select.select([0], [], [])
        time.sleep(3)
    for run, pasted in typed:
        if run == "\r" and not pasted:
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
            elif mode == "chat" and text == "open a panel":
                chat_panel(sid, text)
            elif mode == "chat":
                if not os.path.exists(f"{HOME}/fake-drop"):
                    say(sid, text)
            elif mode != "drop":
                write(sid, type="user", uuid="u", message={"role": "user", "content": text})
            if mode == "asks":
                permission_prompt(text, typed)
            text = shown = ""
        elif pasted and (len(run) > LONG_PASTE or run.count("\n") > 2):
            pastes += 1
            lines = run.count("\n")
            text += f"\n\n<{TAG}>\n{run}\n</{TAG}>\n"
            shown += f"[Pasted text #{pastes} +{lines} lines]"
        else:
            run = "".join(c for c in run if c == "\n" or c >= " ")
            if text.endswith(f"</{TAG}>\n") and not run.startswith("\n"):
                text += "\n"
            text += run
            shown += run
        show()


def main():
    if sys.argv[1:2] == ["agents"]:
        print("[]")
        return
    sid = session_id(sys.argv)
    with open(f"{HOME}/fake-mode") as f:
        mode, *arg = f.read().split()
    if mode == "chat":
        start_chat(sid, sys.argv)
    tty.setraw(0)
    # Ask for pastes between brackets.
    sys.stdout.write("\x1b[?2004h")
    sys.stdout.flush()
    typed = keys()
    if mode == "late" and arg:
        end = time.time() + float(arg[0])
        while time.time() < end:
            draw("loading", "a", "b", f"c {time.time()}")
            time.sleep(0.3)
    elif mode == "late":
        draw("")
        time.sleep(4)
    elif mode == "wait":
        draw("")
        while not os.path.exists(f"{HOME}/agent-go"):
            time.sleep(0.1)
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
    elif mode == "offer":
        draw(
            "● All done.",
            RULE,
            "  LSP plugin recommendation",
            "",
            "  Plugin: rust-analyzer-lsp",
            "  Install this LSP plugin?",
            "  ❯ 1. Not now",
            "    2. Yes, install",
            "",
            "  enter to confirm · esc to cancel",
        )
        # Not through `keys`, which holds a lone Esc back.
        while (key := os.read(0, 64)) not in (b"\x1b", b"\r"):
            pass
        name = "offer-closed" if key == b"\x1b" else "offer-installed"
        open(f"{HOME}/{name}", "w").close()
    box(sid, mode, typed)


main()
