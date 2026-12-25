"""The web server in front of an artifact, on the artifact's own Sailbox.

    python3 gate.py <port> <user for the app, or ->

Next to it: config.json {"secret", "version", "app"} and files/. Without an
"app" command it serves files/; with one it runs that command in files/ (again
when it exits) and passes requests on to it, WebSockets and streams included.

Every request must carry the artifact's secret, in one of three ways:
  /~<secret>/...  the address the web GUI puts in its frame
  a cookie        set by the first such request, for paths like /app.js
  the Referer     where a frame gets no cookies (Safari): answered with a
                  redirect to /~<secret>/..., so what that loads works too
Anything else gets the same short 403. The app never sees the secret.

One request per connection, and no timers while nothing is asked: the Sailbox
must be able to sleep. Python 3.9 or later, standard library only.
"""

import asyncio
import hmac
import json
import mimetypes
import os
import re
import signal
import socket
import sys
import time
from email.utils import formatdate
from http import HTTPStatus
from urllib.parse import unquote, urlsplit

HERE = os.path.dirname(os.path.abspath(__file__))
FILES = os.path.join(HERE, "files")
DATA = os.path.join(HERE, "data")
LOG = os.path.join(HERE, "app.log")
COOKIE = "__Host-artifact"
HEALTH = "/.orchestra/health"

MAX_HEAD = 64 * 1024
MAX_LOG = 1024 * 1024
BLOCK = 64 * 1024
HEAD_SECS = 30
# How long a request waits for an app that is starting.
APP_START_SECS = 30
# An app that ends this often in a row, each time this soon, stays down until
# the next visit: starting it for ever would keep the Sailbox awake.
CRASHES = 5
CRASH_SECS = 10

HOP = {"connection", "keep-alive", "proxy-connection", "proxy-authenticate",
       "proxy-authorization", "te", "trailer", "upgrade"}
TOKEN = re.compile(r"[!#$%&'*+.^_`|~0-9A-Za-z-]+\Z")

TYPES = {
    ".html": "text/html", ".htm": "text/html", ".css": "text/css",
    ".js": "text/javascript", ".mjs": "text/javascript", ".cjs": "text/javascript",
    ".json": "application/json", ".map": "application/json", ".wasm": "application/wasm",
    ".webmanifest": "application/manifest+json", ".xml": "text/xml",
    ".txt": "text/plain", ".log": "text/plain", ".md": "text/plain", ".csv": "text/csv",
    ".svg": "image/svg+xml", ".png": "image/png", ".jpg": "image/jpeg",
    ".jpeg": "image/jpeg", ".gif": "image/gif", ".webp": "image/webp",
    ".avif": "image/avif", ".ico": "image/x-icon", ".pdf": "application/pdf",
    ".woff": "font/woff", ".woff2": "font/woff2", ".ttf": "font/ttf", ".otf": "font/otf",
    ".mp4": "video/mp4", ".webm": "video/webm", ".mov": "video/quicktime",
    ".mp3": "audio/mpeg", ".m4a": "audio/mp4", ".wav": "audio/wav", ".ogg": "audio/ogg",
}

PAGE = """<!doctype html><html lang="en"><meta charset="utf-8">
<meta name="viewport" content="width=device-width"><meta name="color-scheme" content="light dark">
<title>%s</title><style>body{font:16px/1.5 system-ui,sans-serif;max-width:28rem;margin:20vh auto;\
padding:0 1.25rem}h1{font-size:1.2rem}</style><h1>%s</h1><p>%s</p></html>"""


class Refuse(Exception):
    """Answer with a short page and close."""

    def __init__(self, status, title, text):
        self.status, self.title, self.text = status, title, text


def not_found():
    return Refuse(404, "Not found", "This artifact has no such page.")


def bad_request():
    return Refuse(400, "Bad request", "The request could not be read.")


class Request:
    def __init__(self, method, target, headers):
        self.method, self.target, self.headers = method, target, headers
        self.prefix = ""  # "/~<secret>" when the address carried it
        self.by_cookie = False

    def all(self, name):
        return [v for k, v in self.headers if k.lower() == name]

    def get(self, name):
        found = self.all(name)
        return found[0] if found else ""

    def is_websocket(self):
        return "websocket" in self.get("upgrade").lower()


def parse_head(raw):
    """The first line and the headers of a request or an answer."""
    lines = raw.decode("latin-1")[:-4].split("\r\n")
    headers = []
    for line in lines[1:]:
        name, colon, value = line.partition(":")
        if not colon or not TOKEN.match(name) or "\n" in value or "\r" in value or "\0" in value:
            raise ValueError("bad header")
        headers.append((name, value.strip(" \t")))
    return lines[0], headers


def body_of(headers):
    """How a body is sent: ("none", 0), ("length", n) or ("chunked", 0)."""
    coding = [v.lower() for k, v in headers if k.lower() == "transfer-encoding"]
    length = {v for k, v in headers if k.lower() == "content-length"}
    # Two answers to "where does it end" is how requests are smuggled.
    if coding:
        if coding != ["chunked"] or length:
            raise ValueError("unclear length")
        return "chunked", 0
    if not length:
        return "none", 0
    value = length.pop()
    if length or not re.match(r"[0-9]{1,18}\Z", value):
        raise ValueError("unclear length")
    return "length", int(value)


async def read_request(reader):
    try:
        raw = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), HEAD_SECS)
    except asyncio.IncompleteReadError:
        return None
    except asyncio.LimitOverrunError:
        raise bad_request()
    try:
        line, headers = parse_head(raw)
        method, target, version = line.split(" ")
        if not TOKEN.match(method) or not version.startswith("HTTP/1."):
            raise ValueError("bad request line")
        if not re.match(r"/[!-~]*\Z", target):
            raise ValueError("bad target")
        body_of(headers)
    except ValueError:
        raise bad_request()
    return Request(method, target, headers)


async def copy_exactly(reader, writer, n):
    while n > 0:
        block = await reader.read(min(n, BLOCK))
        if not block:
            raise ConnectionError("body cut short")
        writer.write(block)
        await writer.drain()
        n -= len(block)


async def copy_chunked(reader, writer):
    """Pass a chunked body on as it comes, up to its end and no further."""
    while True:
        line = await reader.readuntil(b"\r\n")
        size = line.split(b";")[0].strip()
        if not re.match(rb"[0-9A-Fa-f]{1,15}\Z", size):
            raise ConnectionError("bad chunk")
        n = int(size, 16)
        writer.write(line)
        if n == 0:
            break
        await copy_exactly(reader, writer, n + 2)
    while True:
        line = await reader.readuntil(b"\r\n")
        writer.write(line)
        await writer.drain()
        if line == b"\r\n":
            return


async def copy_body(reader, writer, kind, n):
    if kind == "length":
        await copy_exactly(reader, writer, n)
    elif kind == "chunked":
        await copy_chunked(reader, writer)


async def copy_all(reader, writer):
    while True:
        block = await reader.read(BLOCK)
        if not block:
            return
        writer.write(block)
        await writer.drain()


async def first_of(*work):
    """Run all until one ends, stop the others, and raise what it raised."""
    tasks = [asyncio.ensure_future(w) for w in work]
    try:
        done, _ = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
    finally:
        for t in tasks:
            t.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
    for t in done:
        t.result()


class App:
    """The artifact's own server: its process, its port and its log."""

    def __init__(self, command, user):
        self.command = command
        self.user = None if user == "-" else user
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        self.process = None
        self.exit = None
        self.down = False
        self.again = asyncio.Event()

    async def run(self):
        crashes = 0
        while True:
            started = time.monotonic()
            await self.once()
            crashes = crashes + 1 if time.monotonic() - started < CRASH_SECS else 1
            if crashes < CRASHES:
                await asyncio.sleep(2 ** (crashes - 1) / 2)
                continue
            self.down = True
            self.again.clear()
            await self.again.wait()
            self.down = False
            crashes = CRASHES - 1

    async def once(self):
        env = {
            "PATH": "/usr/local/bin:/usr/bin:/bin:/usr/local/sbin:/usr/sbin:/sbin",
            "LANG": "C.UTF-8", "PYTHONUNBUFFERED": "1", "HOME": DATA, "DATA_DIR": DATA,
            "HOST": "127.0.0.1", "PORT": str(self.port),
        }
        # Certificates of a Sailbox, for an app that fetches something.
        env.update({k: v for k, v in os.environ.items() if k.endswith(("_CA_BUNDLE", "CERT_FILE", "CERT_DIR"))})
        who = {"user": self.user, "group": "nogroup", "extra_groups": []} if self.user else {}
        try:
            self.process = await asyncio.create_subprocess_exec(
                "sh", "-c", self.command, cwd=FILES, env=env, start_new_session=True,
                stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.STDOUT, **who)
        except (OSError, ValueError) as e:
            self.log(b"[orchestra] could not start the app: %s\n" % str(e).encode())
            self.exit = -1
            return
        self.log(b"[orchestra] started: %s\n" % self.command.encode())
        reading = asyncio.ensure_future(self.keep_output(self.process.stdout))
        self.exit = await self.process.wait()
        self.stop()  # what it left running would hold its port
        await asyncio.wait([reading], timeout=2)
        reading.cancel()
        self.log(b"[orchestra] the app ended with code %d\n" % self.exit)

    async def keep_output(self, out):
        while True:
            block = await out.read(BLOCK)
            if not block:
                return
            self.log(block)

    def log(self, block):
        try:
            if os.path.exists(LOG) and os.path.getsize(LOG) > MAX_LOG:
                os.replace(LOG, LOG + ".old")
            with open(LOG, "ab") as f:
                f.write(block)
        except OSError:
            pass

    def stop(self):
        try:
            os.killpg(self.process.pid, signal.SIGKILL)
        except (AttributeError, OSError):
            pass

    async def connect(self, wait=APP_START_SECS):
        """A connection to the app, waiting for one that is starting."""
        if wait:
            self.again.set()
        until = time.monotonic() + wait
        while True:
            for host in ("127.0.0.1", "::1"):
                try:
                    return await asyncio.open_connection(host, self.port, limit=MAX_HEAD)
                except OSError:
                    pass
            if time.monotonic() >= until or (self.down and not self.again.is_set()):
                raise Refuse(502, "The app is not running",
                             "Ask the agent that published it to look at its log.")
            await asyncio.sleep(0.1)

    async def state(self):
        try:
            _, w = await self.connect(0)
            w.close()
            return "running"
        except Refuse:
            return "stopped" if self.down or self.exit is not None else "starting"


class Gate:
    def __init__(self, config, app):
        self.secret = config["secret"]
        self.version = config["version"]
        self.app = app

    def is_secret(self, given):
        return hmac.compare_digest(given.encode("latin-1", "replace"), self.secret.encode())

    def admit(self, req):
        """Let `req` in, its target and headers freed of the secret; else raise."""
        refused = Refuse(403, "This link does not work",
                         "Open the artifact from orchestra.")
        cookies = [c.strip().partition("=") for v in req.all("cookie") for c in v.split(";")]
        has_cookie = any([k == COOKIE and self.is_secret(v) for k, _, v in cookies])
        given = re.match(r"/(?:~|%7[Ee])([^/?]*)(.*)\Z", req.target)
        if given:
            if not self.is_secret(given.group(1)):
                raise refused
            req.prefix = "/~" + self.secret
            req.target = given.group(2)
            if not req.target.startswith("/"):
                return req.prefix + "/" + req.target
        elif has_cookie:
            # Another site's page can make a browser send the cookie.
            origin = req.get("origin")
            if origin and urlsplit(origin).netloc.lower() != req.get("host").lower():
                raise refused
        else:
            from_page = re.match(r"/(?:~|%7[Ee])([^/?]*)", urlsplit(req.get("referer")).path)
            if not from_page or not self.is_secret(from_page.group(1)):
                raise refused
            return "/~" + self.secret + req.target
        req.by_cookie = has_cookie
        self.hide_secret(req, cookies)
        return None

    def hide_secret(self, req, cookies):
        kept = []
        for k, v in req.headers:
            name = k.lower()
            if name == "cookie":
                continue
            if name == "referer":
                v = re.sub(r"/(~|%7[Ee])[^/?#]*", "", v, count=1)
            kept.append((k, v))
        rest = "; ".join(k + eq + v for k, eq, v in cookies if k and k != COOKIE)
        if rest:
            kept.append(("Cookie", rest))
        req.headers = kept

    def own_headers(self, req):
        """What every answer to an admitted request carries."""
        out = [
            # The address holds the secret: other sites must not be told it.
            ("Referrer-Policy", "same-origin"),
            ("X-Robots-Tag", "noindex, nofollow"),
        ]
        if req.prefix and not req.by_cookie:
            out.append(("Set-Cookie", f"{COOKIE}={self.secret}; Path=/; Max-Age=2592000; "
                                      "HttpOnly; Secure; SameSite=None; Partitioned"))
        return out

    async def handle(self, reader, writer):
        head_only = False
        try:
            try:
                req = await read_request(reader)
                if req is None:
                    return
                head_only = req.method == "HEAD"
                await self.answer(req, reader, writer)
            except Refuse as r:
                page = (PAGE % (r.title, r.title, r.text)).encode()
                write_head(writer, r.status, [
                    ("Content-Type", "text/html; charset=utf-8"),
                    ("Content-Length", str(len(page))),
                    ("Cache-Control", "no-store"),
                    ("Referrer-Policy", "no-referrer"),
                    ("X-Robots-Tag", "noindex, nofollow"),
                ])
                writer.write(b"" if head_only else page)
                await writer.drain()
                writer.write_eof()
                # Read what was still coming, or closing would cut the answer off.
                await asyncio.wait_for(reader.read(MAX_HEAD), 2)
        except (OSError, asyncio.TimeoutError, asyncio.IncompleteReadError,
                asyncio.LimitOverrunError, ValueError):
            pass  # the other end went away, or the app broke off
        finally:
            writer.close()

    async def answer(self, req, reader, writer):
        to = self.admit(req)
        if to:
            write_head(writer, 307, [
                ("Location", to), ("Content-Length", "0"), ("Cache-Control", "no-store"),
                ("Referrer-Policy", "same-origin"), ("X-Robots-Tag", "noindex, nofollow"),
            ])
            await writer.drain()
        elif req.prefix and req.target == HEALTH:
            app = self.app and {"state": await self.app.state(), "exit": self.app.exit}
            body = json.dumps({"version": self.version, "app": app}).encode()
            write_head(writer, 200, [("Content-Type", "application/json"),
                                     ("Content-Length", str(len(body))),
                                     ("Cache-Control", "no-store")])
            writer.write(body)
            await writer.drain()
        elif self.app:
            await self.pass_on(req, reader, writer)
        else:
            await self.send_file(req, writer)

    async def send_file(self, req, writer):
        if req.method not in ("GET", "HEAD"):
            raise Refuse(405, "Not possible", "This artifact is a page; it takes no data.")
        path, _, query = req.target.partition("?")
        name = unquote(path)
        parts = [p for p in name.split("/") if p]
        if "\0" in name or any(p.startswith(".") and p != ".well-known" for p in parts):
            raise not_found()
        root = os.path.realpath(FILES)
        full = os.path.realpath(os.path.join(root, *parts))
        if full != root and not full.startswith(root + os.sep):
            raise not_found()
        if os.path.isdir(full):
            if not name.endswith("/"):
                # Relative, so it holds with and without the secret in front.
                here = path.rsplit("/", 1)[1]
                write_head(writer, 307, [("Location", f"./{here}/" + ("?" + query if query else "")),
                                         ("Content-Length", "0"), *self.own_headers(req)])
                return await writer.drain()
            full = os.path.join(full, "index.html")
        try:
            f = open(full, "rb")
        except OSError:
            raise not_found()
        with f:
            await self.send_open_file(req, writer, f, full)

    async def send_open_file(self, req, writer, f, full):
        st = os.fstat(f.fileno())
        ext = os.path.splitext(full)[1].lower()
        kind = TYPES.get(ext) or mimetypes.guess_type(full)[0] or "application/octet-stream"
        if kind.startswith("text/") or kind in ("application/json", "image/svg+xml"):
            kind += "; charset=utf-8"
        etag = f'"{self.version}-{st.st_mtime_ns:x}-{st.st_size:x}"'
        headers = [
            ("Content-Type", kind), ("ETag", etag),
            ("Last-Modified", formatdate(st.st_mtime, usegmt=True)),
            ("Accept-Ranges", "bytes"),
            # Asked again each time, so an update shows at once.
            ("Cache-Control", "private, no-cache"),
            ("X-Content-Type-Options", "nosniff"), *self.own_headers(req),
        ]
        if etag in [t.strip().removeprefix("W/") for t in req.get("if-none-match").split(",")]:
            write_head(writer, 304, headers)
            return await writer.drain()
        status, start, n = 200, 0, st.st_size
        wanted = byte_range(req.get("range"), st.st_size)
        if wanted and req.get("if-range") in ("", etag):
            if wanted == "none":
                headers += [("Content-Range", f"bytes */{st.st_size}"), ("Content-Length", "0")]
                write_head(writer, 416, headers)
                return await writer.drain()
            start, end = wanted
            status, n = 206, end - start + 1
            headers.append(("Content-Range", f"bytes {start}-{end}/{st.st_size}"))
        write_head(writer, status, headers + [("Content-Length", str(n))])
        if req.method == "GET":
            f.seek(start)
            while n > 0:
                block = f.read(min(n, BLOCK))
                if not block:
                    break
                writer.write(block)
                await writer.drain()
                n -= len(block)
        await writer.drain()

    async def pass_on(self, req, reader, writer):
        kind, n = body_of(req.headers)
        up_reader, up_writer = await self.app.connect()
        try:
            websocket = req.is_websocket()
            lines = [f"{req.method} {req.target} HTTP/1.1"]
            for k, v in req.headers:
                if k.lower() not in HOP and k.lower() != "expect":
                    lines.append(f"{k}: {v}")
            lines.append("Connection: Upgrade\r\nUpgrade: websocket" if websocket else "Connection: close")
            up_writer.write(("\r\n".join(lines) + "\r\n\r\n").encode("latin-1"))
            await up_writer.drain()
            if req.get("expect").lower() == "100-continue":
                writer.write(b"HTTP/1.1 100 Continue\r\n\r\n")

            async def send():
                try:
                    await copy_body(reader, up_writer, kind, n)
                except OSError:
                    # The app may answer without reading everything.
                    if reader.at_eof():
                        raise
                while await reader.read(BLOCK):  # until the browser leaves
                    pass

            receive = self.pass_back(req, reader, writer, up_reader, up_writer)
            # What a WebSocket sends goes on once the app has accepted it.
            await (receive if websocket else first_of(receive, send()))
        finally:
            up_writer.close()

    async def pass_back(self, req, reader, writer, up_reader, up_writer):
        while True:
            try:
                raw = await up_reader.readuntil(b"\r\n\r\n")
                line, headers = parse_head(raw)
                status = int(line.split(" ", 2)[1])
                kind, n = body_of(headers)
            except (asyncio.IncompleteReadError, asyncio.LimitOverrunError, OSError,
                    ValueError, IndexError):
                raise Refuse(502, "The app gave no answer", "Its log may say why.")
            if status >= 200 or status == 101:
                break
        out = [h for h in (self.from_app(req, k, v) for k, v in headers) if h]
        if status == 101:
            write_head(writer, status, out + [("Connection", "Upgrade"), ("Upgrade", "websocket")],
                       close=False)
            await writer.drain()
            await first_of(copy_all(reader, up_writer), copy_all(up_reader, writer))
            return
        if not any(k.lower() == "cache-control" for k, _ in out):
            out.append(("Cache-Control", "private, no-cache"))
        write_head(writer, status, out + self.own_headers(req))
        await writer.drain()
        if req.method == "HEAD" or status in (204, 304):
            return
        if kind == "none":
            await copy_all(up_reader, writer)
        else:
            await copy_body(up_reader, writer, kind, n)

    def from_app(self, req, name, value):
        """A header of the app's answer as the browser gets it, or None."""
        low = name.lower()
        if low in HOP or low in ("x-frame-options", "referrer-policy", "x-robots-tag"):
            return None
        if low.startswith("content-security-policy"):
            # The GUI shows artifacts in a frame.
            rules = [r for r in value.split(";") if not r.strip().lower().startswith("frame-ancestors")]
            value = ";".join(rules)
            return (name, value) if value.strip() else None
        if low == "location" and req.prefix and re.match(r"/(?![/\\])", value):
            value = req.prefix + value
        return name, value


def write_head(writer, status, headers, close=True):
    try:
        reason = HTTPStatus(status).phrase
    except ValueError:
        reason = "OK"
    lines = [f"HTTP/1.1 {status} {reason}"] + [f"{k}: {v}" for k, v in headers]
    if close:
        lines.append("Connection: close")
    writer.write(("\r\n".join(lines) + "\r\n\r\n").encode("latin-1", "replace"))


def byte_range(value, size):
    """(first, last) of a Range with one part, "none" if outside the file, or
    None to send the whole file."""
    m = re.match(r"bytes=([0-9]{0,18})-([0-9]{0,18})\Z", value.replace(" ", ""))
    if not m or m.groups() == ("", ""):
        return None
    first, last = m.groups()
    if not first:
        first, last = max(0, size - int(last)), size - 1
    else:
        first, last = int(first), min(int(last or size), size - 1)
        if m.group(2) and int(m.group(2)) < first:
            return None
    return (first, last) if first <= last else "none"


async def main():
    os.chdir(HERE)
    with open(os.path.join(HERE, "config.json")) as f:
        config = json.load(f)
    app = App(config["app"], sys.argv[2]) if config.get("app") else None
    gate = Gate(config, app)
    server = await asyncio.start_server(gate.handle, "0.0.0.0", int(sys.argv[1]), limit=MAX_HEAD)
    with open(os.path.join(HERE, "gate.pid"), "w") as f:
        f.write(str(os.getpid()))
    ended = asyncio.Event()
    for s in (signal.SIGTERM, signal.SIGINT):
        asyncio.get_running_loop().add_signal_handler(s, ended.set)
    if app:
        running = asyncio.ensure_future(app.run())
    await ended.wait()
    server.close()
    if app:
        running.cancel()
        app.stop()


if __name__ == "__main__":
    asyncio.run(main())
