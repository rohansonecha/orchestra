#!/usr/bin/env python3
"""tests/typing.py: type into the Kanban reply box of a real orchestra TUI
under a pty, and check what the terminal receives.

  BIN=<orchestra> python3 tests/typing.py [--link-ms N] [--keys N]

It seeds a temp HOME with a board and one working session (so the spinner
animates), records the TUI's raw output while typing, and reports:

  - stray cursor: places where the stream, cut anywhere, leaves a VISIBLE
    cursor that is at neither this frame's nor the last frame's input
    position. A slow link can stop at any of them; it must be 0.
  - key-to-echo time: from writing a key to the pty until the frame that
    shows it has fully arrived.
  - bytes per key, with only the spinner moving, and while nothing changes
    (must be 0); and that orchestra exits when its terminal closes.

--link-ms delays each direction by 0.5-1.5 times that many ms, to show what
a network link adds. Run it through tests/typing.sh, which gives it a
private tmux server; it refuses to run without one.
"""
import argparse, fcntl, json, os, pty, random, re, select, signal, sqlite3
import statistics, struct, subprocess, sys, termios, time

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "lib"))
from guard import require_test_world
from vt import ROWS, COLS, TOKEN, Screen, replay


def seed(home, title="Make widget {} faster"):
    """A board with 24 tasks titled `title`; the first one's agent is mid-turn."""
    root = f"{home}/.orchestra"
    os.makedirs(f"{root}/logs", exist_ok=True)
    now = int(time.time())
    ids = [f"aaaaaaaa-1111-2222-3333-{i:012d}" for i in range(24)]
    phases = ["plan", "implementation", "testing", "review"]
    for i, sid in enumerate(ids):
        os.makedirs(f"{root}/sessions/orch-{i}")
        with open(f"{root}/sessions/orch-{i}/state.json", "w") as f:
            json.dump(dict(name=f"orch-{i}", prompt=title.format(i), worktree_path=home,
                           created_at=now - i, last_activity=now - i, state="Working", id=sid,
                           backend="claude"), f)
    subprocess.run([BIN, "task", "list"], stdout=subprocess.DEVNULL, check=True)
    db = sqlite3.connect(f"{root}/orchestra.db")
    db.execute("INSERT OR IGNORE INTO projects (name, created_at) VALUES ('demo', 1)")
    for i, sid in enumerate(ids):
        db.execute("INSERT INTO tasks (id, project, phase, created_at, updated_at) VALUES (?,'demo',?,?,?)",
                   (sid, phases[i % 4], now - i, now - i))
        db.execute("INSERT INTO task_sessions VALUES (?,?,'orchestrator',?)", (sid, sid, now - i))
    db.commit()
    db.close()
    slug = re.sub(r"[^A-Za-z0-9]", "-", home)
    os.makedirs(f"{home}/.claude/projects/{slug}")
    with open(f"{home}/.claude/projects/{slug}/{ids[0]}.jsonl", "w") as f:
        for n in range(60):
            for role, body in (("user", f"question {n}: why is it slow?"),
                               ("assistant", [{"type": "text", "text": f"Answer {n}. " + "It reads the file again. " * 12}])):
                f.write(json.dumps(dict(type=role, sessionId=ids[0], uuid=f"{role}-{n}",
                                        timestamp="2026-01-01T00:00:00Z",
                                        message=dict(role=role, content=body))) + "\n")
    with open(f"{root}/view.json", "w") as f:
        json.dump(dict(mode="kanban", phase="plan", task=ids[0]), f)
    with open(f"{root}/config.json", "w") as f:
        json.dump(dict(default_backend="claude", kanban_rhs_pct=61), f)
    subprocess.run(["tmux", "-L", os.environ["ORCHESTRA_TMUX_SOCKET"], "new-session", "-d", "-s", "orch-0",
                    "-x", "120", "-y", "30",
                    "printf '\\n* Doodling... (12s)\\n  esc to interrupt\\n'; exec sleep 600"], check=True)


class Tui:
    def __init__(self, link_ms):
        self.link = link_ms / 1000
        self.rng = random.Random(1)
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            # Started like this, only orchestra itself notices a closed terminal.
            signal.signal(signal.SIGHUP, signal.SIG_IGN)
            os.environ.update(TERM="xterm-256color", COLORTERM="truecolor")
            os.execv(BIN, [BIN])
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
        self.keys, self.out = [], []  # (due, bytes) in flight, each way
        self.reads = []               # (arrival, bytes)

    def due(self, queue):
        d = time.monotonic() + self.link * self.rng.uniform(0.5, 1.5)
        return max(d, queue[-1][0]) if queue else d  # a link keeps its order

    def key(self, data):
        self.keys.append((self.due(self.keys), data))

    def pump(self, until, stop=None):
        """Move bytes both ways until `until`, or until stop() is true."""
        while (now := time.monotonic()) < until:
            while self.keys and self.keys[0][0] <= now:
                os.write(self.fd, self.keys.pop(0)[1])
            while self.out and self.out[0][0] <= now:
                self.reads.append(self.out.pop(0))
                if stop and stop():
                    return True
            nxt = min([until] + [q[0][0] for q in (self.keys, self.out) if q])
            if select.select([self.fd], [], [], max(0, nxt - time.monotonic()))[0]:
                self.out.append((self.due(self.out), os.read(self.fd, 65536)))
        return False


def stray_cursors(log):
    """Offsets from the input of every visible cursor that is not where a
    frame leaves it. Any of them can be what the terminal shows when the
    stream stops there."""
    ends = {i for i, (_, _, _, sync) in enumerate(log) if i and log[i - 1][3] and not sync}
    ends |= {i for i, (v, *_) in enumerate(log) if v and (i + 1 == len(log) or not log[i + 1][0])}
    off = []
    rest = [(i, log[i][1], log[i][2]) for i in sorted(ends)]
    for i, (v, x, y, _) in enumerate(log):
        after = next((r for r in rest if r[0] >= i), None)
        before = next((r for r in reversed(rest) if r[0] < i), None)
        near = [r[1:] for r in (before, after) if r]
        if v and near and (x, y) not in near:
            off.append((x - near[-1][0], y - near[-1][1]))
    return off


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--link-ms", type=float, default=0)
    ap.add_argument("--keys", type=int, default=120, help="more than one reply line (about 125) reports the wrap as a miss")
    ap.add_argument("--gap-ms", type=float, default=90, help="time between keys")
    ap.add_argument("--show", action="store_true", help="print the screen")
    args = ap.parse_args()
    home = os.environ["HOME"]
    seed(home)
    tui = Tui(args.link_ms)
    t = time.monotonic
    screen, tail = Screen(), b""

    def shows(text, secs):
        """Read what the TUI draws until the screen has `text`, or time is up."""
        def seen():
            nonlocal tail
            tail = replay(screen, tail + tui.reads.pop()[1])
            return text in screen.text()
        return text in screen.text() or tui.pump(t() + secs, seen)

    # Slow on a busy runner.
    spins = shows("Working", 30) and shows("click here to reply", 30)
    if spins:
        shows("replying", 1)  # the first frames may still move the reply box
    for _ in range(3):
        rows = screen.text().split("\n")
        row = next((i for i, r in enumerate(rows) if "click here to reply" in r), 0) + 1
        tui.key(f"\x1b[<0;150;{row}M\x1b[<0;150;{row}m".encode())
        if shows("replying", 5):
            break
    tui.pump(t() + 1)
    for _, d in tui.reads:
        tail = replay(screen, tail + d)
    if args.show:
        print(screen.text())
    assert spins and "Working" in screen.text(), "the spinner is not running:\n" + screen.text()
    assert "replying" in screen.text(), "the reply box is not focused:\n" + screen.text()
    tui.reads.clear()

    # Nobody types; only the spinner moves. The process writes far more than
    # the terminal gets (sqlite, status files), so /proc's wchar misleads.
    def wchar():
        return int(re.search(r"wchar: (\d+)", open(f"/proc/{tui.pid}/io").read())[1])

    w0 = wchar()
    tui.pump(t() + 4)
    spinner, all_writes = sum(len(d) for _, d in tui.reads) / 4, (wchar() - w0) / 4
    for _, d in tui.reads:
        tail = replay(screen, tail + d)
    tui.reads.clear()

    log = []  # (cursor visible, x, y, sync) after every token

    def arrived():
        nonlocal tail, total
        total += len(tui.reads[-1][1])
        tail = replay(screen, tail + tui.reads[-1][1], log)

    # Steady typing, one key at a time. A key has echoed once its cell is
    # drawn and the cursor shows right after it. No letter repeats in a row,
    # so each key changes its cell.
    text = "".join("the quick brown fox jumps over a lazy dog "[i % 42] for i in range(args.keys)).replace(" ", "-")
    echoes, missed, total = [], 0, 0
    start = t()
    for ch in text:
        sent, (x, y) = t(), (screen.x, screen.y)

        def echoed():
            arrived()
            return screen.visible and (screen.x, screen.y) == (x + 1, y) and screen.cells[y][x] == ch

        tui.key(ch.encode())
        if tui.pump(sent + 3, echoed):
            echoes.append((t() - sent) * 1000)
        else:
            missed += 1
        tui.pump(sent + args.gap_ms / 1000, arrived)
    typed_s, typed_bytes = t() - start, total
    strays = {"steady typing": stray_cursors(log)}

    # What else Rohan's hands do, with pauses long enough for spinner frames.
    def scene(name, keys, gap):
        log.clear()
        for k in keys:
            tui.key(k)
            tui.pump(t() + gap, arrived)
        tui.pump(t() + 4 * tui.link + 0.3, arrived)
        strays[name] = stray_cursors(log)

    scene("pausing", [c.encode() for c in "some words"], 0.45)
    scene("deleting words", [b" several", b" longish", b" examples"] + [b"\x17"] * 3, 0.15)
    scene("inserting mid-line", [b" tail end"] + [b"\x1b[D"] * 8 + [c.encode() for c in "inserted"], 0.1)

    # Idle output: stop the spinner's agent and watch for 3 s.
    subprocess.run(["tmux", "-L", os.environ["ORCHESTRA_TMUX_SOCKET"], "kill-session", "-t", "orch-0"])
    tui.pump(t() + 5)
    tui.reads.clear()
    tui.pump(t() + 3)
    idle = sum(len(d) for _, d in tui.reads)
    # The terminal goes away: orchestra must not live on.
    os.close(tui.fd)
    gone = t()
    while not (ended := os.waitpid(tui.pid, os.WNOHANG)[0]) and t() < gone + 5:
        time.sleep(0.05)
    if not ended:
        os.kill(tui.pid, signal.SIGKILL)

    q = statistics.quantiles(echoes, n=100) if len(echoes) > 1 else [0] * 99
    print(f"keys {args.keys}  link {args.link_ms:g} ms each way  not echoed {missed}")
    print(f"key-to-echo ms: p50 {q[49]:.1f}  p95 {q[94]:.1f}  max {max(echoes):.1f}")
    print(f"bytes: {typed_bytes / args.keys:.0f} per key, {typed_bytes / typed_s:.0f}/s typing, {spinner:.0f}/s spinner only, {idle / 3:.0f}/s idle")
    print(f"all writes of the process, files included: {all_writes:.0f}/s")
    print("terminal closed: " + (f"exited after {t() - gone:.1f} s" if ended else "STILL RUNNING after 5 s"))
    for name, off in strays.items():
        where = sorted(set(off), key=off.count, reverse=True)[:6]
        print(f"stray cursor, {name}: {len(off)}" + (f"  (columns, rows) off the input: {where}" if off else ""))
    if missed or any(strays.values()) or idle or not ended:
        sys.exit(1)


if __name__ == "__main__":
    BIN = os.environ["BIN"]
    require_test_world("tests/typing.sh")
    main()
