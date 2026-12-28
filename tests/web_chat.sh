#!/bin/bash
# tests/web_chat.sh — the web GUI's sign-in, its chat API and its event
# stream, asked with curl. Runs the real binary; the agent is a terminal that
# shows what the test wants (tests/lib/fake-screen.py). About 20 seconds.
set -euo pipefail
TESTS="$(cd "$(dirname "$0")" && pwd)"
BIN="$(realpath "${BIN:-$TESTS/../tui/target/debug/orchestra}")"
source "$TESTS/lib/tmux-isolation.sh"
SERVE=""
cleanup() { [ -z "$SERVE" ] || kill "$SERVE" 2>/dev/null || true; orch_test_cleanup; }
trap cleanup EXIT
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
export LC_ALL=C.UTF-8
unset CLAUDE_CODE_SESSION_ID

ID=aaaaaaaa-1111-2222-3333-444444444444
WORK="$HOME/proj"
S="$HOME/.orchestra"
TRANSCRIPT="$HOME/.claude/projects/$(sed 's#[^A-Za-z0-9-]#-#g' <<<"$WORK")/$ID.jsonl"
mkdir -p "$WORK" "$HOME/bin" "$S/sessions/fake" "$(dirname "$TRANSCRIPT")"
# This node belongs to me@example.com and serves the GUI.
cat > "$HOME/bin/tailscale" <<'E'
#!/bin/bash
case "$1" in
status) echo '{"Self":{"UserID":7},"User":{"7":{"LoginName":"me@example.com"}}}' ;;
serve) echo "{\"TCP\":{\"8443\":{\"HTTPS\":true}},\"Web\":{\"box.ts.net:8443\":{\"Handlers\":{\"/\":{\"Proxy\":\"http://127.0.0.1:$(cat ~/.orchestra/web-port)\"}}}}}" ;;
esac
E
chmod +x "$HOME/bin/tailscale"
export PATH="$HOME/bin:$PATH"

PASS=0; FAIL=0
check() { # check <name> <got> <want>
    if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "  PASS: $1"
    else FAIL=$((FAIL+1)); echo "  FAIL: $1: got '$2', want '$3'"; fi
}
until_true() { # until_true <seconds> <command...>
    local end=$(($(date +%s) + $1)); shift
    until "$@"; do [ "$(date +%s)" -lt "$end" ] || return 1; sleep 0.2; done
}

RULE="$(printf '─%.0s' {1..60})"
# screen <text>: what the agent draws above its input box.
screen() { printf '%s\n\n%s\n❯ \n%s\n  ⏵⏵ auto mode on · %s\n' "$1" "$RULE" "$RULE" "${2:-esc to interrupt}" > "$HOME/screen.new"; mv "$HOME/screen.new" "$HOME/screen"; }
menu() { printf '%s\n' "$1" > "$HOME/screen.new"; mv "$HOME/screen.new" "$HOME/screen"; }
row() { # row <user|assistant> <content as JSON>
    printf '{"type":"%s","timestamp":"2026-12-01T00:00:00.000Z","message":{"role":"%s","content":%s}}\n' "$1" "$1" "$2" >> "$TRANSCRIPT"
}
cat > "$S/sessions/fake/state.json" <<E
{"name":"fake","prompt":"old","worktree_path":"$WORK","created_at":1,"last_activity":1,"state":"Working","id":"$ID","external_id":"$ID","backend":"claude"}
E
touch "$S/sessions/fake.ready"
row user '"hello agent"'
row assistant '[{"type":"text","text":"First answer."}]'
screen $'❯ hello agent\n\n● First answer.' 'ready'
tmux new-session -d -s fake -x 100 -y 30 "python3 $TESTS/lib/fake-screen.py"

PORT="${PORT:-$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')}"
"$BIN" serve "127.0.0.1:$PORT" > "$HOME/serve.log" 2>&1 &
SERVE=$!
URL="http://127.0.0.1:$PORT"
until_true 10 curl -sf -o /dev/null "$URL/manifest.json"
TOKEN="$("$BIN" web token)"
api() { curl -s -m 20 -H "Authorization: Bearer $TOKEN" "$@"; }
code() { curl -s -m 20 -o /dev/null -w '%{http_code}' "$@"; }

echo "--- who may come in ---"
check "the token file is private" "$(stat -c %a "$S/web-token")" 600
check "nobody without a login" "$(code "$URL/api/v2/chats/$ID") $(code "$URL/api/board") $(code "$URL/")" "401 401 401"
check "the sign-in page names the address" "$(curl -s "$URL/" | grep -c 'href="https://box.ts.net:8443/"')" 1
ME="Tailscale-User-Login: me@example.com"
check "the owner, through tailscale" "$(code -H "$ME" "$URL/api/v2/chats/$ID")" 200
check "another tailnet user" "$(code -H "Tailscale-User-Login: you@example.com" "$URL/api/v2/chats/$ID")" 401
OUT="$("$BIN" web)"
check "orchestra web" "$(head -1 <<<"$OUT") $(grep -c me@example.com <<<"$OUT")" "https://box.ts.net:8443 1"
KEYS="$URL/api/v2/chats/$ID/keys"
NONE='{"keys":["nothing"]}' # refused with 400 once it is let in
check "a write without an origin" "$(code -H "$ME" -d "$NONE" "$KEYS")" 403
check "a write from another site" "$(code -H "$ME" -H "Origin: https://evil.example" -d "$NONE" "$KEYS")" 403
check "a write from the page" "$(code -H "$ME" -H "Origin: $URL" -d "$NONE" "$KEYS")" 400
check "a write from a script" "$(code -H "Authorization: Bearer $TOKEN" -d "$NONE" "$KEYS")" 400
check "a wrong token" "$(code -d '{"token":"x"}' "$URL/api/v2/login")" 401
COOKIE="$(curl -si -d "{\"token\":\"$TOKEN\"}" "$URL/api/v2/login" | tr -d '\r' | sed -n 's/^Set-Cookie: \([^;]*\);.*/\1/p')"
check "the cookie of the right one" "$(code -H "Cookie: $COOKIE" "$URL/api/v2/chats/$ID")" 200
check "the old page" "$(code -H "$ME" "$URL/classic")" 200

check "no other site can frame it" "$(for p in / /classic /a/x /api/board /api/v2/state; do curl -s -D - -o /dev/null -H "$ME" "$URL$p" | grep -ci '^x-frame-options: DENY'; done | xargs)" "1 1 1 1 1"
TAG="$(curl -s -D - -o /dev/null -H "$ME" "$URL/js/main.js" | tr -d '\r' | sed -n 's/^ETag: //p')"
check "a file the browser has is not sent again" "$(curl -s -o "$HOME/again" -w '%{http_code} %{size_download}' -H "$ME" -H "If-None-Match: $TAG" "$URL/js/main.js") $(code -H "$ME" -H 'If-None-Match: "0"' "$URL/js/main.js")" "304 0 200"
check "nor told about without a login" "$(code -H "If-None-Match: $TAG" "$URL/js/main.js")" 401
CONFIG="$(cat "$S/config.json" 2>/dev/null || echo '{}')"
echo '{"web_users": [' > "$S/config.json"
check "a broken config: no login, but the token" "$(code -H "$ME" "$URL/api/board") $(code -H "Authorization: Bearer $TOKEN" "$URL/api/board") $(grep -c 'nobody may sign in through Tailscale' "$HOME/serve.log")" "401 200 1"
echo "$CONFIG" > "$S/config.json"
check "a repaired config" "$(code -H "$ME" "$URL/api/board")" 200
# Without a sign-in, a request that never ends its headers takes no memory.
rss() { awk '/VmRSS/ {print int($2 / 1024)}' "/proc/$SERVE/status"; }
BEFORE="$(rss)"
check "endless headers" "$(python3 - "$PORT" <<'E'
import socket, sys
s = socket.create_connection(("127.0.0.1", int(sys.argv[1])), 10)
got = b""
try:
    s.sendall(b"GET / HTTP/1.1\r\nX: ")
    for _ in range(100):
        s.sendall(b"a" * (1 << 20))
except OSError:
    pass
try:
    got = s.recv(100)
except OSError:
    pass
print(got[9:12].decode())
E
) $([ $(($(rss) - BEFORE)) -lt 30 ] && echo small)" "431 small"

echo "--- the chat ---"
chat() { api "$URL/api/v2/chats/$ID" | python3 -c "
import json, sys
c = json.load(sys.stdin)
print(($1))"; }
is() { [ "$(chat "$1")" = "$2" ]; }
soon() { # soon <name> <expression> <want>: the page sees it within 4 s
    until_true 4 is "$2" "$3" || true
    check "$1" "$(chat "$2")" "$3"
}
check "items" "$(chat "[i['type'] + ':' + i['text'] for i in c['items']]")" "['user:hello agent', 'assistant:First answer.']"
soon "ready, nothing live" "c['chat']['status'], c['live'], c['prompt']" "('ready', None, None)"
row user '"and now?"'
screen $'● First answer.\n\n❯ and now?\n\n● I am writing a long\n  answer\n\n✶ Doodling… (3s · ↓ 9 tokens)'
soon "a reply as it is written" "c['chat']['status'], c['live']" "('working', 'I am writing a long answer')"
row assistant '[{"type":"text","text":"I am **writing** a long answer that is done."}]'
soon "not twice once it is in the transcript" "len(c['items']), c['live']" "(4, None)"
# Claude Code draws a tool call without its result line at first: a grey dot.
screen $'\e[38;5;231m● \e[39mI look first.\n\n✻ Doodling… (3s)'
soon "text has a white dot" "c['chat']['status'], c['live']" "('working', 'I look first.')"
screen $'\e[38;5;231m● \e[39mI look first.\n\n\e[38;5;248m● \e[39mRunning \e[1m1 \e[0mshell command…\n\n✻ Doodling… (4s)'
check "a tool call that starts is not text, and the text stays" "$(sleep 0.6; chat "c['chat']['status'], c['live']")" "('working', 'I look first.')"
# The transcript gets the text only seconds later.
screen $'\e[38;5;231m● \e[39mI look first.\n\n  \e[38;5;248mRan \e[1m1 \e[0m\e[38;5;248mshell command\e[39m\n\n✻ Doodling… (5s)'
check "a call that ran is not text either" "$(sleep 0.6; chat "c['live']")" "I look first."
row assistant '[{"type":"text","text":"I look first."}]'
soon "it goes when the transcript has it" "c['items'][-1]['text'], c['live']" "('I look first.', None)"
# It draws on the alternate screen: the start of a long text scrolls off.
screen $'\e[38;5;231m● \e[39mA long text starts.\n\n  The second paragraph has several words.\n\n✻ Doodling… (3s)'
soon "a long text starts" "c['live']" "A long text starts.

The second paragraph has several words."
screen $'  The second paragraph has several words.\n\n  The third one follows it.\n\n✻ Doodling… (3s)'
soon "it stays when its start scrolls off" "c['live']" "A long text starts.

The second paragraph has several words.

The third one follows it."
row assistant '[{"type":"tool_use","id":"a","name":"Bash","input":{"command":"cargo test"}}]'
soon "a running call" "c['items'][-1]['calls'][0]['title'], c['items'][-1]['calls'][0]['output'], c['activity']" "('cargo test', None, 'Running: cargo test · 1 step')"
check "no such chat" "$(code -H "Authorization: Bearer $TOKEN" "$URL/api/v2/chats/nope")" 404

echo "--- a question and its keys ---"
menu "$RULE
 Bash command
 cargo test

 Do you want to proceed?
 ❯ 1. Yes
   2. No

 esc to cancel"
soon "the menu" "c['chat']['status'], [(o['key'], o['label']) for o in c['prompt']['options']]" "('waiting', [('1', 'Yes'), ('2', 'No')])"
PROMPT="$(chat "c['prompt']['id']")"
menu "$RULE
 Bash command
 rm -rf /

 Do you want to proceed?
 ❯ 1. Yes
   2. No

 esc to cancel"
sleep 0.3
check "an answer to an older question" "$(code -H "Authorization: Bearer $TOKEN" -d "{\"keys\":[\"1\"],\"prompt\":\"$PROMPT\"}" "$KEYS") $(cat "$HOME/typed" 2>/dev/null)" "409 "
soon "the new menu" "'rm -rf' in c['prompt']['text']" True
PROMPT="$(chat "c['prompt']['id']")"
api -d "{\"keys\":[\"Down Enter\"],\"prompt\":\"$PROMPT\"}" "$KEYS" >/dev/null
api -d '{"text":"it'"'"'s -x;"}' "$KEYS" >/dev/null
api -d '{"text":"two\nlines"}' "$KEYS" >/dev/null
api -X POST "$URL/api/v2/chats/$ID/interrupt" >/dev/null
is_typed() { [ "$(cat -v "$1")" = "$2" ]; } # is_typed <file> <what>
esc_typed() { [[ "$(cat -v "$HOME/typed")" == *'^[[201~^[' ]]; }
until_true 4 esc_typed || true
check "keys as they arrive" "$(cat -v "$HOME/typed")" "^[[B^Mit's -x;^[[200~two
lines^[[201~^["
check "the screen is no longer served" "$(code -H "Authorization: Bearer $TOKEN" "$URL/api/v2/chats/$ID/screen")" 404
menu "❯ /cost

$RULE
 Usage
 Total cost: \$0.00

 esc to cancel"
soon "a panel without options" "'Total cost' in c['prompt']['text'], c['prompt']['options']" "(True, [])"
OLD="$PROMPT"
PROMPT="$(chat "c['prompt']['id']")"
: > "$HOME/typed"
check "a typed answer to an older question" "$(code -H "Authorization: Bearer $TOKEN" -d "{\"text\":\"1\",\"enter\":true,\"prompt\":\"$OLD\"}" "$KEYS") $(cat -v "$HOME/typed")" "409 "
GOT="$(code -H "Authorization: Bearer $TOKEN" -d "{\"text\":\"abc\",\"enter\":true,\"prompt\":\"$PROMPT\"}" "$KEYS")"
until_true 4 is_typed "$HOME/typed" "abc^M" || true
check "a typed answer" "$GOT $(cat -v "$HOME/typed")" "200 abc^M"

echo "--- events ---"
screen $'❯ and now?\n\n● I am writing a long answer that is done.' 'ready'
timeout 5 curl -sN -H "$ME" "$URL/api/v2/events?chat=$ID&delta=1" > "$HOME/events" || true &
STREAM=$!
sleep 2
row user '[{"type":"tool_result","tool_use_id":"a","content":"ok"}]'
row assistant '[{"type":"text","text":"All passed."}]'
wait "$STREAM"
check "events" "$(python3 - "$HOME/events" <<'E'
import json, sys
seen = []
for block in open(sys.argv[1]).read().split("\n\n"):
    lines = block.split("\n")
    if len(lines) == 2 and lines[0].startswith("event: "):
        seen.append((lines[0][7:], json.loads(lines[1][6:])))
kinds = [k for k, _ in seen]
print(sorted(set(kinds)), kinds.count("chat"))
items = next(v for k, v in seen if k == "chat")["items"]
for k, v in seen:
    if k == "chat_delta":
        at = [i["id"] for i in items].index(v["after"]) + 1
        items = items[:at] + v["items"]
        assert len(items) == v["total"]
print(items[-1]["text"], items[-2]["calls"][0]["output"])
E
)" "['chat', 'chat_delta', 'state'] 1
All passed. ok"

echo "--- images ---"
printf '\xff\xd8\xff\xe0image' > "$HOME/i.jpg"
upload() { api -H "X-Orchestra-Page: 1" --data-binary "@$HOME/i.jpg" "$URL/api/uploads" | python3 -c "import json, sys; print(json.load(sys.stdin)['id'])"; }
SENT="$(upload)"; OTHER="$(upload)"; LINK="$(python3 -c 'import uuid; print(uuid.uuid4())')"
ln -s "$HOME/i.jpg" "$S/uploads/$LINK.jpg"
row user "\"look\\n[Attached image: $S/uploads/$SENT.jpg]\\n[Attached image: $S/uploads/$LINK.jpg]\""
IMAGES="/api/v2/chats/$ID/images"
soon "a message names its images" "c['items'][-1].get('images')" "['$IMAGES/$SENT', '$IMAGES/$LINK']"
HEAD="$(api -D - -o "$HOME/got.jpg" "$URL$IMAGES/$SENT" | tr -d '\r')"
check "the image" "$(head -1 <<<"$HEAD") $(cmp "$HOME/i.jpg" "$HOME/got.jpg" && echo same)" "HTTP/1.1 200 OK same"
check "is private and nothing but an image" "$(grep -ciE '^(content-type: image/jpeg|x-content-type-options: nosniff|cache-control: private, .*)$' <<<"$HEAD")" 3
check "not without a login" "$(code "$URL$IMAGES/$SENT")" 401
AUTH="Authorization: Bearer $TOKEN"
check "not one that no message here carries, a link, or a path" "$(for i in "$OTHER" "$LINK" "..%2f..%2fweb-token" "$SENT.jpg" "x"; do code -H "$AUTH" "$URL$IMAGES/$i"; echo; done | xargs)" "404 404 404 404 404"

echo "--- pi: stop with a message queued ---"
mkdir -p "$S/sessions/fakepi" "$HOME/pi"
cat > "$S/sessions/fakepi/state.json" <<E
{"name":"fakepi","prompt":"old","worktree_path":"$WORK","created_at":1,"last_activity":1,"state":"Working","id":"pi-1","external_id":"pi-1","backend":"pi"}
E
touch "$S/sessions/fakepi.ready"
pi_screen() { # pi_screen <text above> <rule above the box> <in the box>
    printf '%s\n%s\n%s\n%s\n /w\n 1.9%%/100k (auto)\n' "$1" "$2" "$3" "$RULE" > "$HOME/pi/screen.new"
    mv "$HOME/pi/screen.new" "$HOME/pi/screen"
}
pi_screen $' I am writing a long answer\n\n Steering: and say BANANA\n ↳ Alt+Up to edit all queued messages' '── ⠧ Working ─────────────' ''
tmux new-session -d -s fakepi -x 80 -y 24 "HOME=$HOME/pi python3 $TESTS/lib/fake-screen.py"
queued() { api "$URL/api/v2/chats/pi-1" | python3 -c "import json, sys; c = json.load(sys.stdin); print(c['queued'], c['live'])"; }
is_queued() { [ "$(queued)" = "['and say BANANA'] …

I am writing a long answer" ]; }
until_true 4 is_queued || true
check "pi's queue and its text without a start" "$(queued)" "['and say BANANA'] …

I am writing a long answer"
api -X POST "$URL/api/v2/chats/pi-1/interrupt" > "$HOME/stopped" &
STOP=$!
until_true 4 test -s "$HOME/pi/typed" || true
pi_screen ' I am writing a long answer' "$RULE" 'and say BANANA'
wait "$STOP"
until_true 4 is_typed "$HOME/pi/typed" "^[^M" || true
timeout 3 curl -sN -H "$ME" "$URL/api/v2/events?chat=$ID,pi-1&delta=1" > "$HOME/both" || true
check "one stream for two chats" "$(python3 - "$HOME/both" <<'E'
import json, sys
ids = set()
for block in open(sys.argv[1]).read().split("\n\n"):
    lines = block.split("\n")
    if lines[0] == "event: chat" and len(lines) == 2:
        ids.add(json.loads(lines[1][6:])["chat"]["id"])
print(*sorted(ids))
E
)" "$ID pi-1"
check "the queued message goes in" "$(cat -v "$HOME/pi/typed")" "^[^M"
tmux kill-session -t =fakepi

echo "--- stopped ---"
tmux kill-session -t =fake
soon "a stopped agent" "c['chat']['status'], len(c['items'])" "('stopped', 8)"
check "no keys" "$(code -H "Authorization: Bearer $TOKEN" -d '{"keys":["1"]}' "$KEYS")" 409
# A stream that always has something to send ends too, within about 15 s.
timeout 30 curl -sN -H "Authorization: Bearer $TOKEN" "$URL/api/v2/events?chat=$ID&delta=1" > "$HOME/busy" &
STREAM=$!
sleep 1
"$BIN" web token --new >/dev/null
START=$SECONDS
while kill -0 "$STREAM" 2>/dev/null && [ $((SECONDS - START)) -lt 25 ]; do row user '"more"'; sleep 0.5; done
RC=0; wait "$STREAM" || RC=$?
check "the old token's stream ends" "$RC $([ $((SECONDS - START)) -lt 20 ] && echo soon)" "0 soon"
check "it was busy until then" "$([ "$(grep -c '^event: chat' "$HOME/busy")" -gt 15 ] && echo yes)" yes
check "the old token stops working" "$(code -H "Authorization: Bearer $TOKEN" "$URL/api/v2/chats/$ID")" 401

echo "$PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
