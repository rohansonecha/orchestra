#!/bin/bash
# tests/web/try.sh — the web GUI with real agents, away from the real orchestra:
# its own HOME, tmux server, projects and repo.
#   tests/web/try.sh start <dir> <port>    prints the address with its sign-in token's file
#   tests/web/try.sh run <dir> <command…>  a command in that world, e.g. orchestra task list
#   tests/web/try.sh stop <dir>            ends everything started there; keeps <dir>
# Claude Code gets the current access token without the refresh token: using
# that one here would sign out the real sessions. It works for a few hours;
# `start` again renews it. pi gets the real models and key.
set -euo pipefail
[ $# -ge 2 ] || { sed -n 2,10p "$0"; exit 2; }
cmd="$1"; mkdir -p "$2"; dir="$(cd "$2" && pwd)"; shift 2
real="${ORCH_REAL_HOME:-$HOME}"
root="$(cd "$(dirname "$0")/../.." && pwd)"
bin="${BIN:-$root/tui/target/debug/orchestra}"
home="$dir/home"; socket="try-$(basename "$dir")"
case "$home" in "$real"/.orchestra*) echo "not in the real orchestra"; exit 1;; esac
world() {
    env -u TMUX -u TMUX_PANE -u CLAUDE_CODE_SESSION_ID -u CLAUDECODE HOME="$home" \
        CARGO_HOME="$real/.cargo" RUSTUP_HOME="$real/.rustup" PATH="$home/bin:$PATH" \
        ORCHESTRA_TEST=1 ORCHESTRA_TMUX_SOCKET="$socket" ORCHESTRA_WEB_DIR="$root/tui/web" "$@"
}
end() {
    [ ! -f "$dir/serve.pid" ] || kill "$(cat "$dir/serve.pid")" 2>/dev/null || true
    rm -f "$dir/serve.pid"
    env -u TMUX tmux -L "$socket" kill-server 2>/dev/null || true
}
case "$cmd" in
start)
    port="$1"; end
    (umask 077; mkdir -p "$home/.claude" "$home/.orchestra" "$home/.pi/agent" "$home/bin")
    ln -sf "$bin" "$home/bin/orchestra"
    ln -sfn "$root/skills" "$home/.orchestra/skills"
    (umask 077; cp "$real/.orchestra/env" "$home/.orchestra/env"
     cp "$real"/.pi/agent/{models,settings}.json "$home/.pi/agent/" 2>/dev/null || true
     python3 - "$real" "$home" "$dir/repo" <<'PY'
import json, os, sys
real, home, repo = sys.argv[1:]
d = json.load(open(f"{real}/.claude/.credentials.json"))["claudeAiOauth"]
d.pop("refreshToken", None); d.pop("refreshTokenExpiresAt", None)
json.dump({"claudeAiOauth": d}, open(f"{home}/.claude/.credentials.json", "w"))
state = {"hasCompletedOnboarding": True, "projects": {}}
state["projects"][repo] = {"hasTrustDialogAccepted": True}
path = f"{home}/.claude.json"
if not os.path.exists(path):
    json.dump(state, open(path, "w"))
PY
    )
    if [ ! -d "$dir/repo/.git" ]; then
        git init -q -b main "$dir/repo"
        echo "# Throwaway" > "$dir/repo/README.md"
        git -C "$dir/repo" add -A
        git -C "$dir/repo" -c user.name=try -c user.email=try@example.com commit -qm start
        git init -q --bare "$dir/origin.git"
        git -C "$dir/repo" remote add origin "$dir/origin.git"
        git -C "$dir/repo" push -q -u origin main
    fi
    (cd "$dir/repo"; set -a; . "$home/.orchestra/env"; set +a
     world "$bin" serve "127.0.0.1:$port" > "$dir/serve.log" 2>&1 < /dev/null & echo $! > "$dir/serve.pid")
    for _ in $(seq 50); do curl -s -o /dev/null "http://127.0.0.1:$port/" && break; sleep 0.1; done
    world "$bin" web token > /dev/null
    echo "http://127.0.0.1:$port  token in $home/.orchestra/web-token  repo $dir/repo";;
run) cd "$dir/repo"; world "$@";;
stop) end; rm -f "$home/.claude/.credentials.json" "$home/.orchestra/env";;
*) echo "unknown command $cmd"; exit 2;;
esac
