"""Stands in for `codex app-server proxy`, for tests/delivery.sh: a WebSocket on
stdin and stdout to a daemon with the thread that is asked for and a subagent of
it.

The turn of each runs until its `turn/interrupt`, which takes 2 seconds while
$HOME/fake-slow exists. Each call goes to $HOME/fake-proxy-calls, its method and
its parameters as JSON.
"""

import base64
import hashlib
import json
import os
import struct
import sys
import time

LOG = os.path.expanduser("~/fake-proxy-calls")
SUBAGENT = "0197bbbb-1111-7222-8333-444444444444"
read, out = sys.stdin.buffer.read, sys.stdout.buffer


def exactly(n):
    data = read(n)
    if len(data) < n:
        sys.exit()
    return data


def receive():
    first, second = exactly(2)
    size = second & 127
    if size == 126:
        size = struct.unpack(">H", exactly(2))[0]
    elif size == 127:
        size = struct.unpack(">Q", exactly(8))[0]
    mask = exactly(4)
    data = bytes(b ^ mask[i % 4] for i, b in enumerate(exactly(size)))
    if first & 15 != 1:
        sys.exit()
    return json.loads(data)


def send(message):
    data = json.dumps(message).encode()
    size = bytes([len(data)]) if len(data) < 126 else b"\x7e" + struct.pack(">H", len(data))
    out.write(b"\x81" + size + data)
    out.flush()


head = b""
while not head.endswith(b"\r\n\r\n"):
    head += exactly(1)
fields = [line.split(b":", 1) for line in head.split(b"\r\n") if b":" in line]
key = next(value.strip() for name, value in fields if name.lower() == b"sec-websocket-key")
accept = base64.b64encode(hashlib.sha1(key + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
out.write(
    b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
    b"Sec-WebSocket-Accept: " + accept + b"\r\n\r\n"
)
out.flush()
while True:
    call = receive()
    with open(LOG, "a") as f:
        f.write(f"{call['method']} {json.dumps(call.get('params'))}\n")
    if "id" not in call:
        continue
    result = {}
    if call["method"] == "thread/read":
        thread = call["params"]["threadId"]
        with open(LOG) as f:
            ended = any(l.startswith("turn/interrupt ") and thread in l for l in f)
        # The daemon's own messages come in between.
        send({"method": "thread/status/changed", "params": {}})
        result = {
            "thread": {
                "id": thread,
                "status": {"type": "idle" if ended else "active"},
                "turns": [{"id": "turn-1", "status": "interrupted" if ended else "inProgress"}],
            }
        }
    elif call["method"] == "turn/interrupt" and os.path.exists(os.path.expanduser("~/fake-slow")):
        time.sleep(2)
    elif call["method"] == "thread/list":
        result = {"data": [{"id": SUBAGENT, "status": {"type": "active"}}]}
    send({"id": call["id"], "result": result})
