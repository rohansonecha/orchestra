#!/bin/bash
# tests/delivery.sh — a message to an agent arrives exactly once, or orchestra
# says why not. Runs the real binary against a fake Claude Code
# (tests/lib/fake-claude.py) on a private tmux socket and a temp HOME.
# Takes about 8 minutes, most of it waiting for the idle suspender.
#   bash tests/delivery.sh            every part
#   bash tests/delivery.sh send phone only these (send, phone, notices, suspend)
set -euo pipefail
TESTS="$(cd "$(dirname "$0")" && pwd)"
BIN="${BIN:-$TESTS/../tui/target/debug/orchestra}"
BIN="$(realpath "$BIN")"
source "$TESTS/lib/tmux-isolation.sh"
SERVE=""
cleanup() { [ -z "$SERVE" ] || kill "$SERVE" 2>/dev/null || true; orch_test_cleanup; }
trap cleanup EXIT
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
# tmux replaces box characters with `_` outside a UTF-8 locale.
export LC_ALL=C.UTF-8
# This shell may itself be an agent's: the fake session must not be taken for it.
unset CLAUDE_CODE_SESSION_ID
# No classifier outside this machine.
unset SUBQ_API_KEY

ID=aaaaaaaa-1111-2222-3333-444444444444
WORK="$HOME/proj"
STATE="$HOME/.orchestra/sessions/fake/state.json"
TRANSCRIPT="$HOME/.claude/projects/$(sed 's#[^A-Za-z0-9-]#-#g' <<<"$WORK")/$ID.jsonl"
DB="$HOME/.orchestra/orchestra.db"
LOG="$HOME/.orchestra/logs/suspend.log"
mkdir -p "$WORK" "$HOME/bin" "$(dirname "$STATE")" "$(dirname "$TRANSCRIPT")"
cat > "$HOME/bin/claude" <<EOF
#!/bin/bash
exec -a claude python3 "$TESTS/lib/fake-claude.py" "\$@"
EOF
# A new project orchestrator runs pi, with its first message as last argument.
cat > "$HOME/bin/pi" <<'EOF'
#!/bin/bash
echo "${!#}" >> "$HOME/fake-entered"
printf '%s\n' hello pi box
exec sleep 600
EOF
chmod +x "$HOME/bin/claude" "$HOME/bin/pi"
export PATH="$HOME/bin:$PATH"
printf 'PATH=%q\n' "$PATH" > "$HOME/.orchestra/env"

PASS=0; FAIL=0
check() { # check <name> <got> <want>
    if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "  PASS: $1"
    else FAIL=$((FAIL+1)); echo "  FAIL: $1: got '$2', want '$3'"; screen; fi
}
screen() { tmux capture-pane -p -t =fake: 2>/dev/null | grep -v '^\s*$' | tail -12 || true; }
has() { grep -qF -- "$1" <<<"$2" && echo yes || echo "no: $2"; }
count() { grep -cF -- "$1" "$2" 2>/dev/null || true; }
until_true() { # until_true <seconds> <command...>
    local end=$(($(date +%s) + $1)); shift
    until "$@"; do [ "$(date +%s)" -lt "$end" ] || return 1; sleep 0.5; done
}
outbox() { sqlite3 -cmd '.timeout 5000' "$DB" "$1"; }
outbox_is() { [ "$(outbox "select count(*) from outbox where $1")" = "$2" ]; }
suspends() { [ "$(count session=fake "$LOG")" -ge "$1" ]; }
arrived() { [ "$(count "$1" "$TRANSCRIPT")" -ge 1 ]; }

stop_fake() {
    tmux kill-session -t =fake 2>/dev/null || true
    rm -f "$HOME/.orchestra/sessions/fake.ready"
}
# A stopped session with an old transcript; the fake starts in mode $1.
reset() {
    stop_fake
    echo "$1" > "$HOME/fake-mode"
    rm -f "$HOME/menu-answered" "$HOME/fake-entered"
    cat > "$STATE" <<EOF
{"name":"fake","prompt":"old","worktree_path":"$WORK","created_at":1,"last_activity":1,"state":"Completed","id":"$ID","external_id":"$ID","backend":"claude"}
EOF
    cat > "$TRANSCRIPT" <<EOF
{"type":"user","uuid":"u0","timestamp":"2026-12-01T00:00:00.000Z","sessionId":"$ID","cwd":"$WORK","message":{"role":"user","content":"old"}}
EOF
    touch -d 2026-12-01 "$TRANSCRIPT"
}
send() { RC=0; OUT="$("$BIN" resume fake "$1" 2>&1)" || RC=$?; }

PORT=""
stop_serve() { kill "$SERVE"; wait "$SERVE" 2>/dev/null || true; SERVE=""; }
start_serve() {
    [ -z "$SERVE" ] || return 0
    PORT="$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')"
    "$BIN" serve "127.0.0.1:$PORT" > "$HOME/serve.log" 2>&1 &
    SERVE=$!
    until_true 10 curl -sf -o /dev/null "http://127.0.0.1:$PORT/manifest.json"
}
post() { curl -s -m 20 -X POST -d "$2" "http://127.0.0.1:$PORT/api/$1"; }
reply() { post "tasks/$ID/reply" "{\"text\":\"$1\",\"msg_id\":\"$2\"}"; }
messages() { curl -s -m 20 "http://127.0.0.1:$PORT/api/tasks/$ID/messages"; }

test_send() {
    echo "--- orchestra resume <session> <text> ---"
    local mode
    for mode in box late busy slow-enter; do
        reset "$mode"; send "hello $mode; it's me;"
        check "$mode: exit 0" "$RC $OUT" "0 Resumed fake."
        check "$mode: in the transcript once" "$(count "hello $mode; it's me;" "$TRANSCRIPT")" 1
    done

    send "a second one"
    check "running: exit 0" "$RC $OUT" "0 fake is already running."
    check "running: in the transcript once" "$(count "a second one" "$TRANSCRIPT")" 1
    # Scrolled up, tmux takes typed letters as copy-mode keys. A newer session
    # must not get the keys that leave the mode.
    tmux new-session -d -s newer "sleep 60"
    tmux copy-mode -t =fake:
    send "while scrolled up"
    check "scrolled up: exit 0" "$RC $OUT" "0 fake is already running."
    check "scrolled up: in the transcript once" "$(count "\"while scrolled up\"" "$TRANSCRIPT")" 1
    tmux kill-session -t =newer
    tmux copy-mode -t =fake:
    tmux choose-tree -t =fake:
    check "two modes: both on" "$(tmux display-message -p -t =fake: '#{pane_in_mode}')" 2
    send "while in two modes"
    check "two modes: exit 0" "$RC $OUT" "0 fake is already running."
    check "two modes: in the transcript once" "$(count "\"while in two modes\"" "$TRANSCRIPT")" 1

    reset summary; send "after the summary"
    check "summary: exit 0" "$RC $OUT" "0 Resumed fake."
    check "summary: accepted once, then the text" \
        "$(tail -n +2 "$TRANSCRIPT" | grep -o 'compact_boundary\|after the summary' | paste -sd' ')" \
        "compact_boundary after the summary"

    for mode in summary-moved menu; do
        reset "$mode"; send "not an answer"
        check "$mode: exit 1" "$RC" 1
        check "$mode: says why" "$(has "is asking a question" "$OUT")" yes
        check "$mode: menu left alone" \
            "$(count compact_boundary "$TRANSCRIPT") $([ -e "$HOME/menu-answered" ] && echo answered || echo open)" "0 open"
        check "$mode: text nowhere" \
            "$(count "not an answer" "$TRANSCRIPT")$(tmux capture-pane -p -t =fake: | grep -c "not an answer" || true)" 00
    done

    reset drop; send "dropped text"
    check "drop: exit 1" "$RC" 1
    check "drop: says why" "$(has "not in its conversation" "$OUT")" yes
    check "drop: typed once" "$(count "dropped text" "$HOME/fake-entered")" 1

    reset panel; "$BIN" resume fake > /dev/null
    sleep 2
    local start=$(date +%s%N)
    send "/cost"
    check "panel: a command counts as sent" "$RC $OUT" "0 fake is already running."
    check "panel: within 5 s" "$([ $((($(date +%s%N) - start) / 1000000)) -lt 5000 ] && echo yes)" yes
    reset panel; send "a normal message"
    check "panel: a message does not: exit 1" "$RC" 1
    check "panel: says why" "$(has "not in its conversation" "$OUT")" yes
}

test_phone() {
    echo "--- phone replies ---"
    reset drop; start_serve
    check "reply: answered at once" "$(reply "from the phone" phone-msg-1)" '{"ok":true,"id":"phone-msg-1"}'
    until_true 60 outbox_is "id='phone-msg-1' and state='failed'" 1 || tail "$HOME/.orchestra/logs/watch.log" "$HOME/serve.log" || true
    check "reply: failed row" "$(outbox "select state, kind from outbox")" "failed|reply"
    local m; m="$(messages)"
    check "messages: text and reason" \
        "$(has '"state":"failed"' "$m") $(has "not in its conversation" "$m")" "yes yes"
    stop_fake; echo box > "$HOME/fake-mode"
    check "resend: taken" "$(post outbox/phone-msg-1/resend '{}')" '{"ok":true}'
    check "resend: not twice" "$(has error "$(post outbox/phone-msg-1/resend '{}')")" yes
    until_true 60 outbox_is "1=1" 0 || true
    check "resend: row gone" "$(outbox "select count(*) from outbox")" 0
    check "resend: in the transcript once" "$(count "from the phone" "$TRANSCRIPT")" 1

    reply "only one copy" phone-msg-2 > /dev/null
    reply "only one copy" phone-msg-2 > /dev/null
    until_true 60 outbox_is "1=1" 0 || true
    reply "only one copy" phone-msg-2 > /dev/null
    sleep 5
    check "same msg_id: one copy" "$(count "only one copy" "$TRANSCRIPT")" 1
    stop_serve; start_serve
    check "same msg_id after a restart: accepted" "$(has '"ok":true' "$(reply "only one copy" phone-msg-2)")" yes
    sleep 5
    check "same msg_id after a restart: one copy" "$(count "only one copy" "$TRANSCRIPT")" 1

    echo box > "$HOME/fake-mode"; rm -f "$HOME/fake-entered"
    local first='{"text":"start the project","project":"default","msg_id":"phone-msg-4"}'
    post lead "$first" > "$HOME/first.json" &
    local posting=$!
    until_true 60 outbox_is "id='phone-msg-4'" 1 || true
    check "first message, sent again while it starts the orchestrator: accepted" \
        "$(has '"ok":true' "$(post lead "$first")")" yes
    wait "$posting"
    check "first message: started the orchestrator" "$(has '"started":true' "$(cat "$HOME/first.json")")" yes
    check "first message, sent again after it: accepted" "$(has '"ok":true' "$(post lead "$first")")" yes
    sleep 5
    check "first message: one copy" "$(count "start the project" "$HOME/fake-entered")" 1
    check "first message: no row left" "$(outbox "select count(*) from outbox")" 0
    local lead; lead="$(outbox "select session_id from project_leads")"
    outbox "delete from project_leads;"
    for s in $(tmux list-sessions -F '#{session_name}' | grep -v '^orchestra-watch$\|^fake$'); do tmux kill-session -t "=$s"; done
    grep -l "$lead" "$HOME"/.orchestra/sessions/*/state.json | while read -r f; do rm -r "$(dirname "$f")"; done
}

test_notices() {
    echo "--- notices ---"
    reset box
    "$BIN" task list > /dev/null
    outbox "insert into tasks (id, project, kind, phase, created_at, updated_at) values ('$ID', 'default', 'feature', 'plan', 1, 1);
            insert into task_sessions (session_id, task_id, role, created_at) values ('$ID', '$ID', 'orchestrator', 1);"
    check "stopped task orchestrator: held" \
        "$(has "Held for the orchestrator" "$("$BIN" task move implementation --task "$ID" 2>&1)")" yes
    check "holding a notice starts the watcher" \
        "$(until_true 5 tmux has-session -t =orchestra-watch 2>/dev/null && echo yes)" yes
    sleep 8
    check "it is not started for a notice" "$(tmux has-session -t =fake 2>/dev/null && echo yes || echo no)" no
    "$BIN" resume fake > /dev/null
    until_true 60 outbox_is "1=1" 0 || true
    sleep 3
    check "running again: told once" "$(count "Rohan moved this task" "$TRANSCRIPT")" 1
    check "row gone" "$(outbox "select count(*) from outbox")" 0

    reset box
    outbox "delete from task_sessions;
            insert into project_leads (project, session_id, repo, created_at) values ('default', '$ID', '$WORK', 1);
            insert into outbox (id, session_id, kind, text, state, created_at) values ('lead-notice', '$ID', 'notice', 'news for the lead', 'held', $(date +%s));"
    until_true 60 outbox_is "1=1" 0 || true
    sleep 3
    check "stopped project orchestrator: started and told once" "$(count "news for the lead" "$TRANSCRIPT")" 1

    # It runs, but is on a question.
    tmux kill-session -t =orchestra-watch 2>/dev/null || true
    reset menu; "$BIN" resume fake > /dev/null
    sleep 2
    check "project orchestrator on a question: says so" \
        "$(has "Held for the default orchestrator: it is asking a question" "$("$BIN" task move done --task "$ID" 2>&1)")" yes
    check "project orchestrator on a question: held" "$(outbox "select state, kind from outbox")" "held|notice"
    outbox "delete from outbox; delete from project_leads;"
    tmux kill-session -t =orchestra-watch 2>/dev/null || true
}

# Two windows and the phone: a window whose idle clock is old must not stop a
# session that the phone resumed just now.
test_suspend() {
    echo "--- idle suspend ---"
    reset box; start_serve
    rm -f "$LOG"
    echo '{"suspend_after_minutes":1}' > "$HOME/.orchestra/config.json"
    "$BIN" resume fake > /dev/null
    local i
    for i in 1 2; do
        tmux new-session -d -s "tui$i" -x 160 -y 45 "$BIN; sleep 999"
        sleep 5
    done
    until_true 120 test -s "$LOG" || true
    check "idle: suspended once" "$(count session=fake "$LOG")" 1
    # Slow to load: with a fast agent the old clock does not matter.
    echo "late 12" > "$HOME/fake-mode"
    sleep 80
    reply "after the suspend" phone-msg-3 > /dev/null
    until_true 60 arrived "after the suspend" || true
    sleep 20
    check "resumed by the phone: told once" "$(count "after the suspend" "$TRANSCRIPT")" 1
    check "resumed by the phone: not suspended again" "$(count session=fake "$LOG")" 1
    until_true 100 suspends 2 || true
    check "left alone: suspended again" "$(count session=fake "$LOG")" 2
    for i in 1 2; do tmux kill-session -t "=tui$i"; done
    rm "$HOME/.orchestra/config.json"
}

[ $# -gt 0 ] || set -- send phone notices suspend
for part in "$@"; do "test_$part"; done
echo "delivery: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
