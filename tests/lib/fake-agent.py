"""Stands in for pi or Codex in a pane, for tests/delivery.sh.

    fake-agent.py pi|codex [the agent's arguments]

Draws an input box as that agent does. Enter appends the text to
$HOME/fake-entered, writes a `user` row to the agent's newest transcript and
clears the box. Then it works while $HOME/fake-hold exists, writes the answer
"You said: <text>" and is idle. While $HOME/fake-error exists, pi's answer is an
API error instead. $HOME/fake-abort stops the work as Esc does: pi writes an
`aborted` row and no answer, and removes that file.

While it works and $HOME/fake-queue exists, Enter puts the text into a queue in
memory, drawn as the real agents do, without a `user` row. $HOME/fake-take makes
it take the oldest one in, and removes that file. When the work ends it takes the
others in, one row each, and answers. When it is killed the queue is gone.

While $HOME/fake-late exists it draws nothing and reads nothing.

Codex asks for bracketed pastes. For 2.5 s after it first drew its box it drops
every `?` that is typed and not pasted, as the real one does until its
background server runs. When the last word is like `$x`, its list of suggestions
takes the Enter and the text stays in the box; a space after the word closes the
list. Codex removes the whitespace around the text it enters.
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
import uuid

HOME = os.path.expanduser("~")
RULE = "─" * 60
ESCAPE = re.compile("\x1b\\[[0-9;?]*[A-Za-z~]")
DECODER = codecs.getincrementaldecoder("utf-8")(errors="ignore")


def exists(name):
    return os.path.exists(f"{HOME}/{name}")


def transcript(agent, args):
    if agent == "pi":
        files = glob.glob(args[args.index("--session-dir") + 1] + "/*.jsonl")
    else:
        files = glob.glob(f"{HOME}/.codex/sessions/**/*.jsonl", recursive=True)
    return max(files, key=os.path.getmtime)


def write(agent, path, role, text):
    """A row in the format of `append_pi` or `write_codex` (history.rs)."""
    now = datetime.datetime.now(datetime.timezone.utc)
    row = {"timestamp": now.strftime("%Y-%m-%dT%H:%M:%S.") + f"{now.microsecond // 1000:03d}Z"}
    if agent == "pi":
        with open(path) as f:
            rows = [json.loads(line) for line in f]
        parents = [r["id"] for r in rows if r["type"] != "session"]
        message = {"role": role, "content": [{"type": "text", "text": text}]}
        if role == "assistant" and text is None:
            message |= {"content": [], "stopReason": "aborted", "errorMessage": "Operation aborted"}
        elif role == "assistant" and exists("fake-error"):
            message |= {"content": [], "stopReason": "error", "errorMessage": "429 usage limit"}
        elif role == "assistant":
            message["stopReason"] = "stop"
        row |= {
            "type": "message",
            "id": uuid.uuid4().hex[:8],
            "parentId": parents[-1] if parents else None,
            "message": message,
        }
    else:
        kind = "input_text" if role == "user" else "output_text"
        content = [{"type": kind, "text": text}]
        row |= {"type": "response_item", "payload": {"type": "message", "role": role, "content": content}}
    with open(path, "a") as f:
        f.write(json.dumps(row, ensure_ascii=False) + "\n")


def draw(agent, text, working=False, queue=()):
    busy = ["Working... (esc to interrupt)"] if working else [""]
    items = [" ".join(t.split()) for t in queue]
    if items and agent == "pi":
        busy += [f"Steering: {t}" for t in items]
    elif items:
        busy += ["• Messages to be submitted after next tool call", *(f"  ↳ {t}" for t in items), ""]
    first, *rest = text.split("\n")
    if agent == "pi":
        lines = ["pi", *busy, RULE, first, *rest, RULE, "~/proj", "?/1M"]
    else:
        lines = ["Codex", *busy, f"› {first}", *(f"  {r}" for r in rest), "", "? for shortcuts"]
    # Not a clear of the whole screen: tmux would keep that frame in its
    # scrollback, which orchestra reads too.
    sys.stdout.write("\x1b[H" + "".join(f"{line}\x1b[K\r\n" for line in lines) + "\x1b[J")
    sys.stdout.flush()


def without_typed_marks(data):
    """`data` without the `?` outside bracketed pastes."""
    out, pasted = "", False
    for piece in re.split("(\x1b\\[20[01]~)", data):
        if piece == "\x1b[200~":
            pasted = True
        elif piece == "\x1b[201~":
            pasted = False
        elif not pasted:
            piece = piece.replace("?", "")
        out += piece
    return out


def typed(data, starting=False):
    """The text and the Enters ("\r") in what the terminal sent."""
    text = DECODER.decode(data)
    if starting:
        text = without_typed_marks(text)
    return re.split("(\r)", ESCAPE.sub("", text))


def listed(agent, text):
    """Whether Codex's list of suggestions takes the Enter after `text`."""
    return agent == "codex" and re.search(r"\$[a-z]+$", re.split(r"\s", text)[-1])


def entered(text):
    with open(f"{HOME}/fake-entered", "a") as f:
        f.write(text + "\n")


def work(agent, path):
    """Work while $HOME/fake-hold exists. Whether Esc stopped it, and what is in
    the queue at the end."""
    text, queue = "", []
    while exists("fake-hold"):
        if exists("fake-abort"):
            os.remove(f"{HOME}/fake-abort")
            return True, queue
        if queue and exists("fake-take"):
            os.remove(f"{HOME}/fake-take")
            write(agent, path, "user", queue.pop(0))
        draw(agent, text, working=True, queue=queue)
        if not exists("fake-queue"):
            time.sleep(0.1)
        elif select.select([0], [], [], 0.1)[0]:
            for piece in typed(os.read(0, 65536)):
                if piece != "\r":
                    text += piece
                elif text and not listed(agent, text):
                    text = text.strip() if agent == "codex" else text
                    entered(text)
                    queue.append(text)
                    text = ""
    return False, queue


def main():
    agent, *args = sys.argv[1:]
    tty.setraw(0)
    while exists("fake-late"):
        time.sleep(0.1)
    text = ""
    draw(agent, text)
    if agent == "codex":
        sys.stdout.write("\x1b[?2004h")
        sys.stdout.flush()
    drawn = time.monotonic()
    while data := os.read(0, 65536):
        for piece in typed(data, agent == "codex" and time.monotonic() - drawn < 2.5):
            if piece != "\r":
                text += piece
                continue
            if not text:
                continue
            if listed(agent, text):
                continue
            if agent == "codex":
                text = text.strip()
            entered(text)
            path = transcript(agent, args)
            write(agent, path, "user", text)
            stopped, queue = work(agent, path)
            write(agent, path, "assistant", None if stopped else f"You said: {text}")
            for queued in queue:
                write(agent, path, "user", queued)
                write(agent, path, "assistant", f"You said: {queued}")
            text = ""
        draw(agent, text)


main()
