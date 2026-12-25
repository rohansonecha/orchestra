"""Stands in for Sail's Sailbox API, for tests/remote.sh.

    python3 fake_sail.py <state dir> <file of the fake claude>

Prints the port it listens on, on 127.0.0.1. A box is a directory with its own
mount, process and network namespace: the directory is mounted over the test
HOME, so both sides have the same paths. Sleep stops every process of a box
(SIGSTOP); a command, a file, `resume` or data in a tunnel starts them again.
What only tests ask for is under /_test/.
"""

import base64
import faulthandler
import hashlib
import json
import os
import re
import shutil
import signal
import socket
import struct
import subprocess
import sys
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

STATE, CLAUDE = os.path.abspath(sys.argv[1]), os.path.abspath(sys.argv[2])
HOME = os.environ["HOME"]
KEY = os.environ["FAKE_SAIL_KEY"]
LOCK = threading.RLock()
BOXES, POLICIES, SECRETS, LOG = {}, {}, {}, []
CALLS = []  # method and path of every request but the tests' own
STOPPING = False
WAKING = 0  # seconds between a wake by `resume` and its answer; ~/woken says so in the box
REFUSE = {"create": 0, "file": 0, "policy": 0, "secret": 0, "secrets": 0, "wake": 0, "fetch": 0}  # how many of the next ones fail


def unshare_command():
    """How this machine lets us make a box: as root, or in a user namespace."""
    root = ["unshare", "-m", "-n", "-p", "--fork", "--kill-child"]
    ways = [root] if os.getuid() == 0 else [["sudo", "-n", *root], ["unshare", "-U", "-r", *root[1:]]]
    for way in ways:
        if subprocess.run([*way, "true"], capture_output=True).returncode == 0:
            return way
    sys.exit("fake-sail: this machine lets nobody make namespaces")


UNSHARE = unshare_command()
SUDO = UNSHARE[:2] if UNSHARE[0] == "sudo" else []
USER = ["-U", "--preserve-credentials"] if "-U" in UNSHARE else []


class Box:
    def __init__(self, body):
        n = len(BOXES) + 1
        self.id = f"sb_{n}"
        self.body = body
        self.policy = body.get("egress_policy")
        self.status = "running"
        self.created = time.time()
        self.wakes = 0
        self.tunnels = set()
        self.dir = f"{STATE}/{self.id}"
        os.makedirs(f"{self.dir}/home")
        os.makedirs(f"{self.dir}/bin")
        os.makedirs(f"{self.dir}/tmp")
        for agent in ("claude", "pi"):
            shutil.copy(CLAUDE, f"{self.dir}/bin/{agent}")
            os.chmod(f"{self.dir}/bin/{agent}", 0o755)
        self.boot()

    def boot(self):
        """Start its namespaces; its disk stays as it was."""
        script = f"""
            set -e
            mount --make-rprivate /
            mount --bind {self.dir}/bin /usr/local/bin
            case {HOME}/ in /tmp/*) mkdir -p {self.dir}{HOME}; mount --bind {self.dir}/home {self.dir}{HOME};; esac
            H={self.dir}/home
            mount --rbind {self.dir}/tmp /tmp
            case {HOME}/ in /tmp/*) ;; *) mount --bind $H {HOME};; esac
            mount -t proc proc /proc
            ip link set lo up
            cd /
            echo up
            exec sleep infinity"""
        self.holder = subprocess.Popen(
            [*UNSHARE, "sh", "-c", script], stdout=subprocess.PIPE, start_new_session=True
        )
        if self.holder.stdout.readline() != b"up\n":
            raise RuntimeError("the box did not start")
        # The first process inside: the holder is unshare, or sudo.
        pid = self.holder.pid
        while open(f"/proc/{pid}/comm").read().strip() in ("unshare", "sudo"):
            children = subprocess.run(["pgrep", "-P", str(pid)], capture_output=True, text=True)
            pid = int(children.stdout.split()[0])
        self.pid = pid
        ns = subprocess.run([*SUDO, "readlink", f"/proc/{pid}/ns/pid"], capture_output=True, text=True)
        self.ns = ns.stdout.strip()
        if not self.ns:
            raise RuntimeError(f"no process namespace of {pid}: {ns.returncode} {ns.stderr}, the holder is {self.holder.pid}")

    def processes(self):
        if SUDO:
            # One command for all: a busy machine has many processes.
            out = subprocess.run(
                [*SUDO, "sh", "-c", "find /proc/[0-9]*/ns/pid -maxdepth 0 -printf '%l %p\\n'"],
                capture_output=True, text=True)
            lines = (line.split() for line in out.stdout.splitlines())
            return [int(w[1].split("/")[2]) for w in lines if len(w) == 2 and w[0] == self.ns]
        found = []
        for p in filter(str.isdigit, os.listdir("/proc")):
            try:
                if os.readlink(f"/proc/{p}/ns/pid") == self.ns:
                    found.append(int(p))
            except OSError:
                pass
        return found

    def signal(self, sig):
        for _ in range(2):  # one may start another meanwhile
            pids = self.processes()
            if SUDO and pids:
                subprocess.run([*SUDO, "kill", f"-{sig}", *map(str, pids)], capture_output=True)
                continue
            for p in pids:
                try:
                    os.kill(p, sig)
                except OSError:
                    pass

    def sleep(self):
        with LOCK:
            if self.status == "running":
                LOG.append(f"{time.time():.1f} {self.id} sleeps")
                self.signal(signal.SIGSTOP)
                self.status = "sleeping"

    def wake(self, why):
        with LOCK:
            if self.status == "sleeping":
                self.wakes += 1
                LOG.append(f"{time.time():.1f} {self.id} woken by {why}")
                self.signal(signal.SIGCONT)
                self.status = "running"

    def end(self, status="terminated"):
        with LOCK:
            self.status = status
            self.stop()

    def stop(self):
        self.signal(signal.SIGKILL)
        self.holder.wait()
        for t in list(self.tunnels):
            t.close()

    def enter(self, *namespaces):
        return [*SUDO, "nsenter", "-t", str(self.pid), *USER, *(namespaces or ("-m", "-n", "-p"))]

    def env(self):
        env = {"PATH": "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin", "HOME": "/root", "FAKE_BOX": self.id}
        credentials = POLICIES.get(self.policy, {}).get("document", {}).get("credentials", {})
        for name, c in credentials.items():
            names = c["env"] if isinstance(c["env"], list) else [c["env"]]
            for n in names:
                env[n] = c.get("placeholder_prefix", "") + f"placeholder-{name}"
        return [f"{k}={v}" for k, v in env.items()]

    def run(self, args, stdin=None, timeout=600):
        """In a session of its own, like a command Sail runs. Its output ends
        with it, not with what it left running."""
        self.wake(args[-1].splitlines()[-1][:60] if args else "exec")
        return subprocess.run(
            [*self.enter(), "env", "-i", *self.env(), "setsid", "-w", *args],
            input=stdin, stdin=None if stdin is not None else subprocess.DEVNULL,
            capture_output=True, timeout=timeout, cwd="/")

    def json(self):
        return {
            "sailbox_id": self.id, "name": self.body.get("name"), "app_id": self.body.get("app_id"),
            "external_id": self.body.get("external_id"), "status": self.status,
            "created_at": int(self.created),
        }


def refused(what):
    with LOCK:
        REFUSE[what] -= 1
        if REFUSE[what] >= 0:
            LOG.append(f"refused: {what}")
        return REFUSE[what] >= 0


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def answer(self, code, value=None, raw=None):
        body = raw if raw is not None else json.dumps(value if value is not None else {}).encode()
        self.send_response(code)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def fail(self, code, text):
        self.answer(code, {"error": {"message": text}})

    def handle_one(self):
        url = urllib.parse.urlsplit(self.path)
        q = dict(urllib.parse.parse_qsl(url.query))
        path = [urllib.parse.unquote(p) for p in url.path.strip("/").split("/")]
        if self.headers.get("Transfer-Encoding") == "chunked":
            data = b""
            while size := int(self.rfile.readline().split(b";")[0], 16):
                data += self.rfile.read(size)
                self.rfile.readline()
            self.rfile.readline()
        else:
            data = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        if path[0] != "_test" and self.headers.get("Authorization") != f"Bearer {KEY}":
            return self.fail(401, "bad key")
        method = self.command
        if path[0] != "_test":
            CALLS.append(f"{method} {url.path}")
        body = lambda: json.loads(data or b"{}")
        match (method, *path):
            case ("POST", "apps", "find"):
                return self.answer(200, {"id": "app_1"})
            case ("POST", "sailboxes"):
                b = body()
                with LOCK:
                    if STOPPING:
                        return self.fail(400, "no more boxes")
                    for x in BOXES.values():
                        if x.body.get("external_id") == b["external_id"] and x.status in ("running", "sleeping"):
                            return self.answer(200, x.json())
                    if b.get("egress_policy") not in POLICIES:
                        return self.fail(400, "no such policy")
                    if refused("create"):
                        return self.fail(400, "no box today")
                    x = Box(b)
                    BOXES[x.id] = x
                return self.answer(201, x.json())
            case ("GET", "sailboxes"):
                live = [b.json() for b in BOXES.values() if b.status in ("running", "sleeping")]
                return self.answer(200, {"data": live, "has_more": False})
            case ("GET", "sailboxes", "spend"):
                return self.answer(200, {"cost_usd_nanos": 120_000_000})
            case (_, "sailboxes", box, *rest):
                x = BOXES.get(box)
                if x is None:
                    return self.fail(404, "no such Sailbox")
                if method == "GET" and not rest:
                    return self.answer(200, x.json())
                if x.status not in ("running", "sleeping"):
                    return self.fail(404, "the Sailbox has ended")
                return self.box(x, method, rest[0], q, data)
            case ("GET", "user", "secrets"):
                if refused("secrets"):
                    return self.fail(400, "no list")
                return self.answer(200, {"data": [{"name": n} for n in sorted(SECRETS)], "has_more": False})
            case ("PUT", "user", "secrets", name):
                SECRETS[name] = body()["value"]
                return self.answer(200)
            case ("DELETE", "user", "secrets", name):
                if refused("secret"):
                    return self.fail(409, "not now")
                return self.answer(200) if SECRETS.pop(name, None) else self.fail(404, "no such secret")
            case ("GET", "egress-policies"):
                found = [{"id": i, "name": p["name"]} for i, p in POLICIES.items() if q.get("name", p["name"]) == p["name"]]
                return self.answer(200, {"data": found, "has_more": False})
            case ("POST", "egress-policies"):
                i = f"ep_{len(LOG)}_{len(POLICIES)}"
                POLICIES[i] = body()
                return self.answer(200, {"id": i})
            case ("DELETE", "egress-policies", i):
                if any(b.policy == i and b.status in ("running", "sleeping") for b in BOXES.values()):
                    return self.fail(409, "in use")
                if refused("policy"):
                    return self.fail(409, "in use elsewhere")
                POLICIES.pop(i, None)
                return self.answer(200)
            case ("GET", "_test", "state"):
                boxes = {i: {**b.json(), "wakes": b.wakes, "dir": b.dir} for i, b in BOXES.items()}
                return self.answer(200, {
                    "boxes": boxes, "secrets": sorted(SECRETS), "log": LOG, "calls": CALLS,
                    "policies": [p["name"] for p in POLICIES.values()]})
            case ("POST", "_test", "lose", box):
                BOXES[box].end("failed")
                return self.answer(200)
            case ("POST", "_test", "refuse", what, n):
                REFUSE[what] = int(n)
                return self.answer(200)
            case ("POST", "_test", "waking", seconds):
                global WAKING
                WAKING = int(seconds)
                return self.answer(200)
            case ("POST", "_test", "reboot", box):
                # As after a move to another machine: the disk, no processes.
                with LOCK:
                    BOXES[box].stop()
                    BOXES[box].boot()
                    BOXES[box].status = "running"
                return self.answer(200)
            case ("POST", "_test", "cut", box):
                for t in list(BOXES[box].tunnels):
                    t.close()
                return self.answer(200)
            case ("POST", "_test", "sleep", box):
                BOXES[box].sleep()
                return self.answer(200)
            case ("POST", "_test", "age", box, seconds):
                BOXES[box].created = time.time() - int(seconds)
                return self.answer(200)
            case ("POST", "_test", "add"):
                b = body()
                x = Box({"external_id": b["external_id"], "name": "x", "app_id": "app_1"})
                x.created = time.time() - b.get("age", 0)
                BOXES[x.id] = x
                return self.answer(200, x.json())
        return self.fail(404, f"fake-sail does not know {method} {url.path}")

    def box(self, x, method, what, q, data):
        match (method, what):
            case ("POST", "terminate"):
                x.end()
                return self.answer(200, x.json())
            case ("POST", "resume"):
                if refused("wake"):
                    return self.fail(400, "no waking today")
                x.wake("resume")
                if WAKING:
                    open(f"{x.dir}/home/woken", "w").close()
                    time.sleep(WAKING)
                return self.answer(200, {"resume_state": "ready"})
            case ("POST", "sleep"):
                x.sleep()
                return self.answer(200, x.json())
            case ("PUT", "egress-policy"):
                x.policy = json.loads(data)["policy_id"]
                return self.answer(200)
            case ("POST", "exec"):
                b = json.loads(data)
                r = x.run(b["command"], timeout=b["timeout"])
                part = lambda kind, d: json.dumps({"type": kind, "data": base64.b64encode(d).decode()})
                lines = [part("stdout", r.stdout), part("stderr", r.stderr),
                         json.dumps({"type": "exit", "return_code": r.returncode})]
                return self.answer(200, raw="\n".join(lines).encode())
            case ("PUT", "files"):
                if refused("file"):
                    return self.fail(400, "no file today")
                script = 'mkdir -p "$(dirname "$1")" && cat > "$1" && chmod "$2" "$1"'
                r = x.run(["sh", "-c", script, "sh", q["path"], oct(int(q["mode"]))[2:], "file"], stdin=data)
                return self.answer(200) if r.returncode == 0 else self.fail(500, r.stderr.decode())
            case ("GET", "files"):
                if refused("fetch"):
                    return self.fail(400, "no file today")
                r = x.run(["cat", q["path"]])
                return self.answer(200, raw=r.stdout) if r.returncode == 0 else self.fail(404, "no such file")
            case ("GET", "tunnel"):
                return self.tunnel(x, int(q["port"]))
        return self.fail(404, f"fake-sail does not know {method} …/{what}")

    def tunnel(self, x, port):
        x.wake("a new tunnel")
        # In the box's network only, so it is not stopped with the box.
        relay = subprocess.Popen(
            [*x.enter("-n"), sys.executable, "-c", RELAY, str(port)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0)
        if relay.stdout.read(1) != b"+":
            relay.wait()
            return self.fail(502, "nothing listens on that port")
        accept = self.headers["Sec-WebSocket-Key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", base64.b64encode(hashlib.sha1(accept.encode()).digest()).decode())
        self.end_headers()
        Tunnel(x, self.connection, self.rfile, relay).run()
        self.close_connection = True

    do_GET = do_POST = do_PUT = do_DELETE = handle_one


# Copies between its stdin and stdout and a port of the network it runs in.
RELAY = """
import os, socket, sys, threading
try: s = socket.create_connection(("127.0.0.1", int(sys.argv[1])), 5)
except OSError: os.write(1, b"-"); os._exit(0)
s.settimeout(None); os.write(1, b"+")
def back():
    while d := s.recv(65536):
        while d: d = d[os.write(1, d):]
    os._exit(0)
threading.Thread(target=back, daemon=True).start()
while d := os.read(0, 65536): s.sendall(d)
os._exit(0)
"""


class Tunnel:
    def __init__(self, box, sock, rfile, relay):
        self.box, self.sock, self.rfile, self.relay = box, sock, rfile, relay
        self.lock = threading.Lock()

    def send(self, op, data):
        n = len(data)
        head = bytes([0x80 | op, n]) if n < 126 else (
            bytes([0x80 | op, 126]) + struct.pack(">H", n) if n < 65536
            else bytes([0x80 | op, 127]) + struct.pack(">Q", n))
        with self.lock:
            self.sock.sendall(head + data)

    def close(self):
        self.relay.kill()
        try:
            self.sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass

    def back(self):
        try:
            while d := self.relay.stdout.read(65536):
                self.send(2, d)
            self.send(8, struct.pack(">H", 1000))
        except OSError:
            pass
        self.close()

    def ping(self):
        try:
            while self in self.box.tunnels:
                time.sleep(5)
                self.send(9, b"")
        except OSError:
            pass

    def run(self):
        self.box.tunnels.add(self)
        threading.Thread(target=self.back, daemon=True).start()
        threading.Thread(target=self.ping, daemon=True).start()
        try:
            while head := self.rfile.read(2):
                op, n = head[0] & 15, head[1] & 127
                if n == 126:
                    n = struct.unpack(">H", self.rfile.read(2))[0]
                elif n == 127:
                    n = struct.unpack(">Q", self.rfile.read(8))[0]
                mask = self.rfile.read(4)
                data = self.rfile.read(n)
                if n:
                    whole = (mask * (n // 4 + 1))[:n]
                    data = (int.from_bytes(data, "big") ^ int.from_bytes(whole, "big")).to_bytes(n, "big")
                if op == 8:
                    break
                if op in (0, 1, 2) and data:
                    self.box.wake("tunnel data")
                    self.relay.stdin.write(data)
        except (OSError, struct.error):
            pass
        self.box.tunnels.discard(self)
        self.box.wake("a tunnel that ended")
        self.close()


def stop(*_):
    global STOPPING
    try:
        with LOCK:
            STOPPING = True  # a link asks for a new box when its own ends
            for b in BOXES.values():
                if b.status in ("running", "sleeping"):
                    b.end()
        if SUDO:
            subprocess.run([*SUDO, "rm", "-rf", "--one-file-system", STATE])
    finally:
        os._exit(0)


os.makedirs(STATE, exist_ok=True)
server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
server.daemon_threads = True
faulthandler.register(signal.SIGUSR1, all_threads=True)  # says where it is
signal.signal(signal.SIGTERM, lambda *_: threading.Thread(target=stop).start())
print(server.server_address[1], flush=True)
server.serve_forever()
