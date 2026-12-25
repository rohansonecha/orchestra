#!/bin/bash
# tests/low_priority.sh — `orchestra watch` moves the commands agents start to
# SCHED_IDLE and leaves the agents and other tmux sessions alone.
# Uses a temporary HOME and a private tmux socket; the agent is a Python stub.
set -euo pipefail
source "$(cd "$(dirname "$0")" && pwd)/lib/tmux-isolation.sh"
WATCH=""
# The stub agents' commands run in their own sessions, so they outlive the tmux
# server: kill each one's process group, and the plain child by pid.
cleanup() {
    [ -z "$WATCH" ] || kill "$WATCH" 2>/dev/null || true
    local f shell own plain
    for f in "$HOME/pids" "$HOME/pids-other"; do
        [ -s "$f" ] || continue
        read -r shell own plain _ < "$f"
        kill -- "-$shell" "-$own" "$plain" 2>/dev/null || true
    done
    orch_test_cleanup
}
trap cleanup EXIT
BIN="${BIN:-$(cd "$(dirname "$0")/.." && pwd)/tui/target/debug/orchestra}"
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }

if ! command -v chrt >/dev/null || [ ! -e /proc/self/stat ]; then
    echo "SKIP: needs Linux and chrt"
    exit 0
fi
# An agent running this test may itself be at idle priority, which every
# process below would inherit.
chrt -o -p 0 $$

PASS=0; FAIL=0
pass() { PASS=$((PASS + 1)); echo "  PASS: $1"; }
fail() { FAIL=$((FAIL + 1)); echo "  FAIL: $1"; }
policy() { chrt -p "$1" | sed -n 's/.*policy: //p'; }
expect() { # name, pid, wanted policy
    local got; got="$(policy "$2" 2>/dev/null || true)"
    if [ "$got" = "$3" ]; then pass "$1 is $3"; else fail "$1 is $3 (got '$got')"; fi
}

# The stub agent: a shell in its own session, a command in its own session
# without a shell, and a plain child. Writes their pids, then its own.
cat > "$HOME/agent.py" <<'PY'
import os, subprocess, sys, time
out = sys.argv[1]
kids = [
    subprocess.Popen(["bash", "-c", "sleep 301; true"], start_new_session=True),
    subprocess.Popen(["sleep", "302"], start_new_session=True),
    subprocess.Popen(["sleep", "303"]),
]
with open(out + ".tmp", "w") as f:
    f.write(" ".join(str(p) for p in [k.pid for k in kids] + [os.getpid()]) + "\n")
os.rename(out + ".tmp", out)
time.sleep(300)
PY

mkdir -p "$HOME/.orchestra/sessions/fake"
cat > "$HOME/.orchestra/sessions/fake/state.json" <<JSON
{
  "name": "fake", "prompt": "p", "worktree_path": "$HOME", "created_at": 1, "last_activity": 1,
  "state": "Working", "id": "aaaaaaaa-1111-2222-3333-000000000001", "backend": "claude"
}
JSON
tmux new-session -d -s fake "bash -c \"python3 $HOME/agent.py $HOME/pids; true\""
tmux new-session -d -s other "bash -c \"python3 $HOME/agent.py $HOME/pids-other; true\""
for _ in $(seq 100); do [ -s "$HOME/pids" ] && [ -s "$HOME/pids-other" ] && break; sleep 0.1; done
[ -s "$HOME/pids" ] && [ -s "$HOME/pids-other" ] || { echo "the stub agents did not start"; exit 1; }
read -r SHELL_PID OWN_PID PLAIN_PID AGENT_PID < "$HOME/pids"
read -r OTHER_SHELL _ < "$HOME/pids-other"
PANE_PID="$(ps -o ppid= -p "$AGENT_PID" | tr -d ' ')"

"$BIN" watch & WATCH=$!
# The watcher lowers them one by one: wait for all three before checking any.
CHILD_PID=""
all_idle() {
    local pid
    CHILD_PID="$(ps -o pid= --ppid "$SHELL_PID" | tr -d ' ' || true)"
    [ -n "$CHILD_PID" ] || return 1
    for pid in "$SHELL_PID" "$CHILD_PID" "$OWN_PID"; do
        [ "$(policy "$pid")" = SCHED_IDLE ] || return 1
    done
}
for _ in $(seq 100); do all_idle && break; sleep 0.1; done

expect "shell in its own session" "$SHELL_PID" SCHED_IDLE
expect "command below that shell" "$CHILD_PID" SCHED_IDLE
expect "command in its own session, no shell" "$OWN_PID" SCHED_IDLE
expect "plain child of the agent" "$PLAIN_PID" SCHED_OTHER
expect "agent" "$AGENT_PID" SCHED_OTHER
expect "pane's bash" "$PANE_PID" SCHED_OTHER
expect "shell in a session that is not orchestra's" "$OTHER_SHELL" SCHED_OTHER

# Lowered once only: a command put back to normal stays normal.
# Leaving SCHED_IDLE needs root; the CI runner is not root but has sudo.
chrt -o -p 0 "$SHELL_PID" 2>/dev/null || sudo -n chrt -o -p 0 "$SHELL_PID"
sleep 3
expect "shell put back to normal" "$SHELL_PID" SCHED_OTHER

echo "low_priority: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
