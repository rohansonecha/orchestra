#!/usr/bin/env python3
"""tests/artifact_gate.py — the gate in front of artifacts (tui/src/artifact_gate.py),
run on this machine: who gets in, files, and an app behind it."""

import base64
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest

GATE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "../tui/src/artifact_gate.py")
SECRET = "s3cret" * 8
P = "/~" + SECRET
HOST = "box.example"

APP = r'''
import base64, hashlib, http.server, json, os, sys, time
class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def do_GET(self):
        if self.path == "/ws":
            key = self.headers["Sec-WebSocket-Key"] + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
            self.send_response(101)
            self.send_header("Upgrade", "websocket")
            self.send_header("Connection", "Upgrade")
            self.send_header("Sec-WebSocket-Accept", base64.b64encode(hashlib.sha1(key.encode()).digest()).decode())
            self.end_headers()
            self.wfile.flush()
            while True:
                got = self.connection.recv(100)
                if not got: break
                self.connection.sendall(b"echo:" + got)
            self.close_connection = True
            return
        if self.path == "/stream":
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            for i in range(3):
                self.wfile.write(b"8\r\ndata: %d\n\r\n" % i)
                self.wfile.flush()
                time.sleep(0.4)
            self.wfile.write(b"0\r\n\r\n")
            return
        if self.path == "/move":
            self.send_response(302)
            self.send_header("Location", "/there")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if self.path == "/die":
            os._exit(3)
        self.reply(b"")
    def do_POST(self):
        self.reply(self.rfile.read(int(self.headers.get("Content-Length") or 0)))
    def reply(self, body):
        out = json.dumps({"path": self.path, "method": self.command, "headers": dict(self.headers),
                          "body": body.decode(), "env": dict(os.environ)}).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(out)))
        self.send_header("X-Frame-Options", "DENY")
        self.send_header("Referrer-Policy", "unsafe-url")
        self.send_header("Content-Security-Policy", "default-src 'self'; frame-ancestors 'none'")
        self.send_header("Set-Cookie", "mine=1")
        self.end_headers()
        self.wfile.write(out)
    def log_message(self, *a):
        print("asked", self.path)
http.server.ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), H).serve_forever()
'''


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Gate:
    def __init__(self, files, app=None):
        self.dir = tempfile.mkdtemp()
        shutil.copy(GATE, self.dir + "/gate.py")
        os.mkdir(self.dir + "/data")
        for name, text in files.items():
            path = os.path.join(self.dir, "files", name)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "wb") as f:
                f.write(text.encode() if isinstance(text, str) else text)
        with open(self.dir + "/config.json", "w") as f:
            json.dump({"secret": SECRET, "version": 4, "app": app}, f)
        self.port = free_port()
        self.process = subprocess.Popen([sys.executable, self.dir + "/gate.py", str(self.port), "-"])
        for _ in range(100):
            if os.path.exists(self.dir + "/gate.pid"):
                break
            time.sleep(0.05)

    def stop(self):
        self.process.send_signal(signal.SIGTERM)
        self.process.wait(5)
        shutil.rmtree(self.dir)

    def connect(self, raw):
        s = socket.create_connection(("127.0.0.1", self.port), timeout=10)
        s.sendall(raw if isinstance(raw, bytes) else raw.encode())
        return s

    def raw(self, raw):
        with self.connect(raw) as s:
            out = b""
            while True:
                got = s.recv(65536)
                if not got:
                    return out
                out += got

    def ask(self, path, method="GET", body=None, **headers):
        """(status, headers with lower-case names, body)."""
        lines = [f"{method} {path} HTTP/1.1", f"Host: {HOST}"]
        lines += [f"{k.replace('_', '-')}: {v}" for k, v in headers.items()]
        if body is not None:
            lines.append(f"Content-Length: {len(body)}")
        head, _, rest = self.raw("\r\n".join(lines) + "\r\n\r\n" + (body or "")).partition(b"\r\n\r\n")
        first, *more = head.decode().split("\r\n")
        return int(first.split()[1]), {k.lower(): v for k, v in (l.split(": ", 1) for l in more)}, rest


class Files(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.g = Gate({"index.html": "<h1>home</h1>", "app.js": "let a", "sub/index.html": "sub",
                      "video.mp4": bytes(range(100)), "empty/x.txt": "é", ".env": "KEY=1"})
        with open(cls.g.dir + "/outside.txt", "w") as f:
            f.write("outside")
        os.symlink(cls.g.dir + "/outside.txt", cls.g.dir + "/files/link.txt")

    @classmethod
    def tearDownClass(cls):
        cls.g.stop()

    def test_nobody_gets_in_without_the_secret(self):
        wrong = "/~" + "x" * len(SECRET)
        for path, headers in [("/", {}), ("/app.js", {}), ("/robots.txt", {}), (wrong + "/", {}), ("/~", {}),
                              (P[:-1] + "/", {}), (P + "x/", {}), ("/.orchestra/health", {}),
                              ("/", {"Cookie": "__Host-artifact=nope"}), ("/", {"Cookie": "x=" + SECRET}),
                              ("/", {"Referer": f"https://{HOST}/"}), ("/", {"Referer": f"https://{HOST}{wrong}/"}),
                              ("/?" + SECRET, {})]:
            status, h, body = self.g.ask(path, **headers)
            self.assertEqual(status, 403, path)
            self.assertNotIn(b"home", body)
            self.assertNotIn(SECRET.encode(), body)
            self.assertIn("noindex", h["x-robots-tag"])
            self.assertNotIn("set-cookie", h)

    def test_the_address_lets_in_and_sets_a_cookie(self):
        status, h, body = self.g.ask(P + "/")
        self.assertEqual((status, body), (200, b"<h1>home</h1>"))
        self.assertEqual(h["content-type"], "text/html; charset=utf-8")
        self.assertEqual(h["referrer-policy"], "same-origin")
        self.assertNotIn("x-frame-options", h)
        self.assertNotIn("content-security-policy", h)
        cookie = h["set-cookie"]
        for part in ("HttpOnly", "Secure", "SameSite=None", "Partitioned", "Path=/"):
            self.assertIn(part, cookie)
        status, h, body = self.g.ask("/app.js", Cookie="a=b; " + cookie.split(";")[0])
        self.assertEqual((status, body), (200, b"let a"))
        self.assertEqual(h["content-type"], "text/javascript; charset=utf-8")
        self.assertNotIn("set-cookie", h)

    def test_without_cookies_the_page_it_came_from_counts(self):
        status, h, _ = self.g.ask("/app.js?v=1", Referer=f"https://{HOST}{P}/")
        self.assertEqual((status, h["location"]), (307, P + "/app.js?v=1"))

    def test_another_site_cannot_use_the_cookie(self):
        cookie = "__Host-artifact=" + SECRET
        self.assertEqual(self.g.ask("/", Cookie=cookie, Origin="https://evil.example")[0], 403)
        self.assertEqual(self.g.ask("/", Cookie=cookie, Origin=f"https://{HOST}")[0], 200)

    def test_directories(self):
        self.assertEqual(self.g.ask(P)[1]["location"], P + "/")
        self.assertEqual(self.g.ask(P + "/sub")[1]["location"], "./sub/")
        self.assertEqual(self.g.ask(P + "/sub/")[2], b"sub")
        self.assertEqual(self.g.ask(P + "/empty/")[0], 404)

    def test_nothing_outside_the_files(self):
        for path in ("/../outside.txt", "/%2e%2e/outside.txt", "/..%2foutside.txt", "/sub/../../config.json",
                     "/link.txt", "/.env", "/%2eenv", "//etc/passwd", "/a%00b", "/missing"):
            status, _, body = self.g.ask(P + path)
            self.assertEqual(status, 404, path)
            self.assertNotIn(b"outside", body)

    def test_ranges(self):
        def part(r, **h):
            status, h, body = self.g.ask(P + "/video.mp4", Range=r, **h)
            return status, h.get("content-range"), body
        data = bytes(range(100))
        self.assertEqual(part("bytes=0-1"), (206, "bytes 0-1/100", data[:2]))
        self.assertEqual(part("bytes=90-"), (206, "bytes 90-99/100", data[90:]))
        self.assertEqual(part("bytes=-5"), (206, "bytes 95-99/100", data[95:]))
        self.assertEqual(part("bytes=50-500"), (206, "bytes 50-99/100", data[50:]))
        self.assertEqual(part("bytes=100-"), (416, "bytes */100", b""))
        self.assertEqual(part("bytes=0-1,4-5")[0], 200)
        self.assertEqual(part("bytes=0-1", If_Range='"old"')[0], 200)

    def test_an_unchanged_file_is_not_sent_again(self):
        etag = self.g.ask(P + "/app.js")[1]["etag"]
        status, _, body = self.g.ask(P + "/app.js", If_None_Match="W/" + etag)
        self.assertEqual((status, body), (304, b""))

    def test_head_and_other_methods(self):
        status, h, body = self.g.ask(P + "/", "HEAD")
        self.assertEqual((status, h["content-length"], body), (200, "13", b""))
        self.assertEqual(self.g.ask(P + "/", "POST", "x")[0], 405)

    def test_unclear_requests_are_refused(self):
        for lines in ("Content-Length: 1\r\nTransfer-Encoding: chunked", "Content-Length: 1\r\nContent-Length: 2",
                      "Transfer-Encoding: gzip, chunked", "Bad Name: x", "Content-Length: +1", " folded: x"):
            out = self.g.raw(f"GET {P}/ HTTP/1.1\r\nHost: x\r\n{lines}\r\n\r\n")
            self.assertTrue(out.startswith(b"HTTP/1.1 400"), lines)
        self.assertTrue(self.g.raw("GET https://x/ HTTP/1.1\r\n\r\n").startswith(b"HTTP/1.1 400"))

    def test_health(self):
        self.assertEqual(json.loads(self.g.ask(P + "/.orchestra/health")[2]), {"version": 4, "app": None})


class Apps(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        os.environ["SAIL_API_KEY"] = "never"
        cls.g = Gate({"app.py": APP}, "exec python3 app.py")

    @classmethod
    def tearDownClass(cls):
        cls.g.stop()

    def test_the_app_never_sees_the_secret(self):
        status, h, body = self.g.ask(P + "/x?a=1", "POST", "hello", Cookie=f"b=2; __Host-artifact={SECRET}",
                                     Referer=f"https://{HOST}{P}/page")
        self.assertEqual(status, 200)
        self.assertNotIn(SECRET.encode(), body)
        got = json.loads(body)
        self.assertEqual((got["path"], got["method"], got["body"]), ("/x?a=1", "POST", "hello"))
        self.assertEqual(got["headers"]["Cookie"], "b=2")
        self.assertEqual(got["headers"]["Referer"], f"https://{HOST}/page")
        self.assertEqual(got["headers"]["Host"], HOST)
        self.assertNotIn("SAIL_API_KEY", got["env"])
        self.assertNotIn("x-frame-options", h)
        self.assertEqual(h["content-security-policy"], "default-src 'self'")
        self.assertEqual(h["referrer-policy"], "same-origin")

    def test_refused_requests_do_not_reach_the_app(self):
        self.assertEqual(self.g.ask("/secretless")[0], 403)
        with open(self.g.dir + "/app.log") as f:
            self.assertNotIn("secretless", f.read())

    def test_a_chunked_body_arrives(self):
        out = self.g.raw(f"POST {P}/c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n"
                         "3\r\nabc\r\n0\r\n\r\nGET /smuggled HTTP/1.1\r\n\r\n")
        self.assertTrue(out.startswith(b"HTTP/1.1 200"))
        self.assertEqual(out.count(b"HTTP/1.1"), 1)

    def test_redirects_keep_the_address(self):
        self.assertEqual(self.g.ask(P + "/move")[1]["location"], P + "/there")

    def test_a_stream_arrives_as_it_is_written(self):
        start = time.monotonic()
        with self.g.connect(f"GET {P}/stream HTTP/1.1\r\nHost: x\r\n\r\n") as s:
            seen = b""
            while b"data: 0" not in seen:
                seen += s.recv(1000)
            first = time.monotonic() - start
            while True:
                got = s.recv(1000)
                if not got:
                    break
                seen += got
        self.assertIn(b"data: 2", seen)
        self.assertGreater(time.monotonic() - start - first, 0.5)

    def test_websocket(self):
        key = base64.b64encode(b"0" * 16).decode()
        head = (f"Host: {HOST}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n"
                f"Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n\r\n")
        self.assertTrue(self.g.raw("GET /ws HTTP/1.1\r\n" + head).startswith(b"HTTP/1.1 403"))
        with self.g.connect(f"GET {P}/ws HTTP/1.1\r\n" + head) as s:
            got = b""
            while b"\r\n\r\n" not in got:
                got += s.recv(1000)
            self.assertTrue(got.startswith(b"HTTP/1.1 101"))
            for word in (b"one", b"two"):
                s.sendall(word)
                self.assertEqual(s.recv(100), b"echo:" + word)

    def test_it_starts_again_after_a_crash(self):
        self.assertEqual(self.g.ask(P + "/die")[0], 502)
        self.assertEqual(self.g.ask(P + "/back")[0], 200)


class BrokenApp(unittest.TestCase):
    def test_a_broken_app_is_not_started_for_ever(self):
        g = Gate({"x": ""}, "echo no good; exit 7")
        try:
            status, _, body = g.ask(P + "/")
            self.assertEqual(status, 502)
            self.assertIn(b"not running", body)
            health = json.loads(g.ask(P + "/.orchestra/health")[2])
            self.assertEqual(health["app"], {"state": "stopped", "exit": 7})
            with open(g.dir + "/app.log") as f:
                self.assertEqual(f.read().splitlines().count("no good"), 5)
        finally:
            g.stop()


if __name__ == "__main__":
    unittest.main()
