#!/bin/bash
# tests/cli_help.sh — `orchestra <command> --help` prints usage and changes
# nothing, and an argument a command does not know is refused. git, cargo and
# the agents are fakes that record that they ran.
# Runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
#   bash tests/cli_help.sh
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
source "$DIR/lib/tmux-isolation.sh"
trap orch_test_cleanup EXIT
if [ -z "${BIN:-}" ]; then
    (cd "$DIR/../tui" && cargo build --quiet)
    BIN="$DIR/../tui/target/debug/orchestra"
fi
export BIN
[ "$("$BIN" tmux-socket)" = "$ORCHESTRA_TMUX_SOCKET" ] || { echo "BIN ignores the test socket"; exit 1; }

W="$HOME"
H="$W/home" # HOME of the commands
RAN="$W/ran"
mkdir -p "$H/orchestra/tui/target/release" "$H/.cargo" "$H/.orchestra" "$W/fake"
touch "$H/.cargo/env" "$H/orchestra/tui/target/release/orchestra"
# No web server runs here: the upgrade must not look at the machine's own.
echo 1 > "$H/.orchestra/web-port"
for cmd in git cargo claude codex pi; do
    printf '#!/bin/sh\necho %s >> "%s"\n' "$cmd" "$RAN" > "$W/fake/$cmd"
    chmod +x "$W/fake/$cmd"
done

failed=0
run() { # run <args>: sets rc, and out and err to what it printed
    before="$(find "$H" | sort)"
    rc=0
    HOME="$H" PATH="$W/fake:$PATH" timeout 20 "$BIN" "$@" \
        < /dev/null > "$W/out" 2> "$W/err" || rc=$?
    out="$(cat "$W/out")"
    err="$(cat "$W/err")"
}
nothing_started() { [ ! -e "$RAN" ] && ! tmux ls > /dev/null 2>&1; }
untouched() { [ "$(find "$H" | sort)" = "$before" ] && nothing_started; }
result() { # result <PASS|FAIL> <case>
    echo "$1 $2"
    [ "$1" = PASS ] && return
    failed=1
    echo "exit $rc, ran: $(cat "$RAN" 2> /dev/null | tr '\n' ' ')"
    echo "$out"
    echo "$err"
    diff <(echo "$before") <(find "$H" | sort) || true
}
helps() {
    run "$@"
    if [ "$rc" = 0 ] && [[ "$out" == "usage: orchestra"* ]] && untouched; then
        result PASS "help: $*"
    else
        result FAIL "help: $*"
    fi
}
refuses() {
    run "$@"
    if [ "$rc" = 2 ] && [[ "$err" == *"usage: orchestra"* ]] && untouched; then
        result PASS "refused: $*"
    else
        result FAIL "refused: $*"
    fi
}
# The env file, links or the database may be read or made first.
starts_nothing() {
    run "$@"
    if [ "$rc" != 0 ] && [ "$rc" != 124 ] && [[ "$out$err" == *"usage: orchestra"* ]] && nothing_started; then
        result PASS "starts nothing: $*"
    else
        result FAIL "starts nothing: $*"
    fi
}

for cmd in upgrade watch tmux-setup roi version serve rename send resume interrupt \
    web space remote models cargo-trim spawn task project artifact phase; do
    helps "$cmd" --help
    helps "$cmd" -h
done
helps help
helps --help
helps -h
helps task move --help
helps task worker start --help
helps project status --help

refuses upgrade --x
refuses upgrade x
refuses watch --x
refuses tmux-setup --x
refuses rename a --x
refuses interrupt --x

starts_nothing serve --x
starts_nothing nosuch
starts_nothing task --x
starts_nothing artifact --x
starts_nothing remote-host --help
starts_nothing space add --x 127.0.0.1:8765
starts_nothing space add --x 127.0.0.1:8765 --icon z
starts_nothing task list --head x
starts_nothing remote wake --x

# The fakes do record an upgrade that runs.
run upgrade
if [ "$rc" = 0 ] && grep -qx git "$RAN" && grep -qx cargo "$RAN"; then
    result PASS "a plain upgrade runs git and cargo"
else
    result FAIL "a plain upgrade runs git and cargo"
fi
exit "$failed"
