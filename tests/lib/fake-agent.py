"""Stands in for pi or Codex in a pane, for tests/delivery.sh.

    fake-agent.py pi|codex [the agent's arguments]

Draws an input box as that agent does. Enter appends the text to
$HOME/fake-entered, writes a `user` row to the agent's newest transcript and
clears the box. Then it works while $HOME/fake-hold exists, writes the answer
"You said: <text>" and is idle. While $HOME/fake-error exists, pi's answer is an
API error instead. $HOME/fake-abort stops the work as Esc does: pi writes an
`aborted` row and no answer, and removes that file.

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
import sys
import time
import tty
import uuid

HOME = os.path.expanduser("~")
RULE = "─" * 60
ESCAPE = re.compile("\x1b\\[[0-9;?]*[A-Za-z~]")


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


def draw(agent, text, working=False):
    busy = ["Working... (esc to interrupt)"] if working else [""]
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


def main():
    agent, *args = sys.argv[1:]
    tty.setraw(0)
    while exists("fake-late"):
        time.sleep(0.1)
    decoder = codecs.getincrementaldecoder("utf-8")(errors="ignore")
    text = ""
    draw(agent, text)
    if agent == "codex":
        sys.stdout.write("\x1b[?2004h")
        sys.stdout.flush()
    drawn = time.monotonic()
    while data := os.read(0, 65536):
        typed = decoder.decode(data)
        if agent == "codex" and time.monotonic() - drawn < 2.5:
            typed = without_typed_marks(typed)
        for piece in re.split("(\r)", ESCAPE.sub("", typed)):
            if piece != "\r":
                text += piece
                continue
            if not text:
                continue
            if agent == "codex":
                if re.search(r"\$[a-z]+$", re.split(r"\s", text)[-1]):
                    continue
                text = text.strip()
            with open(f"{HOME}/fake-entered", "a") as f:
                f.write(text + "\n")
            path = transcript(agent, args)
            write(agent, path, "user", text)
            answer = f"You said: {text}"
            while exists("fake-hold"):
                if exists("fake-abort"):
                    os.remove(f"{HOME}/fake-abort")
                    answer = None
                    break
                draw(agent, "", working=True)
                time.sleep(0.1)
            write(agent, path, "assistant", answer)
            text = ""
        draw(agent, text)


main()
