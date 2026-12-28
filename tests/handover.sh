#!/bin/bash
# tests/handover.sh — `orchestra serve` moves to a new build by itself: same
# process, port kept open, no request refused, nothing cut off halfway. A
# broken build is not switched to, and `orchestra upgrade` says so.
# Runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
# Linux only (/proc). Takes about a minute.
#   bash tests/handover.sh          every part, all at the same time
#   bash tests/handover.sh space    only this one
set -euo pipefail
PARTS="held space switch"
DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="${BIN:-$DIR/../tui/target/debug/orchestra}"
BIN="$(realpath "$BIN")"
if [ $# -eq 0 ]; then
    # Each part has its own HOME, tmux server and web server.
    out="$(mktemp -d)"; trap 'rm -rf "$out"' EXIT
    pids=""
    for p in $PARTS; do
        BIN="$BIN" timeout -k 60 180 bash "$0" "$p" > "$out/$p" 2>&1 & pids="$pids $!"
    done
    bad=0
    for p in $pids; do wait "$p" || bad=1; done
    for p in $PARTS; do cat "$out/$p"; done
    exit $bad
fi
PART="$1"
case " $PARTS " in *" $PART "*) ;; *) echo "no part $PART: $PARTS" >&2; exit 2 ;; esac
source "$DIR/lib/tmux-isolation.sh"
trap 'touch "$HOME/stop"; orch_test_cleanup' EXIT
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
# Nothing listens there: no request may reach Sail.
export ORCHESTRA_SAIL_API="http://127.0.0.1:9"

PASS=0; FAIL=0
check() { # check <name> <command...>
    local name="$1"; shift
    if "$@"; then PASS=$((PASS+1)); echo "  PASS: $name"; return; fi
    FAIL=$((FAIL+1)); echo "  FAIL: $name"
    tail -n 20 "$HOME/serve.log" "$HOME/upgraded" 2>/dev/null || true
}
within() { # within <seconds> <command...>: until it succeeds
    local end=$((SECONDS + $1)); shift
    until "$@"; do [ "$SECONDS" -lt "$end" ] || return 1; sleep 0.2; done
}

NEW="$HOME/orchestra/tui/target/release/orchestra" # every server runs this copy
mkdir -p "$(dirname "$NEW")" "$HOME/.orchestra" "$HOME/.cargo" "$HOME/fake" "$HOME/notail" "$HOME/.orchestra/locks" "$HOME/.orchestra/sessions/slow"
touch "$HOME/.cargo/env"
# Nothing to pull and nothing to build.
printf '#!/bin/bash\nexit 0\n' | tee "$HOME/fake/git" > "$HOME/fake/cargo"
# The machine's own tailnet stays as it is.
printf '#!/bin/bash\nexit 1\n' > "$HOME/notail/tailscale"
# An agent that does not start, for "a message is being sent".
printf '#!/bin/bash\nexit 1\n' > "$HOME/notail/claude"
chmod +x "$HOME/fake/"* "$HOME/notail/"*
echo '{"name":"slow","prompt":"p","worktree_path":"/tmp","created_at":1,"last_activity":1,"state":"Idle","id":"slow-id","backend":"claude"}' \
    > "$HOME/.orchestra/sessions/slow/state.json"
export PATH="$HOME/notail:$PATH"
new_build() { cp "$1" "$NEW.new"; chmod 755 "$NEW.new"; mv "$NEW.new" "$NEW"; }
upgrade() { # upgrade <binary>: sets rc
    rc=0
    PATH="$HOME/fake:$PATH" "$1" upgrade > "$HOME/upgraded" 2>&1 || rc=$?
}
exe_of() { readlink "/proc/$1/exe"; }
on_new_build() { [ "$(exe_of "$1")" = "$NEW" ]; }
on_old_build() { [ "$(exe_of "$1")" = "$NEW (deleted)" ]; }
answers() { curl -sf -m 5 -o /dev/null "http://127.0.0.1:$P/manifest.json"; }
server_pid() { python3 - "$HOME/.orchestra/services" <<'PY'
import glob, json, os, sys
for f in glob.glob(sys.argv[1] + "/serve-*.json"):
    pid = json.load(open(f))["pid"]
    if os.path.exists(f"/proc/{pid}"):
        print(pid)
PY
}
free_port() { python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'; }

TOKEN="$(printf '0123456789abcdef%.0s' 1 2 3 4)"
(umask 077; echo "$TOKEN" > "$HOME/.orchestra/web-token")
echo "CHECK_ME=one" > "$HOME/.orchestra/env"
new_build "$BIN"
P="$(free_port)"

# A new connection every 20 ms; a line for each: "ok <ms>" or "fail <why>".
cat > "$HOME/probe.py" <<'PY'
import os, socket, sys, threading, time
port, path, out, stop = int(sys.argv[1]), sys.argv[2], sys.argv[3], sys.argv[4]
token = sys.argv[5]
log, lock = open(out, "w", buffering=1), threading.Lock()
def ask():
    at = time.time()
    try:
        s = socket.create_connection(("127.0.0.1", port), timeout=20)
        s.sendall(f"GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n".encode())
        got = b""
        while part := s.recv(65536):
            got += part
        line = f"ok {int((time.time() - at) * 1000)}" if got.startswith(b"HTTP/1.1 200") else f"fail {got[:60]}"
    except OSError as e:
        line = f"fail {e!r}"
    with lock:
        log.write(line + "\n")
asked = []
while not os.path.exists(stop):
    asked.append(threading.Thread(target=ask))
    asked[-1].start()
    time.sleep(0.02)
for t in asked:
    t.join()
PY
probe() { # probe <port> <path> <file>: until stop_probe
    rm -f "$HOME/stop"
    python3 "$HOME/probe.py" "$1" "$2" "$3" "$HOME/stop" "$TOKEN" &
    PROBE=$!
}
stop_probe() { sleep 1; touch "$HOME/stop"; wait "$PROBE"; }
none_failed() { ! grep -m3 '^fail' "$1"; }
enough() { [ "$(grep -c '^ok' "$1")" -ge 50 ]; }
none_over() { ! awk -v most="$1" '$1 == "ok" && $2 > most { print; slow = 1 } END { exit !slow }' "$2"; }

tmux new-session -d -s orchestra-serve "'$NEW' serve 127.0.0.1:$P 2>&1 | tee -a '$HOME/serve.log'"
check "the server starts" within 15 answers
N="$(server_pid)"

if [ "$PART" = switch ]; then
echo "--- no gap, in a tmux pane with a pipe ---"
TEE="$(pgrep -f "^tee -a $HOME/serve.log")"
probe "$P" /manifest.json "$HOME/probed"
sleep 0.5
new_build "$BIN"
upgrade "$NEW"
check "the upgrade ends well" [ "$rc" = 0 ]
check "and says that the same process runs the new build" \
    grep -qF "orchestra serve (pid $N) runs the new build." "$HOME/upgraded"
check "which is so" on_new_build "$N"
stop_probe
check "no request failed" none_failed "$HOME/probed"
check "of at least 50" enough "$HOME/probed"
check "none took over 2 s" none_over 2000 "$HOME/probed"
check "tee still runs" kill -0 "$TEE"

echo "--- the port is no child's ---"
only_the_server_has_it() { # the pids that hold the listener's socket
    python3 - "$P" "$N" <<'PY'
import glob, os, sys
port, pid = int(sys.argv[1]), sys.argv[2]
rows = [l.split() for l in open("/proc/net/tcp").readlines()[1:]]
[inode] = [r[9] for r in rows if r[3] == "0A" and int(r[1].split(":")[1], 16) == port]
holders = set()
for fd in glob.glob("/proc/[0-9]*/fd/*"):
    try:
        if os.readlink(fd) == f"socket:[{inode}]":
            holders.add(fd.split("/")[2])
    except OSError:
        pass
sys.exit(holders != {pid})
PY
}
check "only the server holds it" within 5 only_the_server_has_it

echo "--- a broken build ---"
printf '#!/bin/sh\necho broken >&2\nexit 1\n' > "$HOME/broken"
new_build "$HOME/broken"
upgrade "$BIN"
check "the upgrade fails" [ "$rc" = 1 ]
check "and says why" grep -qF "orchestra serve (pid $N) still runs the old build: its check failed: broken" "$HOME/upgraded"
check "the server still answers" answers
check "as the old build" on_old_build "$N"
new_build "$BIN"
check "the next good build is switched to" within 15 on_new_build "$N"

echo "--- the env file is read again ---"
within 5 answers
echo "CHECK_ME=two" > "$HOME/.orchestra/env"
new_build "$BIN"
check "the server switches" within 15 on_new_build "$N"
within 5 answers
not_passed_on() { ! tr '\0' '\n' < "/proc/$N/environ" | grep '^CHECK_ME='; }
check "the old value is not passed on" not_passed_on
check "it is still the same process" [ "$(server_pid)" = "$N" ]

echo "--- started without tmux ---"
tmux kill-session -t =orchestra-serve
setsid "$NEW" serve "127.0.0.1:$P" >> "$HOME/serve.log" 2>&1 < /dev/null &
another() { local pid; pid="$(server_pid)"; [ -n "$pid" ] && [ "$pid" != "$N" ] && answers; }
check "it comes up" within 10 another
N="$(server_pid)"
new_build "$BIN"
check "it switches too" within 15 on_new_build "$N"
check "and answers" within 5 answers
fi

if [ "$PART" = held ]; then
echo "--- a request on its way is finished ---"
python3 - "$P" "$HOME" > "$HOME/late" <<'PY' &
import os, socket, sys, time
port, home = int(sys.argv[1]), sys.argv[2]
s = socket.create_connection(("127.0.0.1", port), timeout=30)
s.sendall(b"POST /api/v2/login HTTP/1.1\r\nHost: x\r\nContent-Length: 12\r\n\r\n{\"a\":")
open(home + "/half", "w").close()
while not os.path.exists(home + "/rest"):
    time.sleep(0.05)
s.sendall(b"\"bcde\"}")
print(s.recv(4096).split(b"\r\n")[0].decode())
PY
LATE=$!
within 5 test -e "$HOME/half"
sleep 0.3
new_build "$BIN"
sleep 3
check "the old build waits for it" on_old_build "$N"
touch "$HOME/rest"
wait "$LATE" || true
check "it gets its answer" grep -q "^HTTP/1.1 [0-9]" "$HOME/late"
check "then the server switches" within 10 on_new_build "$N"

echo "--- an event stream ends and does not hold it up ---"
within 5 answers
curl -sN -m 60 -H "Authorization: Bearer $TOKEN" "http://127.0.0.1:$P/api/v2/events" > "$HOME/events" 2>/dev/null &
STREAM=$!
check "the stream runs" within 10 grep -q "^event: state" "$HOME/events"
new_build "$BIN"
ended() { ! kill -0 "$STREAM" 2>/dev/null; }
check "it ends" within 10 ended
check "with the switch" within 5 on_new_build "$N"

echo "--- connections that send nothing ---"
within 5 answers
python3 - "$P" "$HOME/idle-stop" <<'PY' &
import os, socket, sys, time
idle = []
while not os.path.exists(sys.argv[2]):
    try:
        idle.append(socket.create_connection(("127.0.0.1", int(sys.argv[1]))))
    except OSError:
        pass
    time.sleep(0.5)
PY
IDLE=$!
sleep 1
new_build "$BIN"
check "do not hold it up" within 15 on_new_build "$N"
touch "$HOME/idle-stop"; wait "$IDLE" || true

echo "--- a message is being sent ---"
within 5 answers
# Its delivery waits for this lock, as for an agent that takes long.
exec 8> "$HOME/.orchestra/locks/deliver-slow.lock"; flock 8
check "a message is taken" curl -sf -m 5 -o /dev/null -H "Authorization: Bearer $TOKEN" \
    -d '{"text":"hi","msg_id":"message-1"}' "http://127.0.0.1:$P/api/v2/chats/slow-id/messages"
probe "$P" /manifest.json "$HOME/meanwhile"
new_build "$BIN"
sleep 12
check "the old build goes on" on_old_build "$N"
stop_probe
check "no request fails" none_failed "$HOME/meanwhile"
check "none takes over 500 ms" none_over 500 "$HOME/meanwhile"
flock -u 8; exec 8>&-
check "it switches once the message is done with" within 60 on_new_build "$N"
fi

if [ "$PART" = space ]; then
echo "--- a space ---"
within 5 answers
APP="$(free_port)"
python3 - "$APP" <<'PY' > /dev/null 2>&1 &
import http.server, sys, time
class App(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/slow":
            time.sleep(6)
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"hello")
http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), App).serve_forever()
PY
within 10 curl -sf -o /dev/null "http://127.0.0.1:$APP/"
"$NEW" space add App "127.0.0.1:$APP" > "$HOME/space"
GATE="$(grep -o '127.0.0.1:[0-9]*' "$HOME/space" | head -1 | cut -d: -f2)"
gate_answers() { curl -sf -m 5 -o /dev/null -H "Authorization: Bearer $TOKEN" "http://127.0.0.1:$GATE/"; }
check "its gate answers" within 10 gate_answers
probe "$GATE" / "$HOME/gated"
sleep 0.5
new_build "$BIN"
check "the server switches meanwhile" within 15 on_new_build "$N"
stop_probe
refused() { grep -m3 -i refused "$1"; }
not_refused() { ! refused "$1"; }
check "no request to it is refused" not_refused "$HOME/gated"
check "of at least 50 answered" enough "$HOME/gated"
slow() { curl -sf -m 20 -H "Authorization: Bearer $TOKEN" "http://127.0.0.1:$GATE/slow"; }
within 5 gate_answers
slow > "$HOME/slow" & SLOW=$!
sleep 0.5
new_build "$BIN"
check "a request that takes 6 s ends well" wait "$SLOW"
check "with its answer" [ "$(cat "$HOME/slow")" = hello ]
check "then the server switches" within 10 on_new_build "$N"
within 5 gate_answers
while [ ! -e "$HOME/slow-stop" ]; do slow || sleep 0.1; done > /dev/null &
AGAIN=$!
sleep 0.5
new_build "$BIN"
check "a client that asks a slow app again and again does not hold it up" within 15 on_new_build "$N"
touch "$HOME/slow-stop"; wait "$AGAIN" || true
fi

echo "handover $PART: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
