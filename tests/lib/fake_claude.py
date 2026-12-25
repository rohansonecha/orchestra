#!/usr/bin/python3
"""Stands in for Claude Code in a Sailbox, for tests/remote.sh.

Draws an input box, writes the transcript and the process record Claude Code
writes, keeps its conversation over `--resume`, and does what it is told:

  run: <command>   run it, and answer with what it printed
  ask              open a menu, and answer with the option chosen
  work <seconds>   be busy that long
  new              go on in another conversation, as /clear does
  <anything else>  answer "you said: …"

The number of messages so far is on the screen and in every answer, so a test
sees one that was lost or came twice.
"""

import codecs
import datetime
import json
import os
import re
import select
import subprocess
import sys
import time
import tty
import uuid

HOME = os.environ["HOME"]
RULE = "─" * 60
PROJECT = f"{HOME}/.claude/projects/" + re.sub("[^A-Za-z0-9]", "-", os.getcwd())


def value(flag):
    return next((b for a, b in zip(sys.argv, sys.argv[1:]) if a == flag), None)


class Claude:
    def __init__(self):
        new, old = value("--session-id"), value("--resume")
        self.sid = new or old or sys.exit("fake-claude: no session id")
        self.lines, self.count = [], 0
        os.makedirs(PROJECT, exist_ok=True)
        if new and os.path.exists(self.path()):
            sys.exit(f"Session ID {new} is already in use")
        if old:
            if not os.path.exists(self.path()):
                sys.exit(f"No conversation found with session ID: {old}")
            with open(self.path()) as f:
                self.count = sum('"type": "user"' in line for line in f)
            self.lines.append(f"resumed after {self.count} messages")
        self.record()

    def path(self):
        return f"{PROJECT}/{self.sid}.jsonl"

    def record(self):
        os.makedirs(f"{HOME}/.claude/sessions", exist_ok=True)
        start = open("/proc/self/stat").read().rsplit(")", 1)[1].split()[19]
        with open(f"{HOME}/.claude/sessions/{os.getpid()}.json", "w") as f:
            json.dump({"pid": os.getpid(), "sessionId": self.sid, "procStart": start}, f)

    def write(self, kind, content):
        now = datetime.datetime.now(datetime.timezone.utc)
        row = {
            "type": kind, "uuid": str(uuid.uuid4()), "sessionId": self.sid, "cwd": os.getcwd(),
            "timestamp": now.strftime("%Y-%m-%dT%H:%M:%S.") + f"{now.microsecond // 1000:03d}Z",
            "message": {"role": kind, "content": content},
        }
        with open(self.path(), "a") as f:
            f.write(json.dumps(row, ensure_ascii=False) + "\n")

    def draw(self, *below):
        # In place: what is erased as a whole goes to tmux's scrollback, where
        # orchestra would still see the agent at work.
        rows = [*(line[:75] for line in self.lines[-10:]), "", *below]
        rows += [""] * (20 - len(rows))
        sys.stdout.write("\x1b[H" + "\r\n".join(f"{r}\x1b[K" for r in rows))
        sys.stdout.flush()

    def box(self, text=""):
        first, *rest = text.split("\n")
        self.draw(RULE, f"❯ {first}", *(f"  {r}" for r in rest), RULE, "  ⏵⏵ auto mode on")

    def busy(self):
        self.draw("✶ Doodling… (esc to interrupt)", RULE, "❯ ", RULE, "  ⏵⏵ auto mode on · esc to interrupt")

    def say(self, text):
        text = f"[{self.count}] {text}"
        self.write("assistant", [{"type": "text", "text": text}])
        self.lines += [f"● {line}" for line in text.split("\n")]

    def message(self, text, typed):
        self.count += 1
        self.write("user", text)
        self.lines.append(f"> {text}")
        self.busy()
        if text.startswith("run: "):
            r = subprocess.run(
                text[5:], shell=True, stdin=subprocess.DEVNULL, capture_output=True, text=True)
            self.say(f"exit {r.returncode}: {(r.stdout + r.stderr).strip()}")
        elif text == "ask":
            self.draw(RULE, " Tea or coffee?", " ❯ 1. Tea", "   2. Coffee", " Enter to select · Esc to cancel")
            for key in typed:
                if key in ("1", "2", "\r"):
                    self.say("chose " + ("coffee" if key == "2" else "tea"))
                    break
        elif text.startswith("work "):
            end = time.time() + float(text[5:])
            while time.time() < end:
                self.busy()
                time.sleep(0.3)
            self.say("worked")
        elif text == "new":
            self.sid = str(uuid.uuid4())
            self.record()
            self.write("user", "a new conversation")
            self.say("moved")
        else:
            self.say(f"you said: {text}")


def keys():
    """Single keys, or a whole paste."""
    decoder = codecs.getincrementaldecoder("utf-8")(errors="ignore")
    data = ""
    while True:
        more = os.read(0, 65536)
        if not more:
            return
        data += decoder.decode(more)
        while data:
            if data.startswith("\x1b[200~"):
                if "\x1b[201~" not in data:
                    break
                paste, data = data[6:].split("\x1b[201~", 1)
                yield "paste:" + paste.replace("\r", "\n")
                continue
            code = re.match("\x1b\\[[0-9;?<]*[A-Za-z~]", data)
            if code:
                data = data[code.end():]
            elif data[0] == "\x1b" and len(data) < 6 and select.select([0], [], [], 0.05)[0]:
                break
            else:
                key, data = data[0], data[1:]
                yield key


def main():
    if sys.argv[1:2] == ["agents"]:
        return print("[]")
    if "-p" in sys.argv:
        return print("ok")
    tty.setraw(0)
    sys.stdout.write("\x1b[?2004h")
    claude, typed, text = Claude(), keys(), ""
    if "--" in sys.argv:
        claude.message(sys.argv[sys.argv.index("--") + 1], typed)
    claude.box()
    for key in typed:
        if key == "\r":
            if text.strip():
                claude.message(text, typed)
            text = ""
        elif key.startswith("paste:"):
            text += key[6:]
        elif key in ("\x7f", "\x15"):
            text = text[:-1] if key == "\x7f" else ""
        elif key >= " " or key == "\n":
            text += key
        claude.box(text)


main()
