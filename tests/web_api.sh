#!/bin/bash
# tests/web_api.sh — the web GUI's API (docs/web-gui.md): state and actions,
# with curl against the real server, on a private tmux socket and a temp HOME,
# with fake agents. Takes about a minute. PORT=<n> picks the port.
set -euo pipefail
TESTS="$(cd "$(dirname "$0")" && pwd)"
BIN="$(realpath "${BIN:-$TESTS/../tui/target/debug/orchestra}")"
source "$TESTS/lib/tmux-isolation.sh"
SERVE=""; PUSH=""
cleanup() { kill $SERVE $PUSH 2>/dev/null || true; orch_test_cleanup; }
trap cleanup EXIT
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
export LC_ALL=C.UTF-8
unset CLAUDE_CODE_SESSION_ID SUBQ_API_KEY ORCHESTRA_WORK_REPO

DB="$HOME/.orchestra/orchestra.db"
REPO="$HOME/repo"
mkdir -p "$HOME/bin" "$HOME/.orchestra" "$REPO"
echo box > "$HOME/fake-mode"
# A token for this server alone (web/auth.rs).
TOKEN="$(printf '0123456789abcdef%.0s' 1 2 3 4)"
(umask 077; echo "$TOKEN" > "$HOME/.orchestra/web-token")
# The fake adds rows to a transcript that exists: make a new session's.
cat > "$HOME/bin/claude" <<EOF
#!/bin/bash
id=""
prev=""
for a in "\$@"; do case "\$prev" in --session-id|--resume) id="\$a" ;; esac; prev="\$a"; done
if [ -n "\$id" ]; then
    f="$HOME/.claude/projects/\$(sed 's#[^A-Za-z0-9-]#-#g' <<<"\$PWD")/\$id.jsonl"
    mkdir -p "\$(dirname "\$f")"
    [ -e "\$f" ] || echo '{"type":"user","uuid":"u0","timestamp":"2026-12-01T00:00:00.000Z","sessionId":"'"\$id"'","cwd":"'"\$PWD"'","message":{"role":"user","content":"start"}}' > "\$f"
fi
exec -a claude python3 "$TESTS/lib/fake-claude.py" "\$@"
EOF
cat > "$HOME/bin/pi" <<'EOF'
#!/bin/bash
case "$*" in *--list-models*)
    printf 'provider model context\nsail zai/GLM 1M\n'; exit ;;
esac
echo "${!#}" >> "$HOME/pi-entered"
printf '%s\n' hello pi box
exec sleep 600
EOF
chmod +x "$HOME/bin/claude" "$HOME/bin/pi"
export PATH="$HOME/bin:$PATH"
printf 'PATH=%q\n' "$PATH" > "$HOME/.orchestra/env"
git -C "$REPO" init -q -b main
git -C "$REPO" -c user.name=t -c user.email=t@t commit -q --allow-empty -m one

PASS=0; FAIL=0
ok() { PASS=$((PASS+1)); echo "  PASS: $1"; }
is() { # is <name> <got> <want>
    if [ "$2" = "$3" ]; then ok "$1"; else FAIL=$((FAIL+1)); echo "  FAIL: $1: got '$2', want '$3'"; fi
}
has() { # has <name> <text> <part>
    if grep -qF -- "$3" <<<"$2"; then ok "$1"; else FAIL=$((FAIL+1)); echo "  FAIL: $1: '$3' not in: $2"; fi
}
until_true() { # until_true <seconds> <command...>
    local end=$(($(date +%s) + $1)); shift
    until "$@"; do [ "$(date +%s)" -lt "$end" ] || return 1; sleep 0.3; done
}
soon() { # soon <name> <seconds> <command...>: it succeeds in that time
    local name="$1" secs="$2"; shift 2
    if until_true "$secs" "$@"; then ok "$name"; else FAIL=$((FAIL+1)); echo "  FAIL: $name: not in $secs s: $*"; fi
}
# api <method> <path> [body]: the answer, then its status on a line of its own.
api() {
    curl -s -m 40 -X "$1" -H "Authorization: Bearer $TOKEN" ${3:+-d "$3"} -w '\n%{http_code}' \
        "http://127.0.0.1:$PORT/api/v2/$2"
}
code() { tail -1 <<<"$1"; }
# json <text> <python expression over v>
json() { head -1 <<<"$1" | python3 -c "import json,sys; v=json.load(sys.stdin); r=$2; print(r if isinstance(r,str) else json.dumps(r))"; }
state() { json "$(api GET state)" "$1"; }
chat_is() { [ "$(state "[c['$2'] for c in v['chats'] if c['id']=='$1'][0]")" = "$3" ]; }
sql() { sqlite3 -cmd '.timeout 5000' "$DB" "$1"; }

# A push service, for "notifications" below.
mkdir "$HOME/push"
node "$TESTS/lib/fake-push.mjs" "$HOME/push" & PUSH=$!
until_true 10 [ -s "$HOME/push/port" ]
ORCHESTRA_PUSH_TEST_ORIGIN="http://127.0.0.1:$(cat "$HOME/push/port")"
export ORCHESTRA_PUSH_TEST_ORIGIN

PORT="${PORT:-$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')}"
serve() {
    "$BIN" serve "127.0.0.1:$PORT" >> "$HOME/serve.log" 2>&1 &
    SERVE=$!
    until_true 10 curl -sf -o /dev/null "http://127.0.0.1:$PORT/manifest.json"
}
serve

echo "--- models and projects ---"
R="$(api GET models)"
is "models: agents" "$(json "$R" "[g['backend'] for g in v['groups']]")" '["claude", "codex", "pi"]'
is "models: pi's" "$(json "$R" "v['groups'][2]['models'][0]['spec']")" "pi:sail/zai/GLM"
is "default model" "$(code "$(api PUT default-model '{"model":"claude:opus"}')")" 200
is "default model: seen at once" "$(state "v['default_model']")" "claude:opus"
is "unknown model" "$(code "$(api PUT default-model '{"model":"gpt:x"}')")" 400
is "project without a repo" "$(code "$(api POST projects '{"name":"bare"}')")" 200
has "task without a repo" "$(api POST tasks '{"project":"bare","text":"x"}')" "has no git repository"
is "project" "$(code "$(api POST projects '{"name":"web","repo":"~/repo"}')")" 200
is "project: repo" "$(state "[p['repo'] for p in v['projects'] if p['name']=='web'][0]")" "$REPO"
web_models() { state "[p['models'] for p in v['projects'] if p['name']=='web'][0]"; }
is "project's model" "$(code "$(api PUT projects/web/phases/plan/model '{"model":"claude:haiku"}')")" 200
is "project's model: in the state" "$(web_models)" '{"plan": "claude:haiku"}'
is "project's model: unknown" "$(code "$(api PUT projects/web/phases/plan/model '{"model":"gpt:x"}')")" 400
is "project's model: no such project" "$(code "$(api PUT projects/gone/phases/plan/model '{"model":"claude:haiku"}')")" 404
is "project's model: cleared" "$(code "$(api PUT projects/web/phases/plan/model '{"model":null}')")" 200
is "project's model: none in the state" "$(web_models)" '{}'

echo "--- a task, sent twice ---"
NEW='{"project":"web","text":"Fix the login","title":"Fix login","msg_id":"task-0001"}'
api POST tasks "$NEW" > "$HOME/first" & FIRST=$!
api POST tasks "$NEW" > "$HOME/second"
wait "$FIRST"
is "the same answer" "$(cat "$HOME/first")" "$(cat "$HOME/second")"
R="$(cat "$HOME/first")"
is "started" "$(code "$R")" 200
TASK="$(json "$R" "v['task_id']")"; CHAT="$(json "$R" "v['chat_id']")"
is "one task" "$(sql 'select count(*) from tasks')" 1
is "sent again later" "$(api POST tasks "$NEW")" "$R"
is "its title" "$(state "v['tasks'][0]['title']")" "Fix login"
NAME="$(state "v['chats'][0]['name']")"; CWD="$(state "v['chats'][0]['cwd']")"
soon "ready" 30 chat_is "$CHAT" status ready

echo "--- approve ---"
is "nothing to approve" "$(code "$(api POST "tasks/$TASK/approve" '{"gate":"plan"}')")" 409
mkdir -p "$HOME/.orchestra/tasks/$TASK"
printf '> status: ready; waiting_for: rohan; round: 1\n# Plan\n' > "$HOME/.orchestra/tasks/$TASK/plan.md"
sleep 1.1
is "needs Rohan" "$(state "v['tasks'][0]['needs_rohan']")" '{"doc": "plan", "gate": "plan"}'
has "document" "$(api GET "docs/$TASK/plan")" '"waiting_for":"rohan"'
is "the other gate" "$(code "$(api POST "tasks/$TASK/approve" '{"gate":"merge"}')")" 409
is "approve" "$(code "$(api POST "tasks/$TASK/approve" '{"gate":"plan"}')")" 200
entered() { grep -qxF -- "$1" "$HOME/fake-entered" 2>/dev/null; }
soon "the agent has it" 30 entered "Approved: go ahead with the plan."
as_orch() { CLAUDE_CODE_SESSION_ID="$CHAT" "$BIN" "$@" 2>&1 || true; }
has "other words do not approve" "$(as_orch task approve plan --task "$TASK" --said "Approved")" "only Rohan approves"
has "his words approve" "$(as_orch task approve plan --task "$TASK" --said "Approved: go ahead with the plan.")" "Recorded Rohan's approval for plan."
sleep 1.1
is "answered" "$(state "v['tasks'][0]['needs_rohan']")" null
is "message" "$(code "$(api POST "chats/$CHAT/messages" '{"text":"hi there","msg_id":"message-1"}')")" 200
soon "message arrived" 30 entered "hi there"

echo "--- the task's settings ---"
is "move" "$(json "$(api POST "tasks/$TASK/move" '{"phase":"implementation"}')" "v['message']")" "Moved to Implementation"
is "moved" "$(state "v['tasks'][0]['phase']")" implementation
is "mode" "$(json "$(api POST "tasks/$TASK/mode" '{"mode":"autopilot"}')" "v['message']")" "This task is now autopilot."
is "mode set" "$(state "v['tasks'][0]['mode']")" autopilot
is "task model" "$(code "$(api POST "tasks/$TASK/model" '{"model":"pi:sail/zai/GLM"}')")" 200
is "task model set" "$(state "v['tasks'][0]['model']")" "pi:sail/zai/GLM"
is "rename" "$(code "$(api POST "chats/$CHAT/rename" '{"title":"Login"}')")" 200
is "renamed" "$(state "v['tasks'][0]['title']")" Login

echo "--- stop, resume, switch ---"
is "stop" "$(code "$(api POST "chats/$CHAT/stop")")" 200
is "stopped" "$(state "v['chats'][0]['status']")" stopped
is "resume" "$(code "$(api POST "chats/$CHAT/resume")")" 200
soon "resumed" 30 chat_is "$CHAT" status ready
# Another process, such as an open board, has the switch lock.
mkdir -p "$HOME/.orchestra/locks"
exec 8> "$HOME/.orchestra/locks/switch-$CHAT.lock"; flock 8
is "switch while the board switches" "$(code "$(api POST "chats/$CHAT/model" '{"model":"claude:haiku"}')")" 409
exec 8>&-
is "switch an unknown chat" "$(code "$(api POST chats/no-such-chat/model '{"model":"claude:haiku"}')")" 404
is "no lock file for it" "$(ls "$HOME/.orchestra/locks" | grep -c no-such-chat)" 0
is "switch" "$(code "$(api POST "chats/$CHAT/model" '{"model":"claude:haiku"}')")" 200
soon "switched" 15 chat_is "$CHAT" model claude:haiku
soon "the switch is over" 40 chat_is "$CHAT" switching null
is "after the switch" "$(state "[v['chats'][0][k] for k in ('switching','model_label','title','switch_error')]")" '[null, "haiku", "Login", null]'
soon "ready on it" 30 chat_is "$CHAT" status ready
is "switch to pi" "$(code "$(api POST "chats/$CHAT/model" '{"model":"pi:sail/zai/GLM"}')")" 200
soon "on pi" 40 chat_is "$CHAT" backend pi

echo "--- a project's orchestrator ---"
TELL='{"project":"web","text":"what is open","msg_id":"lead-0001"}'
is "phase model" "$(code "$(api PUT phases/plan/model '{"model":"pi"}')")" 200
R="$(api POST lead "$TELL")"
is "started" "$(json "$R" "v['started']")" true
LEAD="$(json "$R" "v['chat_id']")"
is "sent again" "$(json "$(api POST lead "$TELL")" "v['chat_id']")" "$LEAD"
soon "told" 10 grep -q "what is open" "$HOME/pi-entered"
is "told once" "$(grep -c "what is open" "$HOME/pi-entered")" 1
is "its role" "$(state "[c['role'] for c in v['chats'] if c['id']=='$LEAD'][0]")" lead
is "project rename" "$(json "$(api PATCH projects/web '{"name":"site","mode":"autopilot"}')" "v['name']")" site
is "renamed project" "$(state "[[p['name'],p['mode'],p['lead']] for p in v['projects']][2]")" "[\"site\", \"autopilot\", \"$LEAD\"]"
has "forget" "$(api DELETE "chats/$LEAD")" "dropped the site orchestrator"
is "forgotten" "$(state "[p['lead'] for p in v['projects']][2]")" null

echo "--- delete ---"
has "a project with an open task" "$(api DELETE projects/site)" "open task"
touch "$CWD/unsaved"
R="$(api DELETE "tasks/$TASK")"
is "unsaved work: refused" "$(code "$R")" 409
has "unsaved work: named" "$R" "“Login”: 1 uncommitted file(s)"
is "unsaved work: kept" "$([ -e "$CWD/unsaved" ] && echo kept || echo gone)" kept
git -C "$CWD" add . && git -C "$CWD" -c user.name=t -c user.email=t@t commit -qm work
R="$(api DELETE "tasks/$TASK")"
is "a commit, no remote: refused" "$(code "$R")" 409
has "a commit, no remote: named" "$R" "1 commit(s) on no other branch"
is "forced" "$(json "$(api DELETE "tasks/$TASK?force=1")" "v['message']")" "Deleted “Login”"
is "its worktree" "$([ -e "$CWD" ] && echo there || echo gone)" gone
is "its tmux session" "$(tmux has-session -t "=$NAME" 2>/dev/null && echo there || echo gone)" gone
is "its state" "$([ -e "$HOME/.orchestra/sessions/$NAME" ] && echo there || echo gone)" gone
is "its rows" "$(sql "select (select count(*) from tasks) + (select count(*) from task_sessions) + (select count(*) from outbox where session_id='$CHAT')")" 0
is "off the page" "$(state "v['tasks']")" "[]"
is "sent once more after it" "$(code "$(api POST tasks "$NEW")")" 409
is "gone" "$(code "$(api DELETE "tasks/$TASK")")" 404
is "the project" "$(code "$(api DELETE projects/site)")" 200

echo "--- notifications ---"
stop() { kill "$1"; wait "$1" 2>/dev/null || true; }
# Restarts the watcher that the server started, to notify after <seconds>. The
# lease of the one before would hold the new one up for half a minute.
watch_with() {
    tmux respawn-pane -k -t "=orchestra-watch:" "ORCHESTRA_PUSH_GRACE=$1 exec '$BIN' watch 2>> '$HOME/watch.out'"
    sql "delete from watcher_lease"
}
pushes() { [ ! -e "$HOME/push/pushes" ] || wc -l < "$HOME/push/pushes" | tr -d ' '; }
pushed() { [ "$(pushes)" = "$1" ]; }
push() { json "$(sed -n "$1p" "$HOME/push/pushes")" "$2"; } # push <n> <python expression over v>
SUB="$(cat "$HOME/push/subscription.json")"
device() { echo '{"name":"Laptop","subscription":'"$1"'}'; }
AT="http://127.0.0.1:$PORT/api/v2/push"
for r in "GET $AT" "POST $AT/devices" "PUT $AT/devices/x" "DELETE $AT/devices/x" "POST $AT/devices/x/test"; do
    set -- $r
    is "$1 ${2#"$AT"}: not without the sign-in" "$(curl -s -o /dev/null -w '%{http_code}' -X "$1" "$2")" 401
    [ "$1" = GET ] || is "$1 ${2#"$AT"}: not from another page" "$(curl -s -o /dev/null -w '%{http_code}' -X "$1" \
        -H "Cookie: orchestra_token=$TOKEN" -H "Origin: http://evil.example" -d "$(device "$SUB")" "$2")" 403
done
is "an address that is no push service" "$(code "$(api POST push/devices "$(device "$(sed 's#http://[^/]*/#https://127.0.0.1/#' <<<"$SUB")")")")" 400
is "no device yet" "$(json "$(api GET push)" "v['devices']")" "[]"
is "the private key is private" "$(stat -c %a "$HOME/.orchestra/push/vapid.pk8" 2>/dev/null || stat -f %Lp "$HOME/.orchestra/push/vapid.pk8")" 600

is "a project" "$(code "$(api POST projects '{"name":"push","repo":"~/repo"}')")" 200
R="$(api POST tasks '{"project":"push","text":"secret-prompt","title":"Fix the clock","model":"claude:opus","msg_id":"task-0002"}')"
TASK="$(json "$R" "v['task_id']")"; CHAT="$(json "$R" "v['chat_id']")"
soon "its agent is ready" 30 chat_is "$CHAT" status ready
R="$(api POST push/devices "$(device "$SUB")")"
is "a device" "$(code "$R")" 200
DEVICE="$(json "$R" "v['id']")"
is "the same browser again" "$(json "$(api POST push/devices "$(device "$SUB")")" "v['id']")" "$DEVICE"
is "it is listed" "$(json "$(api GET push)" "[[d['name'], d['sent_at'], d['error']] for d in v['devices']]")" '[["Laptop", 0, ""]]'
is "a test" "$(code "$(api POST "push/devices/$DEVICE/test")")" 200
is "it arrives" "$(push 1 "[v['data'][k] for k in ('title', 'body')]")" '["Notifications work on this device", "This is a test."]'
is "signed with the key the page has" "$(push 1 "v['key']")" "$(json "$(api GET push)" "v['key']")"
is "its headers" "$(push 1 "[v['headers'][k] for k in ('ttl', 'urgency')]")" '["43200", "high"]'

PLAN="$HOME/.orchestra/tasks/$TASK/plan.md"
mkdir -p "${PLAN%/*}"
waits() { printf '> status: %s; round: %s\n# secret-plan\n' "$1" "$2" > "$PLAN"; }
watch_with 1
waits "ready; waiting_for: rohan" 1
soon "a plan that waits notifies" 40 pushed 2
is "what it says" "$(push 2 "[v['data'][k] for k in ('title', 'href', 'count')]")" "[\"Fix the clock\", \"#/chat/$CHAT\", 1]"
is "nothing of the texts" "$(grep -c secret- "$HOME/push/pushes" || true)" 0
stop "$SERVE"; serve; watch_with 1
sleep 7
is "not again after a restart" "$(pushes)" 2

# Answered while it still waits to be sent.
waits "done; waiting_for: none" 1
watch_with 8
noted() { [ "$(sql "select count(*) from push_items where $1")" = "$2" ]; }
soon "the answer is seen" 40 noted 'sent_at > 0 and gone_at = 0' 0
waits "ready; waiting_for: rohan" 2
soon "the next plan is seen" 40 noted 'sent_at = 0' 1
waits "done; waiting_for: none" 2
sleep 9
is "answered in time: nothing sent" "$(pushes)" 2

# A question, and a push service that does not answer: what comes next still
# gets to the other device soon. All tries of the first would take 95 s.
watch_with 1
soon "the question's watcher runs" 40 noted 'sent_at > 0 and gone_at = 0' 0
SLOW="$(sed 's#/push/[^"]*#/silent/x#' <<<"$SUB")"
SLOW_ID="$(json "$(api POST push/devices "$(device "$SLOW")")" "v['id']")"
has "an orchestrator asks" "$(as_orch project ask "secret-question")" "Rohan is asked"
soon "its question notifies" 40 pushed 3
is "what it says of the question" "$(push 3 "v['data']['body']")" "Has a question for you"
ASKED="$(push 3 "v['headers']['topic']")"
as_orch project ask --clear > /dev/null
waits "ready; waiting_for: rohan" 3
soon "the next thing does not wait for the slow one" 60 pushed 4
is "it is the plan" "$(push 4 "v['data']['body']")" "Approve the plan"
sleep 6
is "what is over is not tried again" "$(grep -cxF -- "$ASKED" "$HOME/push/silent")" 1
is "the slow one goes" "$(code "$(api DELETE "push/devices/$SLOW_ID")")" 200
waits "done; waiting_for: none" 3

# The browser gave the permission up.
echo 410 > "$HOME/push/status"
watch_with 1
waits "ready; waiting_for: rohan" 4
soon "the push service is asked" 40 pushed 5
gone() { [ "$(json "$(api GET push)" "v['devices']")" = "[]" ]; }
soon "an expired device leaves the list" 10 gone
is "it is told to renew" "$(json "$(api GET "push?id=$DEVICE")" "v['renew']")" true
rm "$HOME/push/status"
is "renewed" "$(code "$(api PUT "push/devices/$DEVICE" "$(device "$SUB")")")" 200
is "listed again" "$(json "$(api GET push)" "len(v['devices'])")" 1
is "removed" "$(code "$(api DELETE "push/devices/$DEVICE")")" 200
is "removed stays removed" "$(code "$(api PUT "push/devices/$DEVICE" "$(device "$SUB")")")" 404
is "every push could be read" "$(grep -c '"error"' "$HOME/push/pushes" || true)" 0
LOGS=("$HOME/serve.log" "$HOME/watch.out" "$HOME/.orchestra/logs/"*)
for secret in "$(json "$SUB" "v['endpoint'].split('/')[-1]")" "$(json "$SUB" "v['keys']['auth']")" "$(json "$SUB" "v['keys']['p256dh']")" "vapid t="; do
    is "not in a log" "$(cat "${LOGS[@]}" | grep -cF -- "$secret" || true)" 0
done
is "the private key is in no log" "$(cat "${LOGS[@]}" | python3 -c '
import base64, sys
key, logs = open(sys.argv[1], "rb").read(), sys.stdin.buffer.read()
forms = [key, key.hex().encode(), base64.b64encode(key), base64.urlsafe_b64encode(key).rstrip(b"=")]
print(any(f in logs for f in forms))' "$HOME/.orchestra/push/vapid.pk8")" False
is "the task goes" "$(code "$(api DELETE "tasks/$TASK?force=1")")" 200

echo "--- a turn that ended in an API error ---"
SAID="$HOME/.claude/projects/-tmp/id-f1.jsonl"
mkdir -p "$(dirname "$SAID")" "$HOME/.orchestra/sessions/f1"
echo '{"type":"assistant","uuid":"e1","isSidechain":false,"isApiErrorMessage":true,"message":{"role":"assistant","model":"<synthetic>","content":[{"type":"text","text":"API Error: 400 too long"}]}}' > "$SAID"
touch "$HOME/.orchestra/sessions/f1.ready"
echo '{"name":"f1","prompt":"p","worktree_path":"/tmp","created_at":1,"last_activity":1,"state":"Working","id":"id-f1","backend":"claude"}' > "$HOME/.orchestra/sessions/f1/state.json"
tmux new-session -d -s f1 "sleep 300"
# Its status and error: in the state, and in the chat itself.
in_state() { state "[[c['status'], c['error']] for c in v['chats'] if c['id']=='id-f1']"; }
in_chat() { json "$(api GET chats/id-f1)" "[[v['chat']['status'], v['chat']['error']]]"; }
both_are() { [ "$(in_state)" = "$1" ] && [ "$(in_chat)" = "$1" ]; }
soon "failing, with the error" 10 both_are '[["failing", "API Error: 400 too long"]]'
echo '{"type":"user","uuid":"u2","message":{"role":"user","content":"again"}}' >> "$SAID"
soon "a newer message: ready" 10 both_are '[["ready", null]]'
# Claude Code moves to a new id: the old transcript, which ends in the error,
# no longer counts.
mv "$SAID" "$SAID.fine"; head -1 "$SAID.fine" > "$SAID"
soon "failing again" 10 both_are '[["failing", "API Error: 400 too long"]]'
mkdir -p "$HOME/.claude/sessions"
echo '{"type":"user","uuid":"u3","message":{"role":"user","content":"again"}}' > "${SAID%/*}/id-f1-new.jsonl"
echo '{"pid":1,"sessionId":"id-f1-new","tmux":"f1:@1.%1","formerNames":[{"sessionId":"id-f1"}]}' > "$HOME/.claude/sessions/1.json"
is_ready() { [ "$(in_state)" = '[["ready", null]]' ]; }
soon "moved to a new id: ready, no chat opened" 10 is_ready
rm "$HOME/.claude/sessions/1.json"
tmux kill-session -t =f1
rm -r "$HOME/.orchestra/sessions/f1" "$HOME/.orchestra/sessions/f1.ready"

echo "--- twenty running sessions ---"
for i in $(seq 20); do
    mkdir -p "$HOME/.orchestra/sessions/s$i"
    touch "$HOME/.orchestra/sessions/s$i.ready"
    echo '{"name":"s'"$i"'","prompt":"p","worktree_path":"/tmp","created_at":1,"last_activity":1,"state":"Working","id":"id-s'"$i"'","backend":"claude"}' > "$HOME/.orchestra/sessions/s$i/state.json"
    tmux new-session -d -s "s$i" "sleep 300"
done
sleep 1.1
SECS="$(curl -s -o "$HOME/state.json" -w '%{time_total}' -H "Authorization: Bearer $TOKEN" "http://127.0.0.1:$PORT/api/v2/state")"
is "all are there" "$(python3 -c "import json; print(sum(c['status']=='ready' for c in json.load(open('$HOME/state.json'))['chats']))")" 20
is "state in $SECS s" "$(python3 -c "print($SECS < 1)")" True

echo "--- while another process writes ---"
sqlite3 -cmd '.timeout 5000' "$DB" 'begin immediate;' ".shell touch $HOME/locked; sleep 4" 'rollback;' &
until_true 5 [ -e "$HOME/locked" ]
sleep 1.1
SECS="$(curl -s -o "$HOME/state.json" -w '%{time_total}' -H "Authorization: Bearer $TOKEN" "http://127.0.0.1:$PORT/api/v2/state")"
is "state in $SECS s" "$(python3 -c "print($SECS < 1)")" True
is "state was read" "$(grep -c "state not read" "$HOME/serve.log" || true)" 0
wait $!

echo "$PASS passed, $FAIL failed"
[ "$FAIL" = 0 ] || { echo "--- serve.log"; tail -20 "$HOME/serve.log"; exit 1; }
