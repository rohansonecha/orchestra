#!/bin/bash
# tests/rename_conversation.sh — `orchestra rename` moves a session's worktree:
# its pi or Codex conversation continues at the next start. Runs the real
# binary against a fake pi and a fake Codex on a private tmux socket and a
# temp HOME. Takes about a quarter of a minute.
set -euo pipefail
TESTS="$(cd "$(dirname "$0")" && pwd)"
BIN="${BIN:-$TESTS/../tui/target/debug/orchestra}"
BIN="$(realpath "$BIN")"
source "$TESTS/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }
# tmux replaces box characters with `_` outside a UTF-8 locale.
export LC_ALL=C.UTF-8
# This shell may itself be an agent's, with real settings.
unset CLAUDE_CODE_SESSION_ID SUBQ_API_KEY ORCHESTRA_WORK_REPO
unset ORCHESTRA_PROVIDER ORCHESTRA_MODEL PI_CODING_AGENT_DIR CODEX_HOME

SESSIONS="$HOME/.orchestra/sessions"
REPO="$HOME/repo"
TREES="$REPO/.orchestra/worktrees"
STARTED="$HOME/started"
mkdir -p "$HOME/bin" "$HOME/.orchestra"
touch "$STARTED"
cat > "$HOME/fake-agent.py" <<'EOS'
"""Fake pi and Codex: log how they were started, draw, wait for `exit`."""
import glob, json, os, sys

agent, args = sys.argv[1], sys.argv[2:]
if agent == "pi":
    # Like pi 1.10.0: the newest conversation of this folder.
    folder = args[args.index("--session-dir") + 1]
    found = []
    if "--continue" in args:
        for path in glob.glob(f"{folder}/*.jsonl"):
            with open(path) as f:
                header = json.loads(f.readline())
            if header["cwd"] == os.getcwd():
                found.append((os.path.getmtime(path), header["id"]))
    line = f"pi continued {max(found)[1]}" if found else "pi empty"
else:
    line = f"codex {' '.join(args)} in {os.getcwd()}"
with open(os.path.expanduser("~/started"), "a") as f:
    f.write(line + "\n")
print(f"fake {agent}\n? for shortcuts\n0.0%/100k", flush=True)
for typed in sys.stdin:
    if typed.strip() == "exit":
        break
EOS
for agent in pi codex; do
    cat > "$HOME/bin/$agent" <<EOS
#!/bin/bash
exec -a $agent python3 "$HOME/fake-agent.py" $agent "\$@"
EOS
    chmod +x "$HOME/bin/$agent"
done
export PATH="$HOME/bin:$PATH"
printf 'PATH=%q\n' "$PATH" > "$HOME/.orchestra/env"
git init -q "$REPO"
git -C "$REPO" -c user.name=t -c user.email=t@t commit -q --allow-empty -m x

PASS=0; FAIL=0
check() { # check <name> <got> <want>
    if [ "$2" = "$3" ]; then PASS=$((PASS+1)); echo "  PASS: $1"
    else FAIL=$((FAIL+1)); echo "  FAIL: $1: got '$2', want '$3'"; fi
}
until_true() { # until_true <seconds> <command...>
    local end=$(($(date +%s) + $1)); shift
    until "$@"; do [ "$(date +%s)" -lt "$end" ] || return 1; sleep 0.5; done
}
session() { # session <name> <id> <backend> [more state.json fields]
    git -C "$REPO" worktree add -q -b "worktree-$1" "$TREES/$1"
    mkdir -p "$SESSIONS/$1"
    cat > "$SESSIONS/$1/state.json" <<EOS
{"name":"$1","title":"$1","prompt":"old","worktree_path":"$TREES/$1","repo_root":"$REPO","branch":"worktree-$1","created_at":1,"last_activity":1,"state":"Completed","id":"$2","backend":"$3"${4:-}}
EOS
}
conversation() { # conversation <session id> <conversation id> <folder>
    mkdir -p "$HOME/.orchestra/pi-sessions/$1"
    printf '%s\n' "{\"type\":\"session\",\"version\":3,\"id\":\"$2\",\"timestamp\":\"2026-12-01T00:00:00.000Z\",\"cwd\":\"$3\"}" \
        '{"type":"message","id":"m1","parentId":null,"message":{"role":"user","content":"old"}}' \
        > "$HOME/.orchestra/pi-sessions/$1/2026-12-01_$2.jsonl"
}
logged() { grep -qxF -- "$1" "$STARTED"; }
# Lines for a check: how often <line> was logged, or the whole log.
times() { logged "$1" && grep -cxF -- "$1" "$STARTED" || cat "$STARTED"; }
twice() { [ "$(grep -cxF -- "$1" "$STARTED")" = 2 ]; }
field() { python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get(sys.argv[2]))' "$SESSIONS/$1/state.json" "$2"; }
resume() { # resume <name...>: all at the same time
    local name pids=()
    for name in "$@"; do "$BIN" resume "$name" > /dev/null & pids+=($!); done
    for name in "${pids[@]}"; do wait "$name" || echo "a resume failed"; done
}
quit() { tmux send-keys -t "=$1:" exit Enter; }

session pi-run 11111111-1111-4222-8333-444444444444 pi
conversation 11111111-1111-4222-8333-444444444444 conv-run "$TREES/pi-run"
session cx-run 22222222-1111-4222-8333-444444444444 codex
session pi-stop 33333333-1111-4222-8333-444444444444 pi
conversation 33333333-1111-4222-8333-444444444444 conv-stop "$TREES/pi-stop"
session cx-stop 44444444-1111-4222-8333-444444444444 codex ',"external_id":"thread-stop"'
session cx-known 55555555-1111-4222-8333-444444444444 codex ',"external_id":"thread-known"'

echo "--- started before the rename ---"
# A new tmux server may show the errors of ~/.tmux.conf over its first pane,
# which then takes the keys.
tmux new-session -d -s keep "sleep 600"
resume pi-run cx-run cx-known
until_true 20 logged "pi continued conv-run" || true
until_true 20 grep -q "in $TREES/cx-run\$" "$STARTED" || true
until_true 20 grep -q "^codex resume thread-known .*in $TREES/cx-known\$" "$STARTED" || true
RUNNING=$SECONDS
check "pi, running: starts in its conversation" "$(times "pi continued conv-run")" 1

echo "--- stopped, renamed, resumed ---"
"$BIN" rename pi-stop pi-stop-new > /dev/null
"$BIN" rename cx-stop cx-stop-new > /dev/null
resume pi-stop-new cx-stop-new
WANT="codex resume thread-stop -C $TREES/cx-stop-new in $TREES/cx-stop-new"
until_true 20 logged "pi continued conv-stop" || true
until_true 20 logged "$WANT" || true
check "pi, stopped: the same conversation" "$(times "pi continued conv-stop")" 1
check "codex, id known: resumed in the new folder" "$(times "$WANT")" 1

echo "--- renamed while running, then it exits ---"
# An agent that exits within 5 s is restarted only after 30.
sleep $((RUNNING + 6 > SECONDS ? RUNNING + 6 - SECONDS : 0))
DAY="$HOME/.codex/sessions/2026/12/25"
mkdir -p "$DAY"
printf '%s\n' "{\"timestamp\":\"2026-12-25T00:00:00.000Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"thread-run\",\"timestamp\":\"2026-12-25T00:00:00.000Z\",\"cwd\":\"$TREES/cx-run\",\"source\":\"cli\"}}" \
    > "$DAY/rollout-2026-12-25T00-00-00-thread-run.jsonl"
check "codex, running: its id is not recorded" "$(field cx-run external_id)" None
"$BIN" rename pi-run pi-run-new > /dev/null
"$BIN" rename cx-run cx-run-new > /dev/null
check "codex, running: the rename records its id" "$(field cx-run-new external_id)" thread-run
"$BIN" rename cx-known cx-known-new > /dev/null
mkdir "$TREES/cx-known" # as when another session takes the old name
quit pi-run-new
quit cx-run-new
quit cx-known-new
WANT="codex resume thread-run -C $TREES/cx-run-new in $TREES/cx-run-new"
until_true 20 twice "pi continued conv-run" || true
until_true 20 logged "$WANT" || true
check "pi, running: restarted in the same conversation" "$(times "pi continued conv-run")" 2
check "codex, running: restarted in its thread and the new folder" "$(times "$WANT")" 1
WANT="codex resume thread-known -C $TREES/cx-known-new in $TREES/cx-known-new"
until_true 20 logged "$WANT" || true
check "codex, id known, running, old name reused: restarted in the new folder" "$(times "$WANT")" 1
check "no pi conversation was lost" "$(grep -c "pi empty" "$STARTED" || true)" 0

echo "rename_conversation: $PASS passed, $FAIL failed"; [ "$FAIL" -eq 0 ]
