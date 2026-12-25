"""A stand-in for Sail's Sailbox API: fake-sail.py <dir> <key>.

A Sailbox is a folder on this machine. Uploads go into it and commands run
here, with the artifact's folder, port and user replaced, so the real gate
runs. The port is written to <dir>/port; every request and the arguments of
each curl seen are logged there. /test/... changes the fake from outside.
"""
import base64, datetime, glob, http.server, json, os, re, shutil, signal, socket, subprocess, sys, threading, time
from urllib.parse import parse_qs, urlsplit

ROOT, KEY = sys.argv[1], sys.argv[2]
APP_ID = "app_1"
boxes, lock = {}, threading.RLock()
down = False


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def new_box(name, external="", app=APP_ID, age=0, id=None):
    b = {"sailbox_id": id or "sb_%d" % (len(boxes) + 1), "name": name, "app_id": app, "external_id": external,
         "status": "running", "port": free_port(),
         "created_at": (datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(seconds=age)).isoformat()}
    os.makedirs(os.path.join(ROOT, "boxes", b["sailbox_id"]), exist_ok=True)
    boxes[b["sailbox_id"]] = b
    return b


def end(b):
    b["status"] = "terminated"
    home = os.path.join(ROOT, "boxes", b["sailbox_id"])
    try:
        os.kill(int(open(home + "/gate.pid").read()), signal.SIGTERM)
    except (OSError, ValueError):
        pass
    shutil.rmtree(home, ignore_errors=True)


class H(http.server.BaseHTTPRequestHandler):
    def answer(self, code, value):
        body = value if isinstance(value, bytes) else json.dumps(value).encode()
        self.send_response(code)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def handle_any(self):
        url = urlsplit(self.path)
        q = {k: v[0] for k, v in parse_qs(url.query).items()}
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        with lock:
            if url.path.startswith("/test/"):
                return self.control(url.path[6:], q)
            with open(ROOT + "/requests", "a") as f:
                f.write(f"{self.command} {self.path}\n")
            with open(ROOT + "/curl-args", "a") as f:
                for p in glob.glob("/proc/[0-9]*/cmdline"):
                    try:
                        args = open(p, "rb").read().decode(errors="replace").split("\0")
                    except OSError:
                        continue
                    if os.path.basename(args[0]) == "curl":
                        f.write(" ".join(args) + "\n")
            if self.headers.get("Authorization") != "Bearer " + KEY:
                return self.answer(401, {"error": {"message": "bad key"}})
            if down:
                return self.answer(400, {"error": {"message": "the fake is down"}})
            if url.path == "/apps/find":
                return self.answer(200, {"id": APP_ID if json.loads(body)["name"] == "orchestra-artifacts" else "app_x"})
            if url.path == "/sailboxes" and self.command == "POST":
                want = json.loads(body)
                with open(ROOT + "/created", "a") as f:
                    f.write(json.dumps(want) + "\n")
                live = [b for b in boxes.values() if b["external_id"] == want["external_id"] and b["status"] != "terminated"]
                return self.answer(200, live[0] if live else new_box(want["name"], want["external_id"], want["app_id"]))
            if url.path == "/sailboxes":
                return self.answer(200, {"data": [b for b in boxes.values() if b["status"] != "terminated"], "has_more": False})
            m = re.match(r"/sailboxes/([^/]+)(/.*)?$", url.path)
            b = m and boxes.get(m.group(1))
            if not b:
                return self.answer(404, {"error": {"message": "no such Sailbox"}})
            what = m.group(2) or ""
            if what == "":
                return self.answer(200, b)
            if what == "/terminate":
                end(b)
                return self.answer(200, b)
            if b["status"] == "terminated":
                return self.answer(409, {"error": {"message": "it has ended"}})
        home = os.path.join(ROOT, "boxes", b["sailbox_id"])
        here = lambda s: s.replace("/srv/artifact", home)
        if what == "/files":
            with open(here(q["path"]), "wb") as f:
                f.write(body)
            return self.answer(200, {})
        if what.startswith("/listeners"):
            return self.answer(200, {"public_url": "http://127.0.0.1:%d" % b["port"], "route_status": "LISTENER_ROUTE_STATUS_ACTIVE"})
        if what == "/exec":
            args = [here(a).replace("port=8080", "port=%d" % b["port"]).replace("user=nobody", "user=-")
                    for a in json.loads(body)["command"]]
            r = subprocess.run(args, capture_output=True)
            events = [{"type": "started"}]
            for name, data in (("stdout", r.stdout), ("stderr", r.stderr)):
                events.append({"type": name, "data": base64.b64encode(data).decode()})
            events.append({"type": "exit", "return_code": r.returncode})
            return self.answer(200, "".join(json.dumps(e) + "\n" for e in events).encode())
        self.answer(404, {"error": {"message": "unknown request"}})

    def control(self, what, q):
        global down
        if what == "add":
            new_box(q["name"], app=q.get("app", APP_ID), age=int(q.get("age", 0)), id=q["id"])
        elif what == "end":
            end(boxes[q["id"]])
        elif what == "down":
            down = q["on"] == "1"
        self.answer(200, "".join(f"{b['sailbox_id']} {b['name']} {b['status']}\n" for b in boxes.values()).encode())

    do_GET = do_POST = do_PUT = handle_any

    def log_message(self, *a):
        pass


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
with open(ROOT + "/port.tmp", "w") as f:
    f.write(str(server.server_port))
os.rename(ROOT + "/port.tmp", ROOT + "/port")
server.serve_forever()
