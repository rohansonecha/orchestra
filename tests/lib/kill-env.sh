# tests/lib/kill-env.sh — sourced by tests/lib/tmux-isolation.sh and
# tests/e2e.sh.
# End every process started with NAME=VALUE in its environment (Linux only).
# Repeated: a process may start another one before it ends.
orch_test_kill_env() { # orch_test_kill_env <NAME=VALUE>
    [ -d /proc/self ] || return 0
    local f pids
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        pids=""
        for f in $(grep -lszxF -- "$1" /proc/[0-9]*/environ 2>/dev/null); do
            f="${f#/proc/}"; f="${f%/environ}"
            # Not the grep above, which has ended, nor this shell.
            [ "$f" = "$$" ] || ! kill -0 "$f" 2>/dev/null || pids="$pids $f"
        done
        [ -n "$pids" ] || return 0
        kill -9 $pids 2>/dev/null || true
        sleep 0.1
    done
}
