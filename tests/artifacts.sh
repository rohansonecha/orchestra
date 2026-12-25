#!/bin/bash
# tests/artifacts.sh — `orchestra artifact`, its links and its cleanup against a
# stand-in for Sail (lib/fake-sail.py) that runs the real gate. Uses a temporary
# HOME and a private tmux socket; starts no agent.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
source "$HERE/lib/tmux-isolation.sh"
STUB=""; SERVE=""
trap '[ -z "$STUB$SERVE" ] || kill $STUB $SERVE 2>/dev/null || true; orch_test_cleanup' EXIT
BIN="${BIN:-$HERE/../tui/target/debug/orchestra}"
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
unset CLAUDE_CODE_SESSION_ID

KEY=test-key-1234567890
O="$HOME/.orchestra"; S="$HOME/sail"; DB="$O/orchestra.db"
mkdir -p "$O/sessions" "$S"
echo "SAIL_API_KEY=$KEY" > "$O/env"
python3 "$HERE/lib/fake-sail.py" "$S" "$KEY" & STUB=$!
for _ in $(seq 100); do [ -s "$S/port" ] && break; sleep 0.1; done
export ORCHESTRA_SAIL_API="http://127.0.0.1:$(cat "$S/port")" SAILBOX_ID=sb_stale
# This box's id is what Sail wrote, not what the environment says.
export ORCHESTRA_SAIL_IDENTITY="$HOME/identity.env"; echo "SAILBOX_ID=sb_self" > "$ORCHESTRA_SAIL_IDENTITY"
unset GH_CONFIG_DIR XDG_CONFIG_HOME CODEX_HOME
fake() { curl -s "$ORCHESTRA_SAIL_API/test/$1"; }

PASS=0; FAIL=0; OUT=""; RC=0
check() { if grep -qF -- "$3" <<<"$2"; then PASS=$((PASS+1)); echo "  PASS: $1"; else FAIL=$((FAIL+1)); echo "  FAIL: $1 (want '$3')"; head -20 <<<"$2"; fi; }
hasnt() { if grep -qF -- "$3" <<<"$2"; then FAIL=$((FAIL+1)); echo "  FAIL: $1 (has '$3')"; else PASS=$((PASS+1)); echo "  PASS: $1"; fi; }
same() { if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "  PASS: $1"; else FAIL=$((FAIL+1)); echo "  FAIL: $1 (got '$2', want '$3')"; fi; }
sql() { sqlite3 -cmd '.timeout 5000' "$DB" "$1"; }
as() { local id="$1"; shift; RC=0; OUT="$(CLAUDE_CODE_SESSION_ID="$id" "$BIN" artifact "$@" 2>&1)" || RC=$?; }
session() { mkdir -p "$O/sessions/$1"; echo "{\"name\":\"$1\",\"prompt\":\"p\",\"worktree_path\":\"/tmp\",\"created_at\":1,\"last_activity\":1,\"state\":\"Completed\",\"id\":\"$1-id\",\"backend\":\"$2\"}" > "$O/sessions/$1/state.json"; }
task() { sql "insert into tasks (id, project, kind, phase, created_at, updated_at) values ('$1', 'default', 'feature', 'implementation', 1, 1); insert into task_sessions values ('$2-id', '$1', 'orchestrator', 1);"; }
id_in() { grep -o '/a/[0-9a-f]*' <<<"$OUT" | head -1 | cut -c4-; }
field() { sql "select $2 from artifacts where id = '$1'"; }
until_is() { local i; for i in $(seq 150); do [ "$(eval "$2")" = "$3" ] && break; sleep 0.2; done; same "$1" "$(eval "$2")" "$3"; }

"$BIN" version >/dev/null; "$BIN" task list >/dev/null
session one claude; session two codex; session three pi; session boss claude
task t1 one; task t2 two
sql "insert into project_leads values ('default', 'boss-id', '/tmp', 1)"
# Boxes the cleanup finds in Sail's list, before the first artifact is there.
"$BIN" artifact list >/dev/null
hasnt "without artifacts nothing asks Sail" "$(cat "$S/requests" 2>/dev/null || true)" "sailboxes"

W="$HOME/work"; mkdir -p "$W/site/js" "$W/app"
echo '<title>Sales &amp; more</title><h1>v1</h1>' > "$W/page.html"
echo '<script src="/js/a.js"></script>' > "$W/site/index.html"; echo 'let a = 1' > "$W/site/js/a.js"
cat > "$W/app/app.py" <<'PY'
import http.server, os
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200); self.end_headers(); self.wfile.write(b"from the app")
print("app says hello")
http.server.HTTPServer(("127.0.0.1", int(os.environ["PORT"])), H).serve_forever()
PY

echo "--- publish ---"
as one-id publish "$W/page.html"
same "a page is published" "$RC" 0
check "the link has the page's title" "$OUT" "[Sales & more](http"
PAGE=$(id_in)
MACHINE=$(cut -d' ' -f1 "$O/machine-id")
check "the Sailbox is named after the machine and the artifact" "$(fake list)" "$MACHINE-artifact-$PAGE running"
MADE=$(head -1 "$S/created")
check "small" "$MADE" '"vcpu_count": 1'
check "private" "$MADE" '"visibility": "private"'
check "ended by Sail after 14 idle days" "$MADE" '"terminate_after_idle_seconds": 1209600'
hasnt "the key is not in curl's arguments" "$(cat "$S/curl-args")" "$KEY"
check "curl's arguments were recorded" "$(cat "$S/curl-args")" "curl -q"
SECRET=$(field "$PAGE" secret); URL=$(field "$PAGE" url)
same "the secret has 256 bits" "${#SECRET}" 64
hasnt "the secret is not printed" "$OUT" "$SECRET"
check "the page is served with the secret" "$(curl -s "$URL/~$SECRET/")" "<h1>v1</h1>"
same "and refused without" "$(curl -s -o /dev/null -w '%{http_code}' "$URL/")" 403
same "the bundle with the secret is removed" "$(ls "$O/artifacts/$PAGE")" "$(printf 'files\ngate.py')"

as two-id publish "$W/site" --title "My site"; SITE=$(id_in)
check "a folder is published (codex session)" "$OUT" "[My site]("
check "absolute paths work with the cookie" "$(curl -s -H "Cookie: __Host-artifact=$(field "$SITE" secret)" "$(field "$SITE" url)/js/a.js")" "let a = 1"
as three-id publish "$W/app" --app "python3 app.py"; APP=$(id_in)
check "an app is published (pi session, no task)" "$OUT" "[app]("
check "the app answers" "$(curl -s "$(field "$APP" url)/~$(field "$APP" secret)/")" "from the app"
as three-id logs "$APP"
check "logs" "$OUT" "app says hello"
as boss-id publish "$W/page.html" --title "Of the lead"; LEAD=$(id_in)
same "a project orchestrator owns what it publishes" "$(field "$LEAD" is_lead)" 1

echo "--- refused ---"
as "" publish "$W/page.html"; check "outside a session" "$OUT" "inside an orchestra session"
as one-id publish "$W/app"; check "a folder without index.html" "$OUT" "has no index.html"
mkdir "$W/bad"; echo x > "$W/bad/index.html"; echo "A=1" > "$W/bad/.env"
as one-id publish "$W/bad"; check "a secret file" "$OUT" ".env looks like a secret"
rm "$W/bad/.env"; echo "key = '$KEY'" > "$W/bad/x.js"
as one-id publish "$W/bad"; check "a key in a file" "$OUT" "x.js holds the value of SAIL_API_KEY"
hasnt "the key is not printed" "$OUT" "$KEY"
mkdir -p "$HOME/.claude" "$HOME/.codex" "$HOME/.config/gh"
WEB=$("$BIN" web token) # makes ~/.orchestra/web-token
echo '{"claudeAiOauth":{"accessToken":"claude-0123456789"}}' > "$HOME/.claude/.credentials.json"
echo '{"tokens":{"access_token":"codex-0123456789"}}' > "$HOME/.codex/auth.json"
printf 'github.com:\n    oauth_token: gho_0123456789\n' > "$HOME/.config/gh/hosts.yml"
for t in "$WEB=~/.orchestra/web-token" "claude-0123456789=Claude Code's sign-in" "codex-0123456789=Codex's sign-in" "gho_0123456789=gh's sign-in"; do
    echo "a ${t%%=*} b" > "$W/bad/x.js"
    as one-id publish "$W/bad"; check "the value of ${t#*=}" "$OUT" "x.js holds the value of ${t#*=}"
    hasnt "which is not printed" "$OUT" "${t%%=*}"
done
as two-id publish "$W/page.html" --update "$PAGE"; check "another task's artifact" "$OUT" "belongs to another task"
as two-id delete "$PAGE"; check "nor deleted" "$OUT" "belongs to another task"
same "no row for what was refused" "$(sql 'select count(*) from artifacts')" 4
same "no files either" "$(ls "$O/artifacts" | wc -l)" 4

echo "--- update ---"
echo '<h1>v2</h1>' > "$W/page.html"
as one-id publish "$W/page.html" --update "$PAGE"
check "version 2" "$OUT" "Published version 2"
check "same link" "$OUT" "/a/$PAGE"
same "same address" "$(field "$PAGE" url)" "$URL"
check "new content" "$(curl -s "$URL/~$SECRET/")" "v2"
as three-id publish "$W/app" --update "$APP" --app "echo it broke; exit 3"
check "a broken app is reported" "$OUT" "ended with code 3"
check "with its log" "$OUT" "it broke"
same "status error" "$(field "$APP" status)" error
as three-id publish "$W/app" --update "$APP" --app "python3 app.py"
same "and can be repaired" "$(field "$APP" status)" live

echo "--- links ---"
PORT=$(python3 -c "import socket; s = socket.socket(); s.bind(('127.0.0.1', 0)); print(s.getsockname()[1])")
"$BIN" serve "127.0.0.1:$PORT" >/dev/null 2>&1 & SERVE=$!
for _ in $(seq 50); do curl -s -o /dev/null http://127.0.0.1:$PORT/ && break; sleep 0.1; done
# The link leads to the artifact's secret, so it is for who is signed in.
AUTH="Authorization: Bearer $("$BIN" web token)"
visit() { curl -s -H "$AUTH" -o "$HOME/body" -w '%{http_code} %{redirect_url}' "http://127.0.0.1:$PORT/a/$1"; }
same "the link leads to the page" "$(visit "$PAGE")" "302 $URL/~$SECRET/"
BOX=$(field "$PAGE" box_id); fake "end?id=$BOX" >/dev/null
check "a Sailbox that Sail ended is started again" "$(visit "$PAGE")" "302 http"
hasnt "on a new Sailbox" "$(field "$PAGE" box_id)" "$BOX"
check "with the kept files" "$(curl -sL -H "$AUTH" "http://127.0.0.1:$PORT/a/$PAGE")" "v2"
same "not signed in" "$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$PORT/a/$PAGE")" 401
same "no such artifact" "$(visit nothing)" "410 "
check "says so" "$(cat "$HOME/body")" "This artifact has ended"

echo "--- cleanup ---"
until_is "the watcher runs" "sql 'select count(*) from watcher_lease'" 1
as one-id publish "$W/page.html" --title "To delete"; DEL=$(id_in); BOX=$(field "$DEL" box_id)
as one-id delete "$DEL"
check "deleted with its Sailbox" "$OUT" "its Sailbox has ended"
check "ended at Sail" "$(fake list)" "$BOX $MACHINE-artifact-$DEL terminated"
same "its files are gone" "$(ls "$O/artifacts" | grep -c "$DEL" || true)" 0
sql "update tasks set phase = 'done' where id = 't1'; delete from tasks where id = 't2'"
until_is "ended when its task is done" "field $PAGE status" ended
until_is "ended when its task is deleted" "field $SITE status" ended
rm -r "$O/sessions/three"
until_is "ended when its session is deleted" "field $APP status" ended
same "an orchestrator's stays" "$(field "$LEAD" status)" live
sql "update project_leads set session_id = ''"
until_is "ended when its orchestrator is forgotten" "field $LEAD status" ended
until_is "no Sailbox of ours is left" "fake list | grep -c running" 0
same "an ended link" "$(visit "$PAGE")" "410 "
as one-id publish "$W/page.html"; check "nothing is published for a done task" "$OUT" "this task is done"

echo "--- leftovers in Sail's list ---"
fake "add?id=sb_old&name=$MACHINE-artifact-unknown&age=5000" >/dev/null
fake "add?id=sb_young&name=$MACHINE-artifact-young" >/dev/null
fake "add?id=sb_other&name=other-artifact-x&age=5000" >/dev/null
fake "add?id=sb_app&name=$MACHINE-artifact-x&age=5000&app=app_2" >/dev/null
fake "add?id=sb_self&name=$MACHINE-artifact-self&age=5000" >/dev/null
# A new watcher asks for the list at once.
tmux kill-session -t =orchestra-watch; sql "delete from watcher_lease"; "$BIN" task list >/dev/null
until_is "an old unknown one is ended" "fake list | grep -c 'sb_old .* terminated'" 1
same "all others stay" "$(fake list | grep running | cut -d' ' -f1 | xargs)" "sb_young sb_other sb_app sb_self"

echo "--- a copy of ~/.orchestra on this box ---"
mkdir "$HOME/copy"; cp -a "$O" "$HOME/copy/"; CO="$HOME/copy/.orchestra"
# Of the original, one the copy has a row of and one it does not know.
fake "add?id=sb_shared&name=$MACHINE-artifact-$SITE&age=5000" >/dev/null
fake "add?id=sb_later&name=$MACHINE-artifact-later&age=5000" >/dev/null
sqlite3 -cmd '.timeout 5000' "$CO/orchestra.db" "delete from watcher_lease; update artifacts set status = 'live', task_id = null, session_id = 'one-id', box_id = 'sb_shared' where id = '$SITE'"
# The original's watcher rests, or it would end sb_later as its own leftover.
tmux kill-session -t =orchestra-watch
asked() { grep -c 'GET /sailboxes?' "$S/requests" || true; }; N=$(asked)
OUT="$(HOME="$HOME/copy" ORCHESTRA_WATCH_NAME=copy-watch CLAUDE_CODE_SESSION_ID=one-id "$BIN" artifact delete "$SITE" 2>&1)" || true
check "deleting in the copy says the Sailbox was left" "$OUT" "was left running"
until_is "the copy's watcher asked for the list" "[ \$(asked) -gt $N ] && echo yes" yes
sleep 2 # what it does with the list
check "the shared Sailbox runs on" "$(fake list)" "sb_shared $MACHINE-artifact-$SITE running"
check "so does the one it does not know" "$(fake list)" "sb_later $MACHINE-artifact-later running"
hasnt "the copy has a prefix of its own" "$(cat "$CO/machine-id")" "$MACHINE"
tmux kill-session -t =copy-watch; fake "end?id=sb_shared" >/dev/null; fake "end?id=sb_later" >/dev/null
sql "delete from watcher_lease"; "$BIN" task list >/dev/null

echo "--- a copy of this box ---"
# The watcher that already runs goes on in the copy, with its old environment.
echo "SAILBOX_ID=sb_copy" > "$ORCHESTRA_SAIL_IDENTITY"
sql "update artifacts set box_id = 'sb_young' where id = '$PAGE'"
until_is "the watcher looked at the original's Sailbox" "field $PAGE box_id" ""
check "and left it alone" "$(fake list)" "sb_young $MACHINE-artifact-young running"
hasnt "the copy has a prefix of its own" "$(cat "$O/machine-id")" "$MACHINE"

echo; echo "$PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
