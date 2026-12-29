#!/bin/bash
# tests/delivery.sh — a message to an agent arrives exactly once, or orchestra
# says why not. Runs the real binary against a fake Claude Code
# (tests/lib/fake-claude.py) on a private tmux socket and a temp HOME.
# Takes about 10 minutes; tests/e2e.sh runs the parts at the same time, in
# about 2.
#   bash tests/delivery.sh            every part
#   bash tests/delivery.sh send phone only these (send, refused, unconfirmed,
#                                     phone, images, first, board, notices,
#                                     rebuilt, marks, suspend, broken, stall,
#                                     stop, queued, local, shell_mode, switched,
#                                     switched_held, switched_twice, memory)
#   bash tests/delivery.sh --list     the names of the parts
set -euo pipefail
# Every part; each can run alone, and at the same time as the others.
PARTS="send refused unconfirmed phone images first board notices rebuilt marks suspend broken stall stop queued local shell_mode switched switched_held switched_twice memory"
[ "${1:-}" != --list ] || { echo "$PARTS"; exit 0; }
TESTS="$(cd "$(dirname "$0")" && pwd)"
BIN="${BIN:-$TESTS/../tui/target/debug/orchestra}"
BIN="$(realpath "$BIN")"
source "$TESTS/lib/tmux-isolation.sh"
SERVE=""
FROZEN=""
cleanup() { thaw; [ -z "$SERVE" ] || kill "$SERVE" 2>/dev/null || true; orch_test_cleanup; }
# Stop process $1 for $2 seconds; also a part that fails lets it go on.
freeze() { stop_pid "$1"; sleep "$2"; thaw; }
stop_pid() { kill -STOP "$1"; FROZEN="$1"; }
thaw() { [ -z "$FROZEN" ] || kill -CONT "$FROZEN" 2>/dev/null || true; FROZEN=""; }
trap cleanup EXIT
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
# tmux replaces box characters with `_` outside a UTF-8 locale.
export LC_ALL=C.UTF-8
# This shell may itself be an agent's: the fake session must not be taken for it.
unset CLAUDE_CODE_SESSION_ID
# No classifier outside this machine.
unset SUBQ_API_KEY
# The fake Codex keeps its files in the test's HOME.
unset CODEX_HOME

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
# A new project orchestrator runs pi, with its first message as last argument;
# a session that was switched to pi continues its conversation.
cat > "$HOME/bin/pi" <<EOF
#!/bin/bash
case "\$*" in
*--list-models*) printf 'provider model context\nsail zai/GLM 1M\n'; exit ;;
*--session-dir*--continue*) exec python3 "$TESTS/lib/fake-agent.py" pi "\$@" ;;
esac
EOF
cat >> "$HOME/bin/pi" <<'EOF'
echo "${!#}" >> "$HOME/fake-entered"
printf '%s\n' hello pi box
exec sleep 600
EOF
# Its daemon runs while fake-daemon exists.
cat > "$HOME/bin/codex" <<EOF
#!/bin/bash
if [ "\$1" = app-server ]; then
    [ -e "\$HOME/fake-daemon" ] || exit 1
    exec python3 "$TESTS/lib/fake-codex-proxy.py"
fi
echo "\$*" >> "\$HOME/fake-codex-args"
exec python3 "$TESTS/lib/fake-agent.py" codex "\$@"
EOF
chmod +x "$HOME/bin/claude" "$HOME/bin/pi" "$HOME/bin/codex"
export PATH="$HOME/bin:$PATH"
printf 'PATH=%q\n' "$PATH" > "$HOME/.orchestra/env"

PASS=0; FAIL=0
check() { # check <name> <got> <want>
    if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "  PASS: $1"
    else FAIL=$((FAIL+1)); echo "  FAIL: $1: got '$2', want '$3'"; screen; watch_log; fi
}
# Notices are sent by the watcher: its log says why one was not.
watch_log() {
    [ "$part" = notices ] || [ "$part" = rebuilt ] || return 0
    echo "  --- watch.log at $(date '+%F %T') ---"
    tail -20 "$HOME/.orchestra/logs/watch.log" 2>/dev/null || true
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
    rm -f "$HOME/menu-answered" "$HOME/fake-entered" "$HOME/fake-approved" \
        "$HOME/offer-closed" "$HOME/offer-installed" "$HOME/fake-local-done"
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
# The server takes only requests with the token.
api() { curl -s -m 20 -H "Authorization: Bearer $("$BIN" web token)" "$@"; }
post() { api -X POST -d "$2" "http://127.0.0.1:$PORT/api/$1"; }
reply() { post "tasks/$ID/reply" "{\"text\":\"$1\",\"msg_id\":\"$2\"}"; }
messages() { api "http://127.0.0.1:$PORT/api/tasks/$ID/messages"; }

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
    send "1. yes, 2. no"
    check "looks like a menu: exit 0" "$RC $OUT" "0 fake is already running."
    check "looks like a menu: in the transcript once" "$(count "1. yes, 2. no" "$TRANSCRIPT")" 1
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
}

test_refused() {
    echo "--- a menu or a prompt gets no text ---"
    local mode
    for mode in summary-moved menu; do
        reset "$mode"; send "not an answer"
        check "$mode: exit 1" "$RC" 1
        check "$mode: says why" "$(has "is asking a question" "$OUT")" yes
        check "$mode: menu left alone" \
            "$(count compact_boundary "$TRANSCRIPT") $([ -e "$HOME/menu-answered" ] && echo answered || echo open)" "0 open"
        check "$mode: text nowhere" \
            "$(count "not an answer" "$TRANSCRIPT")$(tmux capture-pane -p -t =fake: | grep -c "not an answer" || true)" 00
    done

    reset offer; send "past the offer"
    check "offer: exit 0" "$RC $OUT" "0 Resumed fake."
    check "offer: declined, not installed" \
        "$([ -e "$HOME/offer-closed" ] && echo closed) $([ -e "$HOME/offer-installed" ] && echo installed || echo no)" "closed no"
    check "offer: in the transcript once" "$(count "past the offer" "$TRANSCRIPT")" 1

    reset asks; send "clean up the build, please"
    sleep 4
    check "asks: exit 0" "$RC $OUT" "0 Resumed fake."
    check "asks: the permission prompt gets no Enter" "$(count Enter "$HOME/fake-approved")" ""

    # The prompt covers the box, as a panel that a command opens does.
    reset asks-early; "$BIN" resume fake > /dev/null; sleep 2
    start_serve
    reply "/compact" refused-msg-1 > /dev/null
    until_true 40 outbox_is "state='sending'" 0 || true
    check "asks before Enter: a command is not sent" "$(outbox "select id, state from outbox")" "refused-msg-1|failed"
    check "asks before Enter: the prompt gets no Enter" "$(count Enter "$HOME/fake-approved")" ""
}

test_unconfirmed() {
    echo "--- a message that leaves no trace ---"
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
}

test_images() {
    echo "--- images from the phone ---"
    reset box; start_serve
    local url="http://127.0.0.1:$PORT/api/uploads" dir="$HOME/.orchestra/uploads" answer id line
    printf '\xff\xd8\xff\xe0image' > "$HOME/a.jpg"
    check "upload without the page's header: refused" \
        "$(has "not sent by the orchestra page" "$(api -X POST --data-binary @"$HOME/a.jpg" "$url")")" yes
    check "upload without the page's header: nothing stored" "$(ls "$dir" 2>/dev/null | wc -l)" 0
    answer="$(api -X POST -H 'X-Orchestra-Page: 1' --data-binary @"$HOME/a.jpg" "$url")"
    id="$(sed -n 's/.*"id":"\([^"]*\)".*/\1/p' <<<"$answer")"
    check "upload: stored as sent" "$(cmp "$HOME/a.jpg" "$dir/$id.jpg" 2>&1 && echo same)" same
    head -c 6000000 /dev/zero > "$HOME/big.jpg"
    check "upload over 5 MB: 413" \
        "$(api -o /dev/null -w '%{http_code}' -X POST -H 'X-Orchestra-Page: 1' --data-binary @"$HOME/big.jpg" "$url")" 413

    line="[Attached image: $dir/$id.jpg]"
    post "tasks/$ID/reply" "{\"text\":\"see this\",\"images\":[\"$id\"],\"msg_id\":\"image-msg-1\"}" > /dev/null
    until_true 60 outbox_is "1=1" 0 || true
    check "text and image: the file is named once" "$(count "$line" "$TRANSCRIPT")" 1
    post "tasks/$ID/reply" "{\"text\":\"\",\"images\":[\"$id\"],\"msg_id\":\"image-msg-2\"}" > /dev/null
    until_true 60 outbox_is "1=1" 0 || true
    check "image only: arrives too" "$(count "$line" "$TRANSCRIPT")" 2
    check "an id that is a path: refused" \
        "$(has "no longer there" "$(post "tasks/$ID/reply" '{"text":"x","images":["../../etc/passwd"],"msg_id":"image-msg-3"}')")" yes
    check "an id that is a path: not sent" "$(count passwd "$TRANSCRIPT")" 0
}

# The default project's orchestrator and its sessions, removed.
drop_lead() {
    outbox "delete from project_leads;"
    tmux kill-session -t =lead-default 2>/dev/null || true
    rm -rf "$HOME/.orchestra/sessions/lead-default"*
}
# post_twice <id> <text> <condition>: post a first message, and once the
# table in <condition> has a row, post it again while the start is held up.
post_twice() {
    BODY="{\"text\":\"$2\",\"project\":\"default\",\"msg_id\":\"$1\"}"
    post lead "$BODY" > "$HOME/first.json" 9>&- &
    POSTING=$!
    until_true 30 started_row "$3" || true
    AGAIN="$(post lead "$BODY")"
}
started_row() { [ "$(outbox "select count(*) from $1")" = 1 ]; }

test_first() {
    echo "--- first message to a project ---"
    reset box; start_serve; drop_lead
    local starting="The default orchestrator is still starting; press send again in a moment."
    local lock="$HOME/.orchestra/locks/lead-default.lock"
    mkdir -p "$(dirname "$lock")"

    exec 9>"$lock"; flock 9
    post_twice first-msg-1 "start the project" "outbox where id='first-msg-1'"
    check "slow start: sent again, refused" "$(has "$starting" "$AGAIN")" yes
    exec 9>&-; wait "$POSTING"
    check "slow start: started" "$(has '"started":true' "$(cat "$HOME/first.json")")" yes
    check "slow start: sent again after it, accepted" "$(has '"ok":true' "$(post lead "$BODY")")" yes
    sleep 5
    check "slow start: one copy" "$(count "start the project" "$HOME/fake-entered")" 1
    check "slow start: no row left" "$(outbox "select count(*) from outbox")" 0
    drop_lead

    tmux new-session -d -s lead-default "sleep 600"
    exec 9>"$lock"; flock 9
    post_twice first-msg-2 "start it again" "outbox where id='first-msg-2'"
    check "failed start: sent again, refused" "$(has "$starting" "$AGAIN")" yes
    exec 9>&-; wait "$POSTING"
    check "failed start: says so" "$(has "Could not reach the default orchestrator" "$(cat "$HOME/first.json")")" yes
    tmux kill-session -t =lead-default
    check "failed start: sent again after it, started" "$(has '"started":true' "$(post lead "$BODY")")" yes
    sleep 5
    check "failed start: one copy" "$(count "start it again" "$HOME/fake-entered")" 1
    drop_lead

    # An orchestrator that lost its project_leads row gets it back before it
    # is resumed: the repeat finds it, and must still be refused.
    local id2=bbbbbbbb-1111-2222-3333-444444444444
    local transcript2="$(dirname "$TRANSCRIPT")/$id2.jsonl"
    reset menu
    mkdir -p "$HOME/.orchestra/sessions/lead-default"
    sed "s/\"name\":\"fake\"/\"name\":\"lead-default\",\"title\":\"default orchestrator\"/; s/$ID/$id2/g" "$STATE" \
        > "$HOME/.orchestra/sessions/lead-default/state.json"
    sed "s/$ID/$id2/g" "$TRANSCRIPT" > "$transcript2"
    post_twice first-msg-3 "to the old one" "project_leads"
    check "adopted: sent again, refused" "$(has "$starting" "$AGAIN")" yes
    wait "$POSTING"
    check "adopted: says why" "$(has "is asking a question" "$(cat "$HOME/first.json")")" yes
    check "adopted: no row left" "$(outbox "select count(*) from outbox")" 0
    tmux kill-session -t =lead-default; rm -f "$HOME/.orchestra/sessions/lead-default.ready"
    echo box > "$HOME/fake-mode"
    check "adopted: sent again after it, accepted" "$(has '"ok":true' "$(post lead "$BODY")")" yes
    until_true 60 outbox_is "1=1" 0 || true
    check "adopted: one copy" "$(count "to the old one" "$transcript2")" 1
    drop_lead
}

# Reply from the board to an agent that is still loading, then end the board.
board_reply() { # board_reply <text> <ctrl-c | kill>
    reset late; echo "late 60" > "$HOME/fake-mode"
    echo "{\"mode\":\"kanban\",\"phase\":\"plan\",\"task\":\"$ID\"}" > "$HOME/.orchestra/view.json"
    tmux new-session -d -s board -x 200 -y 50 "exec $BIN"
    until_true 20 board_shows "click here to reply" || true
    local row; row="$(tmux capture-pane -p -t =board: | grep -n "click here to reply" | head -1 | cut -d: -f1)"
    tmux send-keys -t =board: -l $'\e'"[<0;150;${row}M"$'\e'"[<0;150;${row}m"
    until_true 10 board_shows "replying" || true
    tmux send-keys -t =board: -l "$1"; sleep 0.5
    tmux send-keys -t =board: Enter
    until_true 20 outbox_is "state='sending'" 1 || true
    check "$2: stored before it is sent" "$(outbox "select state, kind, text from outbox")" "sending|reply|$1"
    local pid; pid="$(tmux display-message -p -t =board: '#{pane_pid}')"
    if [ "$2" = kill ]; then kill -9 "$pid"
    else tmux send-keys -t =board: C-c; fi
    until_true 5 ended "$pid" || true
    check "$2: the board is closed" "$(ended "$pid" && echo yes)" yes
    # Its tmux session can outlive it: tmux waits for all who hold the pane.
    tmux kill-session -t =board 2>/dev/null || true
    until_true 60 outbox_is "state='failed'" 1 || true
    check "$2: not delivered, with the reason" "$(outbox "select state, kind, text, error from outbox")" \
        "failed|reply|$1|the program sending it stopped; check the chat before sending it again"
    check "$2: not in the transcript" "$(count "$1" "$TRANSCRIPT")" 0
    outbox "delete from outbox;"
}
board_shows() { tmux capture-pane -p -t =board: 2>/dev/null | grep -qF -- "$1"; }
# Ended, or a zombie that its parent has not collected yet.
ended() { case "$(ps -o stat= -p "$1")" in ""|Z*) true ;; *) false ;; esac; }

test_board() {
    echo "--- board closed while sending ---"
    reset box
    "$BIN" task list > /dev/null
    outbox "insert or ignore into tasks (id, project, kind, phase, created_at, updated_at) values ('$ID', 'default', 'feature', 'plan', 1, 1);
            update tasks set phase = 'plan';
            insert or ignore into task_sessions (session_id, task_id, role, created_at) values ('$ID', '$ID', 'orchestrator', 1);"
    board_reply "closed too early" ctrl-c
    board_reply "killed too early" kill

    # The bottom input, to the project's orchestrator, which drops the text.
    reset drop
    outbox "insert into project_leads (project, session_id, repo, created_at) values ('default', '$ID', '$WORK', 1);"
    tmux new-session -d -s board -x 200 -y 50 "exec $BIN"
    until_true 20 board_shows "click here to reply" || true
    tmux send-keys -t =board: -l "to the orchestrator"; sleep 0.5
    tmux send-keys -t =board: Enter
    until_true 60 outbox_is "state='failed'" 1 || true
    sleep 2
    check "bottom input: kept as not delivered, once" "$(outbox "select state, kind, text from outbox")" "failed|reply|to the orchestrator"
    check "bottom input: shown in the chat" "$(board_shows "Not delivered: typed into fake" && echo yes)" yes
    tmux kill-session -t =board
    outbox "delete from outbox; delete from project_leads; delete from task_sessions; delete from tasks;"
    rm -f "$HOME/.orchestra/view.json"
    tmux kill-session -t =orchestra-watch 2>/dev/null || true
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

    # The watcher declines a plugin recommendation without a message to send.
    reset offer; "$BIN" resume fake > /dev/null
    until_true 20 test -e "$HOME/offer-closed" || true
    check "offer: declined by the watcher" "$([ -e "$HOME/offer-closed" ] && echo yes || echo no)" yes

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
    outbox "delete from outbox; update tasks set phase = 'plan';"

    # A panel covers its box, so the notice waits; its sender is killed.
    reset panel; "$BIN" resume fake > /dev/null; sleep 2; send "/cost"
    "$BIN" task move done --task "$ID" > /dev/null 2>&1 &
    local sender=$!
    until_true 10 outbox_is "state='sending'" 1 || true
    check "notice: stored before it is sent" "$(outbox "select state, kind from outbox")" "sending|notice"
    kill -9 "$sender"; wait "$sender" 2>/dev/null || true
    # The watcher was restarted above: it can need 35 s to take over.
    until_true 45 outbox_is "state='failed'" 1 || true
    check "notice: kept when its sender is killed" "$(outbox "select state, kind from outbox")" "failed|notice"
    outbox "delete from outbox; delete from project_leads;"
    tmux kill-session -t =orchestra-watch 2>/dev/null || true
}

test_rebuilt() {
    echo "--- a new build while the watcher sends a notice ---"
    local log="$HOME/.orchestra/logs/watch.log"
    cp "$BIN" "$HOME/orchestra"
    local BIN="$HOME/orchestra" # its file is replaced below
    reset box; "$BIN" resume fake > /dev/null
    tmux has-session -t =orchestra-watch 2>/dev/null ||
        tmux new-session -d -s orchestra-watch "exec '$BIN' watch"
    watcher_logged() { grep -qF -- "$1" "$log" 2>/dev/null; }
    until_true 15 watcher_logged "started (pid" || true
    sleep 2
    stop_pid "$(agent_pid)" # so that the send takes a while
    outbox "insert into outbox (id, session_id, kind, text, state, created_at) values ('rebuilt', '$ID', 'notice', 'news during a build', 'held', $(date +%s));"
    until_true 15 outbox_is "state='sending'" 1 || true
    check "the watcher sends it" "$(outbox "select state from outbox")" sending
    cp "$BIN" "$BIN.new"; mv "$BIN.new" "$BIN"
    sleep 15 # three passes
    check "no restart while it is sent" "$(count "binary changed; re-exec" "$log")" 0
    thaw
    until_true 30 outbox_is "1=1" 0 || true
    check "told once" "$(count "news during a build" "$TRANSCRIPT")" 1
    check "no row left" "$(outbox "select state, error from outbox")" ""
    until_true 30 watcher_logged "binary changed; re-exec" || true
    check "then it restarts, once" "$(count "binary changed; re-exec" "$log")" 1
    tmux kill-session -t =orchestra-watch 2>/dev/null || true
}

# The newest message in the transcript against what was sent: `exact`, or
# what it is instead. $1: the parts as JSON, [[text, tagged], ...].
newest_is() {
    python3 -c '
import json, sys
rows = [json.loads(l) for l in open(sys.argv[1], encoding="utf-8")][1:]
got = [r["message"]["content"] for r in rows if r["type"] == "user"]
tag = "pasted_content id=\"f00d\""
want = ""
for t, tagged in json.loads(sys.argv[2]):
    if tagged:
        t = f"\n\n<{tag}>\n{t}\n</{tag}>\n"
    elif want.endswith(f"</{tag}>\n") and not t.startswith("\n"):
        t = "\n" + t
    want += t
if len(got) != 1:
    print(f"{len(got)} rows")
else:
    print("exact" if got[0] == want else f"{len(got[0])} characters: {got[0][:300]!r}")
' "$TRANSCRIPT" "$1"
}
# Post [[text, pasted], ...] as a reply with id $2, and wait until it has left
# the outbox.
reply_parts() {
    post "tasks/$ID/reply" "$(python3 -c '
import json, sys
parts = [{"text": t, "pasted": p} for t, p in json.loads(sys.argv[1])]
text = "".join(p["text"] for p in parts)
print(json.dumps({"text": text, "parts": parts, "msg_id": sys.argv[2]}))' "$1" "$2")" > /dev/null
    until_true 60 outbox_is "1=1" 0 || true
}
outbox_empty() { check "$1: outbox empty" "$(outbox "select count(*) from outbox")" 0; }

# What Claude Code is told about who wrote a text: typed words arrive bare, a
# long paste between tags.
test_marks() {
    echo "--- typed and pasted text ---"
    start_serve
    local typed parts mode
    typed="$(python3 -c '
import json
line = "Typed é 日 words; " * 23
print(json.dumps([["\n".join(line[:399] + str(i) for i in range(5)), False]]))')"
    for mode in box stalled; do
        reset "$mode"; reply_parts "$typed" "marks-typed-$mode"
        check "long typed reply, $mode: arrives as typed" "$(newest_is "$typed")" exact
        outbox_empty "long typed reply, $mode"
    done

    parts="$(python3 -c '
import json
paste = "\n".join(f"log line {i};" for i in range(34))
print(json.dumps([["look at this: ", False], [paste, True], [" what is wrong?", False]]))')"
    reset box; reply_parts "$parts" marks-mixed
    check "typed, pasted, typed: only the paste is tagged" "$(newest_is "$parts")" exact
    outbox_empty "typed, pasted, typed"

    parts="$(python3 -c 'import json; print(json.dumps([["old page " * 99 + "the end...", True]]))')"
    reset box
    post "tasks/$ID/reply" "$(python3 -c '
import json, sys
print(json.dumps({"text": json.loads(sys.argv[1])[0][0], "msg_id": "marks-no-parts"}))' "$parts")" > /dev/null
    until_true 60 outbox_is "1=1" 0 || true
    check "reply without parts: all of it is tagged" "$(newest_is "$parts")" exact
    outbox_empty "reply without parts"

    reset box
    reply_parts "$(python3 -c '
import json
print(json.dumps([["one\ntwo\x1b[201~\nthree\nfour\nfive", True]]))')" marks-escape
    check "paste with an end-of-paste code: tagged to its end" \
        "$(newest_is '[["one\ntwo[201~\nthree\nfour\nfive", true]]')" exact
    outbox_empty "paste with an end-of-paste code"

    parts="$(python3 -c 'import json; print(json.dumps([["x" * 899 + "y", True]]))')"
    reset box; "$BIN" resume fake > /dev/null
    "$BIN" send fake "$(python3 -c 'print("x" * 899 + "y")')" || true
    check "orchestra send: tagged" "$(newest_is "$parts")" exact
    outbox_empty "orchestra send"
    check "orchestra send: one line in deliver.log" \
        "$(count " direct - session=fake " "$HOME/.orchestra/logs/deliver.log")" 1

    reset box; "$BIN" resume fake > /dev/null
    CLAUDE_CODE_SESSION_ID="$ID" "$BIN" send fake "a short one" || true
    check "orchestra send from a session: says so" \
        "$(newest_is '[["[orchestra] From session \"Old\" (not typed by Rohan):\na short one", false]]')" exact
    outbox_empty "orchestra send from a session"

    typed="$(python3 -c '
import json
print(json.dumps([["".join(f"{i:05d} words\n" for i in range(1500)).strip(), False]]))')"
    reset box; reply_parts "$typed" marks-huge
    check "18,000 typed characters: arrive as typed" "$(newest_is "$typed")" exact
    outbox_empty "18,000 typed characters"
}

# The watcher stops the idle session. One that the phone resumed just now is
# not stopped by the clock from before its stop.
# The idle limit is 30 s here (ORCHESTRA_TEST_SUSPEND_SECS), above the 12 s the
# agent takes to load. The watcher gets it from tmux, so it is started again.
test_suspend() {
    echo "--- idle suspend ---"
    reset box; start_serve
    rm -f "$LOG"
    echo '{"suspend_after_minutes":1}' > "$HOME/.orchestra/config.json"
    # The tmux server ends with its last session.
    tmux new-session -d -s keep "sleep 999"
    tmux kill-session -t =orchestra-watch 2>/dev/null || true
    tmux set-environment -g ORCHESTRA_TEST_SUSPEND_SECS 30
    "$BIN" resume fake > /dev/null
    # `orchestra serve` starts the watcher within 60 s; it may then wait 35 s
    # for the lease of the one before.
    until_true 150 test -s "$LOG" || true
    check "idle: suspended once" "$(count session=fake "$LOG")" 1
    # Slow to load: with a fast agent the old clock does not matter.
    echo "late 12" > "$HOME/fake-mode"
    reply "after the suspend" phone-msg-3 > /dev/null
    until_true 60 arrived "after the suspend" || true
    sleep 10
    check "resumed by the phone: told once" "$(count "after the suspend" "$TRANSCRIPT")" 1
    check "resumed by the phone: not suspended again" "$(count session=fake "$LOG")" 1
    until_true 100 suspends 2 || true
    check "left alone: suspended again" "$(count session=fake "$LOG")" 2
    tmux set-environment -gu ORCHESTRA_TEST_SUSPEND_SECS
    tmux kill-session -t =orchestra-watch 2>/dev/null || true
    tmux kill-session -t =keep
    rm "$HOME/.orchestra/config.json"
}

# `claude` fails, as while Claude Code updates itself.
break_claude() {
    mv "$HOME/bin/claude" "$HOME/bin/claude.good"
    printf '#!/bin/bash\necho "claude: being updated" >&2\nexit 1\n' > "$HOME/bin/claude.bad"
    chmod +x "$HOME/bin/claude.bad"
    mv "$HOME/bin/claude.bad" "$HOME/bin/claude"
}
mend_claude() { mv "$HOME/bin/claude.good" "$HOME/bin/claude"; }

test_broken() {
    echo "--- an agent that exits when it is resumed ---"
    local log="$HOME/.orchestra/logs/resume.log"
    reset box; break_claude
    (until [ -s "$log" ]; do sleep 0.2; done; mend_claude) &
    send "after the update"
    wait $!
    check "mended: exit 0" "$RC $OUT" "0 Resumed fake."
    check "mended: in the transcript once" "$(count "after the update" "$TRANSCRIPT")" 1
    check "mended: one failed try in the log" "$(count "session=fake  try=1/3" "$log") $(count session=fake "$log")" "1 1"
    check "mended: the log has the agent's output" "$(count "claude: being updated" "$log")" 1

    reset box; break_claude; rm "$log"
    python3 - "$STATE" <<'EOF'
import json, sys
state = json.load(open(sys.argv[1]))
state["stopped"] = {"at": 5, "reason": "finished", "idle_minutes": 0}
json.dump(state, open(sys.argv[1], "w"))
EOF
    send "never typed"
    mend_claude
    check "broken: exit 1" "$RC" 1
    check "broken: says why" "$(has "exited 3 times: claude: being updated" "$OUT")" yes
    check "broken: three tries in the log" "$(count session=fake "$log")" 3
    check "broken: still saved as stopped" \
        "$(python3 -c 'import json, sys; s = json.load(open(sys.argv[1])); print(s["state"], s["stopped"]["at"])' "$STATE")" "Completed 5"
    check "broken: no tmux session left" "$(tmux has-session -t =fake 2>/dev/null && echo yes || echo no)" no
    check "broken: text nowhere" "$(count "never typed" "$TRANSCRIPT")" 0

    # Rohan suspends or deletes the session between two tries.
    reset box; break_claude; rm "$log"
    (until [ -s "$log" ]; do sleep 0.2; done; mend_claude
     sed -i 's/"stopped": null/"stopped": {"at": 7, "reason": "command", "idle_minutes": 0}/' "$STATE") &
    send "not after a suspend"
    wait $!
    check "suspended meanwhile: exit 1, says so" "$RC $(has "was stopped meanwhile" "$OUT")" "1 yes"
    check "suspended meanwhile: the stop is kept" \
        "$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["stopped"]["at"])' "$STATE")" 7
    check "suspended meanwhile: not started" "$(tmux has-session -t =fake 2>/dev/null && echo yes || echo no)" no

    reset box; break_claude; rm "$log"
    (until [ -s "$log" ]; do sleep 0.2; done; mend_claude; rm -r "$(dirname "$STATE")") &
    send "not after a delete"
    wait $!
    check "deleted meanwhile: exit 1, says so" "$RC $(has "was deleted meanwhile" "$OUT")" "1 yes"
    check "deleted meanwhile: stays deleted" "$([ -e "$(dirname "$STATE")" ] && echo there || echo gone)" gone
    mkdir -p "$(dirname "$STATE")"

    # A healthy agent whose conversation has the wrapper's words in it.
    reset quotes; send "to a healthy agent"
    check "quotes the message: exit 0" "$RC $OUT" "0 Resumed fake."
    check "quotes the message: in the transcript once" "$(count "to a healthy agent" "$TRANSCRIPT")" 1
}

# The pid of the fake agent of this test.
agent_pid() {
    local f
    for f in $(grep -lszxF -- "HOME=$HOME" /proc/[0-9]*/environ 2>/dev/null); do
        f="${f%/environ}"
        # No `| grep -q`: it ends at the first match, and `tr`, with a whole
        # system prompt to write, then fails the pipe.
        [[ "$(tr '\0' ' ' 2>/dev/null < "$f/cmdline")" != "claude "*fake-claude* ]] || echo "${f#/proc/}"
    done
}
deliver_line() { grep -F " reply $1 " "$HOME/.orchestra/logs/deliver.log" 2>/dev/null || true; }
logged() { [ -n "$(deliver_line "$1")" ]; }

test_stall() {
    echo "--- a frozen agent, a frozen tmux ---"
    local pid
    reset box; "$BIN" resume fake > /dev/null; sleep 2
    start_serve
    pid="$(agent_pid)"
    check "agent: one is running" "$(wc -w <<<"$pid")" 1
    reply "to a frozen agent" stall-msg-1 > /dev/null
    # Frozen with the text in its box, before the first Enter (300 ms).
    for _ in $(seq 100); do
        ! tmux capture-pane -p -t =fake: | grep -q "to a frozen agent" || break
        sleep 0.02
    done
    freeze "$pid" 8
    until_true 30 logged stall-msg-1 || true
    check "agent: in the transcript once" "$(count "to a frozen agent" "$TRANSCRIPT")" 1
    check "agent: no row left" "$(outbox "select state, error from outbox")" ""
    check "agent: one line in deliver.log" "$(deliver_line stall-msg-1 | wc -l)" 1
    check "agent: the line says sent, after 5 Enters" \
        "$(deliver_line stall-msg-1 | grep -o 'ms sent |\|enters=5' | paste -sd' ')" "ms sent | enters=5"

    # Frozen before anything is typed: its screen never shows the text.
    stop_pid "$pid"
    reply "to an agent that sleeps" stall-msg-4 > /dev/null
    sleep 25; thaw
    until_true 30 logged stall-msg-4 || true
    check "agent, 25 s: in the transcript once" "$(count "to an agent that sleeps" "$TRANSCRIPT")" 1
    check "agent, 25 s: no row left" "$(outbox "select state, error from outbox")" ""
    check "agent, 25 s: the line says sent" "$(has "ms sent |" "$(deliver_line stall-msg-4)")" yes

    pid="$(tmux display-message -p '#{pid}')"
    reply "to a tmux that comes back" stall-msg-2 > /dev/null
    freeze "$pid" 5
    until_true 30 logged stall-msg-2 || true
    check "tmux, 5 s: in the transcript once" "$(count "to a tmux that comes back" "$TRANSCRIPT")" 1
    check "tmux, 5 s: no row left" "$(outbox "select state, error from outbox")" ""

    stop_serve; export ORCHESTRA_TEST_TMUX_SECS=2; start_serve; unset ORCHESTRA_TEST_TMUX_SECS
    reply "to a tmux that hangs" stall-msg-3 > /dev/null
    freeze "$pid" 8
    until_true 30 logged stall-msg-3 || true
    check "tmux, over the limit: failed, with the reason" \
        "$(has "failed|" "$(outbox "select state, error from outbox")") $(has "tmux did not answer" "$(outbox "select error from outbox")")" "yes yes"
    sleep 5
    check "tmux, over the limit: at most once" \
        "$([ "$(count "to a tmux that hangs" "$TRANSCRIPT")" -le 1 ] && echo yes)" yes
    check "tmux, over the limit: the line says failed" "$(has "ms failed: " "$(deliver_line stall-msg-3)")" yes
}

# field <name>: of the session as saved.
field() { python3 -c 'import json, sys; print(json.load(open(sys.argv[1])).get(sys.argv[2]))' "$STATE" "$1"; }
field_is() { [ "$(field "$1")" = "$2" ]; }
chat_field() { # chat_field <name>: of the chat in the web app's state
    api "http://127.0.0.1:$PORT/api/v2/state" | python3 -c '
import json, sys
print(next(c.get(sys.argv[2]) for c in json.load(sys.stdin)["chats"] if c["id"] == sys.argv[1]))' "$ID" "$1"
}
chat_field_is() { [ "$(chat_field "$1")" = "$2" ]; }
chat_post() { has '"ok":true' "$(post "v2/chats/$ID/$1" "${2:-"{}"}")"; } # chat_post <action> [body]
fake_runs() { tmux has-session -t =fake 2>/dev/null && echo yes || echo no; }
row() { outbox "select state, error from outbox where id='$1'"; }
row_is() { [ "$(outbox "select state from outbox where id='$1'")" = "$2" ]; } # "" for no row
# A running agent that is frozen, with <text> typed into its pane.
typed_to_frozen() { # typed_to_frozen <text> <msg_id> [mode]
    outbox "delete from outbox" 2>/dev/null || true
    reset "${3:-box}"; "$BIN" resume fake > /dev/null; sleep 2
    start_serve
    stop_pid "$(agent_pid)"
    reply "$1" "$2" > /dev/null
    until_true 20 row_is "$2" sending || true
    sleep 2
}

test_stop() {
    echo "--- a stop, or a switch, while a message is typed ---"
    local haiku='{"model":"claude:haiku"}'

    typed_to_frozen "stopped, then switched" stop-msg-a
    check "a: stop" "$(chat_post stop)" yes
    thaw
    check "a: start" "$(chat_post resume)" yes
    check "a: switch" "$(chat_post model "$haiku")" yes
    check "a: switched within 15 s" "$(until_true 15 field_is model haiku && echo yes || field model)" yes
    until_true 10 row_is stop-msg-a failed || true
    check "a: not delivered, and why" \
        "$(has "failed|not sent: fake was stopped while the message was typed" "$(row stop-msg-a)")" yes
    check "a: text nowhere" "$(count "stopped, then switched" "$TRANSCRIPT")" 0
    until_true 30 chat_field_is switching None || true
    check "a: resend" "$(post outbox/stop-msg-a/resend '{}')" '{"ok":true}'
    until_true 60 row_is stop-msg-a "" || true
    check "a: resent: no row left" "$(row stop-msg-a)" ""
    check "a: resent: in the transcript once" "$(count "stopped, then switched" "$TRANSCRIPT")" 1

    typed_to_frozen "stopped for good" stop-msg-b
    check "b: stop" "$(chat_post stop)" yes
    thaw
    check "b: failed within 5 s" "$(until_true 5 row_is stop-msg-b failed && echo yes || row stop-msg-b)" yes
    sleep 10
    check "b: stays stopped" "$(fake_runs) $(chat_field status)" "no stopped"

    typed_to_frozen "the pane went away" stop-msg-c
    tmux kill-session -t =fake
    thaw
    until_true 60 row_is stop-msg-c "" || true
    check "c: no row left" "$(row stop-msg-c)" ""
    check "c: in the transcript once" "$(count "the pane went away" "$TRANSCRIPT")" 1

    typed_to_frozen "before the switch" stop-msg-d
    check "d: switch" "$(chat_post model "$haiku")" yes
    check "d: says that it waits" "$(until_true 5 chat_field_is switch_waits True && echo yes || chat_field switch_waits)" yes
    check "d: the model is unchanged" "$(field model)" None
    thaw
    check "d: switched after it" "$(until_true 30 field_is model haiku && echo yes || field model)" yes
    check "d: in the transcript once" "$(count "before the switch" "$TRANSCRIPT")" 1
    check "d: no row left" "$(until_true 10 row_is stop-msg-d "" && echo yes || row stop-msg-d)" yes
    until_true 30 chat_field_is switching None || true
    check "d: waits no more" "$(chat_field switch_waits)" False

    outbox "delete from outbox"
    reset drop; "$BIN" resume fake > /dev/null; sleep 2
    reply "stopped after Enter" stop-msg-e > /dev/null
    until_true 20 arrived_in_box "stopped after Enter" || true
    check "e: stop" "$(chat_post stop)" yes
    check "e: failed within 5 s" "$(until_true 5 row_is stop-msg-e failed && echo yes || row stop-msg-e)" yes
    check "e: says to check the chat" "$(has "check the chat" "$(row stop-msg-e)")" yes
    sleep 3
    check "e: typed once" "$(count "stopped after Enter" "$HOME/fake-entered")" 1

    typed_to_frozen "the server ends" stop-msg-f
    check "f: switch" "$(chat_post model "$haiku")" yes
    check "f: it waits" "$(until_true 5 chat_field_is switch_waits True && echo yes || chat_field switch_waits)" yes
    stop_serve; start_serve
    thaw
    check "f: not delivered" "$(until_true 20 row_is stop-msg-f failed && echo yes || row stop-msg-f)" yes
    check "f: the model is unchanged" "$(field model)" None
    check "f: a new switch" "$(chat_post model "$haiku")" yes
    check "f: switched within 15 s" "$(until_true 15 field_is model haiku && echo yes || field model)" yes
    until_true 30 chat_field_is switching None || true

    typed_to_frozen "before the other agent" stop-msg-g
    check "g: switch to pi" "$(chat_post model '{"model":"pi"}')" yes
    check "g: it waits" "$(until_true 5 chat_field_is switch_waits True && echo yes || chat_field switch_waits)" yes
    thaw
    check "g: switched after it" "$(until_true 30 field_is backend pi && echo yes || field backend)" yes
    check "g: in the old transcript once" "$(count "before the other agent" "$TRANSCRIPT")" 1
    check "g: in the new transcript once" \
        "$(cat "$HOME/.orchestra/pi-sessions/$ID/"*.jsonl | grep -cF "before the other agent" || true)" 1
    until_true 30 chat_field_is switching None || true

    # A busy agent only queues the message.
    typed_to_frozen "queued before the other agent" stop-msg-i busy
    check "i: switch to pi" "$(chat_post model '{"model":"pi"}')" yes
    check "i: it waits" "$(until_true 5 chat_field_is switch_waits True && echo yes || chat_field switch_waits)" yes
    thaw
    check "i: switched after it" "$(until_true 30 field_is backend pi && echo yes || field backend)" yes
    check "i: queued in the old transcript once" "$(grep -F enqueue "$TRANSCRIPT" | grep -cF "queued before the other agent" || true)" 1
    # Typed into pi once it runs. Case g left its own file there.
    until_true 40 agent_rows_are 1 pi user "queued before the other agent" || true
    sleep 2
    check "i: in the new transcript once" "$(agent_rows pi user "queued before the other agent")" 1
    until_true 30 chat_field_is switching None || true

    # The first message of a new chat makes its transcript during the wait.
    outbox "delete from outbox"
    reset box
    sed -i 's/"external_id":"[^"]*",//' "$STATE"
    mv "$TRANSCRIPT" "$HOME/first.jsonl"
    exec 9>"$HOME/.orchestra/locks/deliver-fake.lock"; flock -s 9
    check "h: switch" "$(chat_post model "$haiku")" yes
    check "h: it waits" "$(until_true 5 chat_field_is switch_waits True && echo yes || chat_field switch_waits)" yes
    mv "$HOME/first.jsonl" "$TRANSCRIPT"
    exec 9>&-
    check "h: switched" "$(until_true 15 field_is model haiku && echo yes || field model)" yes
    check "h: goes on with that transcript" "$(field external_id) $(field origin)" "$ID {'kind': 'resumed'}"

    # A reply while Codex's daemon still ends the turn: the pane is gone, and the
    # stop is not saved yet.
    touch "$HOME/fake-daemon" "$HOME/fake-slow"
    busy_agent j codex
    rm -f "$HOME/fake-proxy-calls"
    chat_post stop > "$HOME/stopped" &
    local stopping=$!
    until_true 10 grep -qsF turn/interrupt "$HOME/fake-proxy-calls" || true
    let_go
    reply "during the stop" stop-msg-j > /dev/null
    check "j: the stop still goes on" "$(kill -0 "$stopping" && echo yes) $(field stopped)" "yes None"
    wait "$stopping"
    check "j: stopped" "$(cat "$HOME/stopped")" yes
    until_true 40 agent_rows_are 1 codex assistant "You said: during the stop" || true
    check "j: answered once" \
        "$(agent_rows codex user "during the stop") $(agent_rows codex assistant "You said: during the stop")" "1 1"
    check "j: no row left" "$(rows_left)" ""
    check "j: runs, and is not saved as stopped" "$(fake_runs) $(field stopped)" "yes None"
    rm "$HOME/fake-daemon" "$HOME/fake-slow"
}
# user_rows <text>...: the `user` rows that hold every <text>.
user_rows() {
    python3 - "$TRANSCRIPT" "$@" <<'EOF'
import json, sys
rows = [json.loads(line) for line in open(sys.argv[1])]
texts = [r["message"]["content"] for r in rows if r["type"] == "user"]
print(sum(all(t in text for t in sys.argv[2:]) for text in texts))
EOF
}
user_rows_are() { [ "$(user_rows "${@:2}")" = "$1" ]; } # user_rows_are <n> <text>...
# A busy agent with <text>... in its queue; the next one starts in mode `box`.
queue_in_busy() { # queue_in_busy <text>...
    local text
    reset busy
    for text in "$@"; do send "$text"; done
    check "queued: no user row yet" "$(user_rows "$1") $(count "$1" "$TRANSCRIPT")" "0 1"
    echo box > "$HOME/fake-mode"
}
box_drawn() { grep -qF "auto mode on" <<<"$(screen)"; }
# Wait for the first row; a second one would come within the seconds after it.
settled_rows() { until_true 30 user_rows_are 1 "$@" || true; sleep 3; user_rows "$@"; }

test_queued() {
    echo "--- a message in the queue of a Claude Code that ends ---"
    queue_in_busy "wait for me"
    stop_fake
    "$BIN" resume fake > /dev/null
    check "stopped: sent again once" "$(settled_rows "wait for me")" 1
    stop_fake
    "$BIN" resume fake > /dev/null
    check "stopped again: runs" "$(until_true 30 box_drawn && echo yes)" yes
    check "stopped again: not sent again" "$(settled_rows "wait for me")" 1

    queue_in_busy "number one" "number two"
    stop_fake
    touch "$HOME/fake-notified"
    send "number three"
    rm "$HOME/fake-notified"
    check "a new reply: exit 0" "$RC $OUT" "0 Resumed fake."
    check "a new reply: the queue goes in as one" "$(settled_rows "number one" "number two")" 1
    check "a new reply: each text once" \
        "$(user_rows "number one") $(user_rows "number two") $(user_rows "number three")" "1 1 1"
    check "a new reply: after the queue" \
        "$(grep -F '"type": "user"' "$TRANSCRIPT" | tail -2 | grep -o 'number one\|number three' | paste -sd' ')" \
        "number one number three"

    queue_in_busy "/compact"
    local command="<command-name>/compact</command-name>"
    stop_fake
    "$BIN" resume fake > /dev/null
    check "a command: sent again once" "$(settled_rows "$command")" 1
    stop_fake
    "$BIN" resume fake > /dev/null
    check "a command, stopped again: runs" "$(until_true 30 box_drawn && echo yes)" yes
    check "a command, stopped again: not sent again" "$(settled_rows "$command")" 1

    start_serve
    queue_in_busy "new model please"
    check "new model: switch" "$(chat_post model '{"model":"claude:haiku"}')" yes
    check "new model: switched" "$(until_true 30 field_is model haiku && echo yes || field model)" yes
    check "new model: sent again once" "$(settled_rows "new model please")" 1

    local log="$HOME/.orchestra/logs/resume.log"
    queue_in_busy "through a broken start"
    stop_fake
    rm -f "$log"; break_claude
    (until [ -s "$log" ]; do sleep 0.2; done; mend_claude) &
    local mending=$!
    "$BIN" resume fake > /dev/null || true
    wait "$mending"
    check "broken start: it failed first" "$(has "session=fake  try=1/3" "$(cat "$log")")" yes
    check "broken start: sent again once" "$(settled_rows "through a broken start")" 1
}
# An empty outbox; the next message starts the fake in mode $1.
in_command() { # in_command <mode>
    outbox "delete from outbox" 2>/dev/null || true
    reset "$1"
}
kept_are() { [ "$(queued_rows)" = "$1" ]; }
# kept_is <case> <rows>: within 30 s, as a slow machine takes long to start the agent.
kept_is() { until_true 30 kept_are "$2" || true; check "$1: queued" "$(queued_rows)" "$2"; }

# once_taken <text>: how the first answer to the phone page that has <text> in
# the thread shows it. The thread joins messages that follow each other.
once_taken() {
    local seen
    for _ in $(seq 100); do
        seen="$(messages | python3 -c '
import json, sys
chat, text = json.load(sys.stdin), sys.argv[1]
if any(m["role"] == "user" and text in m["text"] for m in chat["messages"]):
    queued = any(m["state"] == "queued" and m["text"] == text for m in chat["outbox"])
    print("user, and queued" if queued else "user, not queued")' "$1")"
        [ -z "$seen" ] || break
        sleep 0.1
    done
    echo "$seen"
}

# Claude Code's transcript has no text of a message sent during a `!` command.
test_local() {
    echo "--- a message during a command of Claude Code's own ---"
    local two="moved|queued|one a moved|queued|two a"
    start_serve

    in_command local
    reply "one a" local-msg-a1 > /dev/null
    # Sent together, either could start the agent first.
    until_true 10 outbox_is "state='queued'" 1 || true
    reply "two a" local-msg-a2 > /dev/null
    kept_is a "$two"
    check "a: the chat lists both as queued" \
        "$(api "http://127.0.0.1:$PORT/api/v2/chats/$ID" | python3 -c '
import json, sys
print(*(m["state"] + ":" + m["text"] for m in json.load(sys.stdin)["outbox"]))')" "queued:one a queued:two a"

    # Longer than a send waits for the text.
    sleep 16
    check "b: still queued" "$(queued_rows) $(user_rows "one a")" "$two 0"
    touch "$HOME/fake-local-done"
    # Before the watcher's next look, which also settles the rows.
    check "b: the phone page has it once taken in, no longer as queued" "$(once_taken "two a")" "user, not queued"
    check "b: no row left" "$(rows_left)" ""
    check "b: each once" "$(user_rows "one a") $(user_rows "two a")" "1 1"

    in_command local-new
    reply "one c" local-msg-c > /dev/null
    kept_is c "moved|queued|one c"
    touch "$HOME/fake-local-done"
    check "c: no row left" "$(rows_left)" ""
    check "c: once" "$(user_rows "one c")" 1

    in_command local
    reply "one d" local-msg-d > /dev/null
    kept_is d "moved|queued|one d"
    stop_fake; echo box > "$HOME/fake-mode"
    "$BIN" resume fake > /dev/null
    until_true 30 user_rows_are 1 "one d" || true
    check "d: no row left" "$(rows_left)" ""
    check "d: once" "$(user_rows "one d")" 1

    in_command local
    reply "one e" local-msg-e > /dev/null
    kept_is e "moved|queued|one e"
    switch_to e pi
    until_true 30 agent_rows_are 1 pi user "one e" || true
    check "e: no row left" "$(rows_left)" ""
    check "e: pi has it once" "$(agent_rows pi user "one e")" 1
    until_true 30 chat_field_is switching None || true

    in_command busy
    reply "one f" local-msg-f > /dev/null
    until_true 10 arrived "one f" || true
    until_true 10 outbox_is "1=1" 0 || true
    check "f: queued with its text: no row" "$(queued_rows) $(count "one f" "$TRANSCRIPT")" " 1"
}

# An interrupted `!` command stands in Claude Code's input box again.
test_shell_mode() {
    echo "--- a shell command in the input box ---"
    local text
    reset chat
    send "first"
    check "shell mode: starts" "$RC" 0
    for text in "! ls" "$(printf '! ls\necho two\necho three')"; do
        : > "$HOME/fake-entered"
        tmux set-buffer -b shell -- "$text"
        tmux paste-buffer -p -r -d -b shell -t =fake:
        check "shell mode: the box has it" "$(until_true 5 screen_has "! for shell mode" && echo yes)" yes
        RC=0; OUT="$("$BIN" send fake "say hi" 2>&1)" || RC=$?
        check "shell mode: sent" "$RC" 0
        check "shell mode: only the message is entered" "$(entered)" "say hi"
    done
    check "shell mode: two messages" "$(user_rows "say hi") $(user_rows "<bash-input>")" "2 0"
}
# agent_rows <pi|codex|claude> <user|assistant> <text>...: the rows of that role
# in the files of that agent that hold every <text>; of Claude Code in the file
# it has now.
agent_rows() {
    python3 - "$HOME" "$ID" "$(field external_id)" "$@" <<'EOF'
import glob, json, sys
home, sid, now, agent, role, *texts = sys.argv[1:]
files = {
    "pi": f"{home}/.orchestra/pi-sessions/{sid}/*.jsonl",
    "codex": f"{home}/.codex/sessions/**/*.jsonl",
    "claude": f"{home}/.claude/projects/*/{now}.jsonl",
}[agent]
found = 0
for path in glob.glob(files, recursive=True):
    for line in open(path):
        row = json.loads(line)
        message = row.get("message") or row.get("payload") or {}
        if message.get("role") == role:
            content = message["content"]
            if not isinstance(content, str):
                content = "\n".join(part.get("text", "") for part in content)
            found += all(t in content for t in texts)
print(found)
EOF
}
agent_rows_are() { [ "$(agent_rows "${@:2}")" = "$1" ]; } # agent_rows_are <n> <agent> <role> <text>...
entered() { cat "$HOME/fake-entered" 2>/dev/null || true; }
entered_is() { [ "$(entered)" = "$1" ]; }
screen_has() { grep -qF -- "$1" <<<"$(screen)"; }
pi_is_idle() { [ ! -e "$HOME/fake-abort" ] && screen_has "?/1M" && ! screen_has "Working..."; }
# A busy Claude Code with <text>... in its queue. Each case has its own texts:
# the other agents keep the files of the cases before.
ready_to_switch() { # ready_to_switch <text>...
    until_true 30 chat_field_is switching None || true
    outbox "delete from outbox" 2>/dev/null || true
    queue_in_busy "$@"
    rm "$HOME/fake-entered"
}
switch_to() { # switch_to <case> <model>
    until_true 30 chat_field_is switching None || true
    check "$1: switch to $2" "$(chat_post model "{\"model\":\"$2\"}")" yes
}
rows_left() { until_true 30 outbox_is "1=1" 0 || true; outbox "select kind, state, error from outbox"; }
# prompt_for <text>: what the next agent is told when the answer to <text> is missing.
prompt_for() { echo "[orchestra] A switch cut off the answer to my message that begins \"$1\". Answer it now, and anything I wrote after it that has no answer yet; do not repeat work that is already done."; }
# <agent> got one prompt that names "one <case>", and answered it. Of the two
# rows with that text the other is the message.
one_prompt_answered() { # one_prompt_answered <case> <agent>
    local prompt; prompt="$(prompt_for "one $1")"
    until_true 40 agent_rows_are 1 "$2" assistant "You said: $prompt" || true
    check "$1: $2 answers one prompt" "$(entered)" "$prompt"
    check "$1: the message once, the prompt once, one answer" \
        "$(agent_rows "$2" user "one $1") $(agent_rows "$2" user "$prompt") $(agent_rows "$2" assistant "You said: $prompt")" "2 1 1"
    check "$1: no row left" "$(rows_left)" ""
}
# Switch to a pi that exits at once, until the message is held for it.
held_for_pi() { # held_for_pi <case>
    ready_to_switch "one $1" "two $1"
    mv "$HOME/bin/pi" "$HOME/bin/pi.good"
    printf '#!/bin/bash\necho "pi: broken" >&2\nexit 1\n' > "$HOME/bin/pi.bad"
    chmod +x "$HOME/bin/pi.bad"
    mv "$HOME/bin/pi.bad" "$HOME/bin/pi"
    switch_to "$1" pi
    # It waits a minute for pi's input box, then starts pi three times.
    until_true 180 outbox_is "kind='moved' and state='held'" 1 || true
    mv "$HOME/bin/pi.good" "$HOME/bin/pi"
    check "$1: held, nothing typed" "$(outbox "select kind, state from outbox") $(entered)" "moved|held "
}
# <agent> is in the middle of answering "one <case>", which was queued.
answering() { # answering <case> <agent>
    ready_to_switch "one $1"
    touch "$HOME/fake-hold"
    switch_to "$1" "$2"
    until_true 40 screen_has "Working..." || true
    check "$1: $2 has the message" "$(rows_left) $(entered)" " one $1"
    rm "$HOME/fake-entered"
}

test_switched() {
    echo "--- a queued message goes to the next agent ---"
    start_serve
    local agent c both id

    # A `?`: a Codex that just started loses it when it is typed (see fake-agent.py).
    for agent in pi codex; do
        c="to $agent"; both="one? $c"$'\n\n'"two $c \$x"
        ready_to_switch "one? $c" "two $c \$x"
        switch_to "$c" "$agent"
        until_true 40 agent_rows_are 1 "$agent" assistant "You said: $both" || true
        check "$c: answered" "$(agent_rows "$agent" assistant "You said: $both")" 1
        check "$c: no row left" "$(rows_left)" ""
        check "$c: typed once, in order" "$(entered)" "$both"
        check "$c: one user row" "$(agent_rows "$agent" user "one? $c") $(agent_rows "$agent" user "two $c \$x")" "1 1"
    done

    ready_to_switch "one c" "/compact" "two c"
    switch_to c pi
    until_true 40 agent_rows_are 1 pi assistant "one c" "two c" || true
    until_true 10 outbox_is "kind='moved'" 0 || true
    check "c: typed without the command" "$(entered)" $'one c\n\ntwo c'
    check "c: the command is not in pi's files" \
        "$(cat "$HOME/.orchestra/pi-sessions/$ID/"*.jsonl | grep -c /compact || true)" 0
    check "c: it is listed as not run" "$(outbox "select kind, state, text, error from outbox")" \
        "command|failed|/compact|a command for Claude Code; it was not run"
    id="$(outbox "select id from outbox")"
    check "c: resend is refused" \
        "$(api -o /dev/null -w '%{http_code}' -X POST -d '{}' "http://127.0.0.1:$PORT/api/outbox/$id/resend")" 409
    check "c: discard" "$(post "outbox/$id/discard" '{}') $(outbox "select count(*) from outbox")" '{"ok":true} 0'

    # The switch cuts off pi's answer: the next agent gives it.
    for agent in codex claude; do
        c=d; [ "$agent" = codex ] || c=e
        answering "$c" pi
        echo chat > "$HOME/fake-mode"
        switch_to "$c" "$agent"
        until_true 30 field_is backend "$agent" || true
        until_true 30 chat_field_is switching None || true
        rm "$HOME/fake-hold"
        one_prompt_answered "$c" "$agent"
    done
    stop_fake
    "$BIN" resume fake > /dev/null
    check "e: a restart runs" "$(until_true 30 box_drawn && echo yes)" yes
    sleep 3
    check "e: a restart sends nothing again" "$(entered)" "$(prompt_for "one e")"

    # pi fails on the message, and is idle.
    ready_to_switch "one k"
    touch "$HOME/fake-error"
    switch_to k pi
    until_true 40 entered_is "one k" || true
    check "k: pi has the message" "$(rows_left) $(entered)" " one k"
    rm "$HOME/fake-entered" "$HOME/fake-error"
    switch_to k codex
    one_prompt_answered k codex

    # Claude Code answers a moved message, has another one in its queue, and
    # gets a new model.
    answering l pi
    echo chat > "$HOME/fake-mode"
    touch "$HOME/fake-busy"
    switch_to l claude
    until_true 40 entered_is "$(prompt_for "one l")" || true
    check "l: Claude Code works on it" "$(rows_left) $(until_true 10 screen_has "esc to interrupt" && echo yes)" " yes"
    rm "$HOME/fake-hold"
    reply "queued l" switched-msg-l > /dev/null
    until_true 30 entered_is "$(prompt_for "one l")"$'\nqueued l' || true
    check "l: another one is queued" "$(rows_left) $(entered)" " $(prompt_for "one l")"$'\nqueued l'
    rm "$HOME/fake-entered" "$HOME/fake-busy"
    switch_to l claude:haiku
    until_true 40 agent_rows_are 1 claude assistant "You said: $(prompt_for "one l")" || true
    check "l: the queue, then a prompt that names the first message" "$(entered)" "queued l"$'\n'"$(prompt_for "one l")"
    check "l: no row left" "$(rows_left)" ""

    # Rohan stops pi's answer, and pi works on something else at the switch.
    answering m pi
    touch "$HOME/fake-abort"
    until_true 10 pi_is_idle || true
    check "m: pi is stopped" "$(pi_is_idle && echo yes)" yes
    reply "do this instead m" switched-msg-m > /dev/null
    until_true 30 entered_is "do this instead m" || true
    check "m: pi works on the newer message" \
        "$(rows_left) $(entered) $(until_true 10 screen_has "Working..." && echo yes)" " do this instead m yes"
    rm "$HOME/fake-entered"
    switch_to m codex
    until_true 30 field_is backend codex || true
    until_true 30 chat_field_is switching None || true
    rm "$HOME/fake-hold"
    check "m: codex runs" "$(until_true 30 screen_has "? for shortcuts" && echo yes)" yes
    sleep 5
    check "m: codex is asked nothing" "$(rows_left) $(entered)" " "
    check "m: it has both messages" "$(agent_rows codex user "one m") $(agent_rows codex user "do this instead m")" "1 1"

    ready_to_switch "one h" "two h"
    switch_to h pi
    until_true 10 field_is backend pi || true
    check "h: a reply during the switch" "$(has '"ok":true' "$(reply "three h" switched-msg-h)")" yes
    until_true 60 agent_rows_are 1 pi assistant "You said: three h" || true
    check "h: no row left" "$(rows_left)" ""
    check "h: the queue first, each once" "$(entered)" $'one h\n\ntwo h\nthree h'
    check "h: one user row each" "$(agent_rows pi user "one h") $(agent_rows pi user "three h")" "1 1"

    ready_to_switch "one i"
    switch_to i pi
    until_true 40 agent_rows_are 1 pi assistant "one i" || true
    check "i: no row left" "$(rows_left)" ""
    switch_to i codex
    until_true 30 field_is backend codex || true
    until_true 30 screen_has "›" || true
    sleep 5
    check "i: answered already: no prompt" "$(entered) $(outbox "select count(*) from outbox")" "one i 0"

    ready_to_switch "one j"
    touch "$HOME/fake-late"
    switch_to j pi
    until_true 30 field_is backend pi || true
    check "j: stored, not typed" "$(outbox "select kind, state from outbox") $(entered)" "moved|sending "
    stop_serve; start_serve
    until_true 30 outbox_is "state='failed'" 1 || true
    check "j: not delivered, and why" \
        "$(outbox "select kind, state from outbox") $(has "check the chat" "$(outbox "select error from outbox")")" "moved|failed yes"
    rm "$HOME/fake-late"
    sleep 5
    check "j: nothing typed" "$(entered)" ""
}

# Each a part of its own: it takes two minutes until pi is given up.
test_switched_held() {
    echo "--- a queued message for an agent that does not start ---"
    start_serve
    held_for_pi f
    "$BIN" resume fake > /dev/null
    check "f: delivered within 15 s" "$(until_true 15 entered_is $'one f\n\ntwo f' && echo yes || entered)" yes
    check "f: no row left" "$(rows_left)" ""
    check "f: one user row" "$(agent_rows pi user "one f" "two f")" 1
}
test_switched_twice() {
    echo "--- the same, and then another agent ---"
    start_serve
    held_for_pi g
    switch_to g codex
    until_true 40 agent_rows_are 1 codex assistant "one g" "two g" || true
    check "g: no row left" "$(rows_left)" ""
    check "g: typed once" "$(entered)" $'one g\n\ntwo g'
    check "g: one user row" "$(agent_rows codex user "one g" "two g")" 1
}
# A <pi|codex> that works on "work <case>" and keeps what comes now in its
# queue. It starts with a transcript of its own; the files of the cases before
# are gone.
busy_agent() { # busy_agent <case> <pi|codex>
    until_true 30 chat_field_is switching None || true
    let_go
    reset box
    # After the reset: nothing types into the agent any more.
    outbox "delete from outbox" 2>/dev/null || true
    rm -rf "$HOME/.codex/sessions" "$HOME/.orchestra/pi-sessions/$ID"
    python3 - "$STATE" "$HOME" "$2" <<'EOF'
import json, os, sys
state_file, home, agent = sys.argv[1:]
with open(state_file) as f:
    state = json.load(f)
state["backend"] = agent
at = "2026-12-01T00:00:00.000Z"
if agent == "pi":
    path = f"{home}/.orchestra/pi-sessions/{state['id']}/a.jsonl"
    del state["external_id"]
    head = {"type": "session", "version": 3, "id": "s1", "timestamp": at, "cwd": state["worktree_path"]}
else:
    thread = state["external_id"] = "0197aaaa-1111-7222-8333-444444444444"
    path = f"{home}/.codex/sessions/2026/12/01/rollout-2026-12-01T00-00-00-{thread}.jsonl"
    meta = {"id": thread, "timestamp": at, "cwd": state["worktree_path"], "source": "cli"}
    head = {"timestamp": at, "type": "session_meta", "payload": meta}
os.makedirs(os.path.dirname(path), exist_ok=True)
with open(path, "w") as f:
    f.write(json.dumps(head) + "\n")
with open(state_file, "w") as f:
    json.dump(state, f)
EOF
    touch "$HOME/fake-hold" "$HOME/fake-queue"
    send "work $1"
    until_true 20 screen_has "Working..." || true
    check "$1: $2 works" "$(until_true 20 outbox_is "1=1" 0 && echo yes) $(agent_rows "$2" user "work $1")" "yes 1"
}
# The agent ends its work, and the next one does not wait.
let_go() { rm -f "$HOME/fake-hold" "$HOME/fake-queue" "$HOME/fake-take"; }
queue_up() { # queue_up <text>...: into the busy agent, one after the other
    local text n
    for text in "$@"; do
        n="$(outbox "select count(*) from outbox where state='queued'")"
        reply "$text" "memory-$RANDOM-$RANDOM" > /dev/null
        until_true 30 outbox_is "state='queued'" $((n + 1)) || true
    done
    until_true 10 outbox_is "state='sending'" 0 || true
}
# Without the marks around a paste (message.rs).
queued_rows() { outbox "select kind, state, text from outbox order by created_at, rowid" | tr -d '\2\3' | paste -sd' '; }
# Each text is in one `user` row of the agent, and no outbox row is left.
once() { # once <case> <pi|codex> <text>...
    local c="$1" agent="$2" text; shift 2
    for text in "$@"; do until_true 40 agent_rows_are 1 "$agent" user "$text" || true; done
    check "$c: no row left" "$(rows_left)" ""
    # A second one would come with the watcher's next look.
    sleep 6
    for text in "$@"; do check "$c: \"$text\" once" "$(agent_rows "$agent" user "$text")" 1; done
}
tmux_gone() { ! tmux has-session -t =fake 2>/dev/null; }
stop_busy() { # stop_busy <case>
    check "$1: stop" "$(chat_post stop)" yes
    until_true 20 tmux_gone || true
    let_go
}
stop_and_start() { stop_busy "$1"; check "$1: start" "$(chat_post resume)" yes; }
switched_to() { # switched_to <case> <model> <field> <value>
    switch_to "$1" "$2"
    until_true 30 field_is "$3" "$4" || true
    until_true 30 chat_field_is switching None || true
    let_go
}
fake_agent_pid() {
    local f
    for f in $(grep -lszxF -- "HOME=$HOME" /proc/[0-9]*/environ 2>/dev/null); do
        f="${f%/environ}"
        [[ "$(tr '\0' ' ' 2>/dev/null < "$f/cmdline")" != "python3 "*fake-agent.py* ]] || echo "${f#/proc/}"
    done
}

forget_thread() {
    python3 - "$STATE" <<'EOF'
import json, os, sys
with open(sys.argv[1]) as f:
    state = json.load(f)
state["external_id"] = None
with open(sys.argv[1] + ".new", "w") as f:
    json.dump(state, f)
os.rename(sys.argv[1] + ".new", sys.argv[1])
EOF
}
later_chat() { # another Codex chat in the folder of the session
    python3 - "$HOME" "$(field worktree_path)" <<'EOF'
import json, sys
home, cwd = sys.argv[1:]
thread, at = "0197cccc-1111-7222-8333-444444444444", "2026-12-02T00:00:00.000Z"
meta = {"id": thread, "timestamp": at, "cwd": cwd, "source": "cli"}
with open(f"{home}/.codex/sessions/2026/12/01/rollout-2026-12-02T00-00-00-{thread}.jsonl", "w") as f:
    f.write(json.dumps({"timestamp": at, "type": "session_meta", "payload": meta}) + "\n")
EOF
}
older_chat() { # older_chat <stopped at|none>: an older session in that folder, without a thread id
    python3 - "$STATE" "$HOME/.orchestra/sessions/older" "$1" <<'EOF'
import json, os, sys
state_file, folder, stopped = sys.argv[1:]
with open(state_file) as f:
    state = json.load(f)
state.update(id="0197dddd-1111-7222-8333-444444444444", name="older", external_id=None,
             created_at=max(0, state["created_at"] - 10),
             stopped=None if stopped == "none" else {"at": int(stopped), "reason": "idle", "idle_minutes": 0})
os.makedirs(folder, exist_ok=True)
with open(folder + "/state.json.new", "w") as f:
    json.dump(state, f)
os.rename(folder + "/state.json.new", folder + "/state.json")
EOF
}

# pi and Codex keep a message in memory until their next step.
test_memory() {
    echo "--- a message in the queue of a pi or Codex that ends ---"
    start_serve
    local c agent

    for agent in pi codex; do
        c=a; [ "$agent" = pi ] || c=b
        busy_agent "$c" "$agent"
        queue_up "one $c" "two $c"
        check "$c: kept" "$(queued_rows)" "moved|queued|one $c moved|queued|two $c"
        check "$c: not in the chat's outbox" \
            "$(messages | python3 -c 'import json, sys; print(json.load(sys.stdin)["outbox"])')" "[]"
        stop_and_start "$c"
        once "$c" "$agent" "one $c" "two $c"
        check "$c: as one message, in order" "$(agent_rows "$agent" user "one $c"$'\n\n'"two $c")" 1
    done

    busy_agent c pi; queue_up "one c"
    switched_to c "pi:sail/zai/GLM" model "sail/zai/GLM"
    once c pi "one c"

    busy_agent d pi; queue_up "one d"
    switched_to d codex backend codex
    once d codex "one d"
    busy_agent d2 codex; queue_up "one d2"
    switched_to d2 pi backend pi
    once d2 pi "one d2"

    busy_agent e pi; queue_up "one e"
    # A younger tmux session counts as running.
    sleep 10
    kill -9 $(fake_agent_pid)
    let_go
    "$BIN" resume fake > /dev/null
    once e pi "one e"

    busy_agent f pi; queue_up "one f"
    let_go
    once f pi "one f"
    stop_and_start f
    until_true 30 pi_is_idle || true
    once "f, started again" pi "one f"

    busy_agent g pi; queue_up "yes" "yes"
    touch "$HOME/fake-take"
    until_true 20 outbox_is "state='queued'" 1 || true
    check "g: one is taken in" "$(queued_rows) $(agent_rows pi user yes)" "moved|queued|yes 1"
    stop_and_start g
    until_true 40 agent_rows_are 2 pi user yes || true
    check "g: no row left" "$(rows_left)" ""
    sleep 6
    check "g: both, and no third" "$(agent_rows pi user yes)" 2

    touch "$HOME/fake-daemon"
    busy_agent h codex; queue_up "one h"
    rm -f "$HOME/fake-proxy-calls"
    switched_to h pi backend pi
    once h pi "one h"
    local thread
    # The session's own, and that of its subagent.
    for thread in 0197aaaa 0197bbbb; do
        check "h: $thread: one interrupt, then its commands" \
            "$(grep -F "\"$thread-" "$HOME/fake-proxy-calls" | grep -o '^turn/interrupt\|^thread/backgroundTerminals/clean' | paste -sd' ')" \
            "turn/interrupt thread/backgroundTerminals/clean"
    done
    rm "$HOME/fake-daemon"

    # A session that has not saved the thread that Codex picked.
    busy_agent l codex; queue_up "one l"
    local thread_l; thread_l="$(field external_id)"
    # An older chat that is still open can have started it too.
    older_chat none
    forget_thread
    sleep 12
    check "l: a thread that an older chat can have is not saved" "$(field external_id)" None
    # Stopped before the thread began.
    older_chat 1
    forget_thread
    until_true 40 field_is external_id "$thread_l" || true
    check "l: the watcher saves the thread" "$(field external_id)" "$thread_l"
    rm -r "$HOME/.orchestra/sessions/older"
    later_chat
    sleep 12
    check "l: also with a later chat in the folder" "$(field external_id)" "$thread_l"
    # Unclear now: Codex may go on with the message.
    older_chat none
    forget_thread
    sleep 12
    check "l: an unclear thread is not saved" "$(field external_id)" None
    rm "$HOME/fake-entered"
    switched_to l pi backend pi
    sleep 6
    check "l: not sent" "$(queued_rows) $(entered)" "moved|failed|one l "
    check "l: why" "$(outbox "select error from outbox")" \
        "Codex may still have this message; check the chat before sending it again"
    outbox "delete from outbox"
    rm -r "$HOME/.orchestra/sessions/older"

    busy_agent i pi; queue_up "one i"
    stop_busy i
    rm "$HOME/fake-entered"
    reply "two i" memory-msg-i > /dev/null
    once i pi "one i" "two i"
    check "i: in order" "$(entered)" $'one i\ntwo i'

    answering k pi
    touch "$HOME/fake-queue"
    queue_up "later k"
    check "k: kept" "$(queued_rows)" "moved|queued|later k"
    rm "$HOME/fake-entered"
    switched_to k "pi:sail/zai/GLM" model "sail/zai/GLM"
    once k pi "later k" "$(prompt_for "one k")"
    check "k: the queue, then the prompt" "$(entered)" "later k"$'\n'"$(prompt_for "one k")"

    # No outbox row of its own.
    busy_agent j pi
    send "[orchestra] news j"
    check "j: exit 0" "$RC $OUT" "0 fake is already running."
    check "j: kept" "$(queued_rows)" "moved|queued|[orchestra] news j"
    stop_and_start j
    once j pi "[orchestra] news j"

    # A Codex chat whose thread is unclear keeps its conversation.
    busy_agent n codex
    let_go
    until_true 20 agent_rows_are 1 codex assistant "You said: work n" || true
    older_chat none
    forget_thread
    : > "$HOME/fake-codex-args"
    stop_and_start n
    until_true 30 codex_reopened || true
    sleep 12
    check "n: resumed on its conversation" "$(codex_reopened && echo yes || tail -n 1 "$HOME/fake-codex-args")" yes
    check "n: resumed: not saved" "$(field external_id)" None
    : > "$HOME/fake-codex-args"
    switched_to n codex:gpt-6 model gpt-6
    until_true 30 codex_reopened || true
    sleep 12
    check "n: a new model on its conversation" "$(codex_reopened && echo yes || tail -n 1 "$HOME/fake-codex-args")" yes
    check "n: a new model: not saved" "$(field external_id) $(field model)" "None gpt-6"
    rm -r "$HOME/.orchestra/sessions/older"
}
codex_reopened() { [[ "$(tail -n 1 "$HOME/fake-codex-args")" == "resume 0197aaaa-1111-7222-8333-444444444444"* ]]; }
arrived_in_box() { grep -qF -- "$1" "$HOME/fake-entered" 2>/dev/null; }

[ $# -gt 0 ] || set -- $PARTS
for part in "$@"; do "test_$part"; done
echo "delivery: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
