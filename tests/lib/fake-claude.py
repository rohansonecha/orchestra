"""Stands in for Claude Code in a pane, for tests/delivery.sh.

Draws what Claude Code draws and writes the transcript rows it writes, as
`$HOME/fake-mode` says (read once, at the start):

  box            an input box; Enter appends a `user` row and clears the box
  quotes         `box`, with the wrapper's "exited" message on the screen
  late [secs]    blank for 4 s, or text that changes for `secs`; then `box`
  wait           blank until $HOME/agent-go exists; then `box`
  works          a box; mid-turn while $HOME/fake-work exists; reads no input until
                 $HOME/fake-worked exists; then `box`
  summary        the resume menu; typed text is dropped; Enter waits 3 s,
                 appends a `compact_boundary` row, then `box`
  summary-moved  the resume menu with its second line highlighted
  menu           the trust question; Enter writes $HOME/menu-answered
  offer          the LSP plugin recommendation; Esc writes $HOME/offer-closed,
                 Enter $HOME/offer-installed; then `box`
  asks           `box`, but the first Enter also opens a permission prompt, with
                 the message above it; an Enter there goes in $HOME/fake-approved
  asks-early     `box`, but the first text typed opens that prompt, before Enter
  chat           `box`, and it answers "You said: <text>", also to the prompt
                 a new session starts with; while the file $HOME/fake-drop
                 exists it is `drop`. The text "open a panel" opens one
                 without options until a lone Esc closes it; what else is
                 typed there goes in $HOME/fake-panel-keys.
                 A text entered while $HOME/fake-busy exists gets a `user` row
                 and no answer: it stays at work, and what is entered then
                 goes in its queue. The texts `ask run`, `ask bare` and `ask form` open a prompt
                 with options (see `ask`). A text that starts with `!` is run
                 (see `shell`): the box is then in shell mode, `!` in place of
                 `❯`, until C-u and BSpace have cleared it
  busy           `box`, but the row is a `queue-operation` enqueue
  local          `box`, but as while a `!` command runs: Enter writes an `enqueue`
                 row without the text; the box says that messages wait. Once
                 $HOME/fake-local-done exists, each gets a `dequeue` and its
                 `user` row, and it is `box`
  local-new      `local`, but the `enqueue` rows are written only when the
                 command ends, as in a chat without a transcript
  drop           `box`, but the text is cleared and nothing is written
  panel          `box`, but Enter draws a panel over the box, writes nothing
  slow-enter     `box`, but the first Enter is ignored
  stalled        `box`, but once input arrives it reads nothing for 3 s, so
                 everything typed arrives in one read

Like Claude Code, it tells pasted from typed text by how it arrives (see
`keys`) and puts long pastes between tags in the row it writes.

Resumed with a prompt (`--resume <id> ... -- <prompt>`), it takes the prompt in
once the input box is first drawn, and writes its `user` row. While
$HOME/fake-notified exists it writes the queue's rows before it, as Claude Code
does when it starts with a background task's notification. A prompt that is one
word starting with `/` gets the row of a command.

Every text entered with Enter in a box, and such a prompt, is also appended to
$HOME/fake-entered.
"""

import codecs
import datetime
import glob
import html
import json
import os
import re
import select
import shlex
import subprocess
import sys
import textwrap
import threading
import time
import tty

HOME = os.path.expanduser("~")
RULE = "─" * 60
FIXTURES = f"{os.path.dirname(os.path.abspath(__file__))}/../../tui/src/web/fixtures"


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


def write_user(sid, text):
    write(sid, type="user", uuid="u", message={"role": "user", "content": text})


def write_answer(sid, text):
    answer = [{"type": "text", "text": text}]
    write(sid, type="assistant", uuid="a", message={"role": "assistant", "content": answer})


def say(sid, text):
    write_user(sid, text)
    write_answer(sid, f"You said: {text}")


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
unread = b""  # typed while a `!` command ran, for `keys`
TAG = 'pasted_content id="f00d"'


def keys():
    """What is typed into the pane, as (text, pasted) runs; Enter is ("\\r",
    False). Escape sequences split a read into runs, and a run of more than
    `LONG_PASTE` characters counts as a paste even without brackets."""
    decoder = codecs.getincrementaldecoder("utf-8")(errors="ignore")
    paste = None  # the text of the bracketed paste being read
    partial = ""  # an escape sequence cut by the end of a read
    global unread
    while True:
        data, unread = unread or os.read(0, 65536), b""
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
                for piece in re.split("([\r\x15\x7f])", run):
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
    write_user(sid, text)
    draw(f"❯ {text}", "", RULE, "  Usage", "  Total cost: $1.23", "  esc to cancel")
    # Not through `keys`, which holds a lone Esc back.
    # The Enter before it can come in the same read.
    while not (key := os.read(0, 64)).endswith(b"\x1b"):
        with open(f"{HOME}/fake-panel-keys", "ab") as f:
            f.write(key)
    write_answer(sid, "Panel closed")


def fixture(name):
    with open(f"{FIXTURES}/{name}") as f:
        return f.read()


def run_hook(argv, hook):
    """The PermissionRequest hook of --settings, as Claude Code runs it."""
    settings = json.loads(argv[argv.index("--settings") + 1])
    command = settings["hooks"]["PermissionRequest"][0]["hooks"][0]["command"]
    subprocess.run(["sh", "-c", command], input=hook.encode(), stdout=subprocess.DEVNULL)


def pressed(secs=None):
    """The keys of the next read, by tmux's names; none after `secs`."""
    if not select.select([0], [], [], secs)[0]:
        return []
    names = {"\r": "Enter", "\x1b[D": "Left", "\x1bOD": "Left"}
    data = os.read(0, 1024).decode(errors="ignore")
    keys = re.findall("\x1b[\\[O][A-Z]|.", data, re.DOTALL)
    for key in (names.get(k, k) for k in keys):
        if key in ("Enter", "Left") or key.isdigit():
            with open(f"{HOME}/fake-answers", "a") as f:
                f.write(key + "\n")
            yield key


def permission_screen(left):
    lines = fixture("rm.screen.txt").split("\n")
    top = next(i for i, l in enumerate(lines) if l.startswith(" Bash command"))
    lines = lines[top - 1 :]
    asks = lines.index(" Do you want to proceed?")
    lines[asks - 1 : asks - 1] = [
        " ⚠ Claude Code will automatically block this request in "
        f"{left // 60}:{left % 60:02d}, to avoid holding",
        " up an unattended session",
    ]
    return lines


def ask_permission():
    end = time.time() + 60
    while True:
        left = max(0, round(end - time.time()))
        draw(*permission_screen(left))
        for key in pressed(1):
            if key in "12" or key == "Enter":
                return key


def own_answer():
    """The text typed up to Enter."""
    text = ""
    while not text.endswith("\r"):
        text += os.read(0, 1024).decode(errors="ignore")
    with open(f"{HOME}/fake-answers", "a") as f:
        f.write(ESCAPE.sub("", text).strip() + "\n")


def ask_form():
    """Two questions; Left in the second one goes back to the first."""
    first = json.loads(fixture("ask.hook.json"))["tool_input"]["questions"][0]
    lines = fixture("ask.screen.txt").rstrip("\n").split("\n")
    second = lines[next(i for i, l in enumerate(lines) if l.startswith("  Ask  ")) - 1 :]
    own = len(first["options"]) + 1

    def draw_first(cursor):
        options = []
        for i, o in enumerate(first["options"], 1):
            sign = "❯" if i == cursor else " "
            options += [f"  {sign} {i}. {o['label']}", f"       {o['description']}"]
        draw(
            second[0],
            "  Ask  Colour   Toppings   Submit",
            "",
            f"  {first['question']}",
            *options,
            f"  {'❯' if own == cursor else ' '} {own}. Type something else",
            "",
            "  ↑/↓ to navigate · enter to select · ←/→ to switch · esc to cancel",
        )

    at = 1
    while True:
        if at == 1:
            draw_first(1)
        else:
            draw(*second)
        for key in pressed():
            if at == 1 and key != "Left":
                if key == str(own):
                    draw_first(own)
                    own_answer()
                at = 2
            elif at == 2 and key == "Left":
                at = 1
            elif at == 2 and key == "Enter":
                return key
            elif at == 2:
                row = next(i for i, l in enumerate(second) if f" {key}. [" in l)
                on = "[✔]" in second[row]
                second[row] = second[row].replace(*(("[✔]", "[ ]") if on else ("[ ]", "[✔]")))


def ask(sid, text):
    """Stops at a prompt of a real Claude Code, from tui/src/web/fixtures/:

    ask run    a command, recorded by the hook, that is blocked in 1:00
    ask bare   the same without the hook
    ask form   two questions; the first takes a typed answer too

    Each key goes in $HOME/fake-answers, and the reply is "answered <key>"."""
    write_user(sid, text)
    name = text.split()[1]
    if name != "bare":
        run_hook(sys.argv, fixture({"run": "rm", "form": "ask"}[name] + ".hook.json"))
    key = ask_form() if name == "form" else ask_permission()
    write_answer(sid, f"answered {key}")


def shell(sid, command):
    """Runs a `!` command as Claude Code does: its output goes in a file, the
    screen shows the last lines of it, and the transcript gets the command and
    its output only when it ends. A lone Esc, with nothing typed before it, stops
    it: the transcript then gets nothing. Returns whether it ended by itself."""
    global unread
    folder = f"{HOME}/claude-tmp/tasks"
    os.makedirs(folder, exist_ok=True)
    path = f"{folder}/{len(os.listdir(folder)) + 1}.output"
    width = os.get_terminal_size().columns
    # Its next lines are indented.
    lines = textwrap.wrap(command, width - 3, break_on_hyphens=False)
    lines = [f"!  {lines[0]}", *(f"  {l}" for l in lines[1:])]
    with open(path, "wb") as out:
        run = subprocess.Popen(
            ["bash", "-c", f"eval {shlex.quote(command)} < /dev/null"],
            stdout=out,
            stderr=subprocess.STDOUT,
        )

    def output():
        with open(path, errors="replace") as f:
            return f.read().rstrip("\n")

    start = time.time()
    while run.poll() is None:
        said = output().split("\n") if output() else []
        secs = f"({int(time.time() - start)}s)"
        more = len(said) - 3
        shown = [l[: width - 6] for l in said[-3:]]
        shown.append(f"… +{more} lines {secs}" if more > 0 else secs)
        if not said:
            shown = ["Running…"]
        # Without the frames before it, which tmux keeps and orchestra reads too.
        sys.stdout.write("\x1b[3J")
        draw(
            *lines,
            f"  ⎿ \u00a0{shown[0]}",
            *(f"     {l}" for l in shown[1:]),
            "     (ctrl+b twice to run in background)",
            "",
            RULE,
            "❯ ",
            RULE,
            "  ⏵⏵ auto mode on (shift+tab to cycle) · esc to interrupt",
        )
        if select.select([0], [], [], 0.5)[0]:
            key = os.read(0, 65536)
            if key == b"\x1b" and not unread:
                run.kill()
                run.wait()
                sys.stdout.write("\x1b[2J\x1b[3J")
                return False
            unread += key
    write_user(sid, f"<bash-input> {command}</bash-input>")
    said = html.escape(output(), quote=False) or "(Bash completed with no output)"
    write_user(sid, f"<bash-stdout>{said}</bash-stdout><bash-stderr></bash-stderr>")
    write_answer(sid, "Command done")
    sys.stdout.write("\x1b[2J\x1b[3J")
    return True


def entered(text):
    with open(f"{HOME}/fake-entered", "a") as f:
        f.write(text + "\n")


def take_prompt(sid, argv):
    """The prompt a session is resumed with; `start_chat` has a new one's."""
    if "--resume" in argv and "--" in argv:
        text = argv[-1]
        if os.path.exists(f"{HOME}/fake-notified"):
            write(sid, type="queue-operation", operation="enqueue")
            write(sid, type="queue-operation", operation="dequeue")
        command = text.startswith("/") and len(text.split()) == 1
        write_user(sid, f"<command-name>{text}</command-name>" if command else text)
        entered(text)


def box(sid, mode, typed):
    # `text` goes in the transcript, `shown` on the screen.
    text, shown, enters, pastes, working = "", "", 0, 0, False
    # A `!` command runs; what was entered meanwhile.
    local, waiting = mode in ("local", "local-new"), []
    lock = threading.RLock()  # for these two and the screen

    def show():
        with lock:
            redraw()

    def redraw():
        placeholder = "Press up to edit queued messages" if waiting and not shown else ""
        first, *rest = shown.split("\n")
        top = "The agent exited right after starting." if mode == "quotes" else "hello"
        prompt, status = f"❯ {first or placeholder}", "  ⏵⏵ auto mode on" + (" · esc to interrupt" if working or local else "")
        if mode == "chat" and first.startswith("!"):
            prompt, status = f"!\u00a0 {first[1:].strip()}", "  ! for shell mode"
        draw(top, "", RULE, prompt, *(f"  {r}" for r in rest), RULE, status)

    def waits(message):
        with lock:
            if local:
                waiting.append(message)
                if mode == "local":
                    write(sid, type="queue-operation", operation="enqueue")
            return local

    def command_ends():
        nonlocal local
        while not os.path.exists(f"{HOME}/fake-local-done"):
            time.sleep(0.1)
        with lock:
            local = False
            for _ in waiting if mode == "local-new" else []:
                write(sid, type="queue-operation", operation="enqueue")
            for message in waiting:
                write(sid, type="queue-operation", operation="dequeue")
                write_user(sid, message)
            waiting.clear()
            show()

    show()
    take_prompt(sid, sys.argv)
    if local:
        threading.Thread(target=command_ends, daemon=True).start()
    if mode == "stalled":
        # Not from the start: orchestra waits a few seconds before it types.
        select.select([0], [], [])
        time.sleep(3)
    for run, pasted in typed:
        if run == "\r" and not pasted:
            enters += 1
            if mode == "slow-enter" and enters == 1:
                continue
            entered(text)
            if mode == "panel":
                draw("hello", RULE, "  Usage", "  Total cost: $0.00", "  esc to cancel")
                continue
            if waits(text):
                pass
            elif mode == "busy" or working:
                write(sid, type="queue-operation", operation="enqueue", content=text)
            elif mode == "chat" and text.startswith("!") and text[1:].strip():
                if not shell(sid, text[1:].strip()):
                    shown = text
                    show()
                    continue
            elif mode == "chat" and os.path.exists(f"{HOME}/fake-busy"):
                write_user(sid, text)
                working = True
            elif mode == "chat" and text == "open a panel":
                chat_panel(sid, text)
            elif mode == "chat":
                if text in ("ask run", "ask bare", "ask form"):
                    ask(sid, text)
                elif not os.path.exists(f"{HOME}/fake-drop"):
                    say(sid, text)
            elif mode != "drop":
                write(sid, type="user", uuid="u", message={"role": "user", "content": text})
            if mode == "asks":
                permission_prompt(text, typed)
            text = shown = ""
        elif run == "\x15" and not pasted:
            # One line; the `!` of shell mode stays.
            shown = shown[: shown.rfind("\n") + 1] or ("!" if mode == "chat" and shown.startswith("!") else "")
            text = shown
        elif run == "\x7f" and not pasted:
            text, shown = text[:-1], shown[:-1]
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
        if mode == "asks-early":
            permission_prompt("an earlier message", typed)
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
    elif mode == "works":
        shown = None
        while not os.path.exists(f"{HOME}/fake-worked"):
            hint = " · esc to interrupt" if os.path.exists(f"{HOME}/fake-work") else ""
            # Only on a change: a pane read during a redraw could look idle.
            if hint != shown:
                draw("hello", "", RULE, "❯ ", RULE, f"  ⏵⏵ auto mode on{hint}")
                shown = hint
            time.sleep(0.1)
        # tmux keeps cleared frames in its scrollback, which orchestra reads too.
        sys.stdout.write("\x1b[2J\x1b[3J")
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
