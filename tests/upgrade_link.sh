#!/bin/bash
# tests/upgrade_link.sh — `orchestra upgrade` repoints an `orchestra` link on
# PATH only if it points into the install being upgraded: an upgrade in a temp
# HOME leaves the machine's own command alone. git and cargo are fakes.
# Runs on a private tmux server and a temp HOME (tests/lib/tmux-isolation.sh).
#   bash tests/upgrade_link.sh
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
H="$W/home" # HOME of the upgrade
REAL="$W/real/orchestra/tui/target/release/orchestra" # another install
NEW="$H/orchestra/tui/target/release/orchestra"       # what the upgrade builds
OLD="$NEW-tui"                                        # its name before
LINK="$W/sysbin/orchestra"
mkdir -p "$(dirname "$REAL")" "$H/orchestra/tui" "$H/.cargo" "$H/.orchestra" "$W/fake" "$W/sysbin"
touch "$REAL" "$H/.cargo/env"
for cmd in git cargo; do
    printf '#!/bin/sh\nexit 0\n' > "$W/fake/$cmd"
    chmod +x "$W/fake/$cmd"
done

upgrade() { HOME="$H" PATH="$W/fake:$PATH" ORCHESTRA_BIN_DIR="$W/sysbin" "$BIN" upgrade 2>&1; }
failed=0
check() { # check <case> <link> <target it must have> [text the output must have]
    local now; now="$(readlink "$2" || true)"
    if [ "$rc" = 0 ] && [ "$now" = "$3" ] && [[ "$out" == *"${4:-}"* ]]; then
        echo "PASS $1"
    else
        failed=1
        echo "FAIL $1: exit $rc, $2 -> $now, expected $3 and output with '${4:-}':"
        echo "$out"
    fi
}

rc=0
ln -s "$OLD" "$LINK"
out="$(upgrade)" || rc=$?
[ "$rc" = 1 ] && rc=0 || rc="$rc, not 1" # there is nothing to run
check "no new binary: the link stays" "$LINK" "$OLD" "links left as they were"

mkdir -p "$(dirname "$NEW")"
touch "$NEW"
rc=0
ln -sfn "$REAL" "$LINK"
out="$(upgrade)" || rc=$?
check "a link into another install stays" "$LINK" "$REAL" "Left "

rc=0
ln -sfn "$OLD" "$LINK"
out="$(upgrade)" || rc=$?
check "a link into this install is repointed" "$LINK" "$NEW"

rc=0
rm "$LINK"
out="$(upgrade)" || rc=$?
check "no link: none is made" "$LINK" ""
[ ! -e "$LINK" ] || { failed=1; echo "FAIL a file was made at $LINK"; }

# A program that is no orchestra: on the port of a server that ran here once,
# and on the default port. That one is taken only in CI; on a developer's
# machine the real server has it.
listen() { # listen <port>: 0 picks one
    rm -f "$W/port"
    python3 -c "
import socket, sys, time
s = socket.socket(); s.bind(('127.0.0.1', int(sys.argv[1]))); s.listen(50)
print(s.getsockname()[1], flush=True)
time.sleep(60)" "$1" > "$W/port" &
    for _ in $(seq 50); do [ ! -s "$W/port" ] || return 0; sleep 0.1; done
    return 1
}
OLD_SERVER="runs an old build that cannot switch by itself"
listen 0
cp "$W/port" "$H/.orchestra/web-port"
rc=0
out="$(upgrade)" || rc=$?
if [ "$rc" = 1 ] && [[ "$out" == *"$OLD_SERVER"* ]]; then
    echo "PASS an old web server is reported"
else
    failed=1; echo "FAIL an old web server is reported: exit $rc:"; echo "$out"
fi
rm "$H/.orchestra/web-port"
[ "${GITHUB_ACTIONS:-}" != true ] || listen 8420
rc=0
out="$(upgrade)" || rc=$?
if [ "$rc" = 0 ] && [[ "$out" != *"$OLD_SERVER"* ]]; then
    echo "PASS where none ever ran, the default port is left alone"
else
    failed=1; echo "FAIL where none ever ran, the default port is left alone: exit $rc:"; echo "$out"
fi

# Not on a developer's machine: if this ever fails, it has replaced the real
# command. ORCHESTRA_TMUX_SOCKET stays set, so the real tmux server is not used.
if [ "${GITHUB_ACTIONS:-}" = true ]; then
    SYS=/usr/local/bin/orchestra
    before="$(readlink "$SYS" || true)"
    [ -n "$before" ] || { failed=1; echo "FAIL no $SYS link (.github/workflows/ci.yml makes it)"; }
    rc=0
    out="$(env -u ORCHESTRA_BIN_DIR HOME="$H" PATH="$W/fake:$PATH" "$BIN" upgrade 2>&1)" || rc=$?
    check "the system link stays, in test mode" "$SYS" "$before"
    rc=0
    out="$(env -u ORCHESTRA_BIN_DIR -u ORCHESTRA_TEST HOME="$H" PATH="$W/fake:$PATH" "$BIN" upgrade 2>&1)" || rc=$?
    check "the system link stays, outside test mode" "$SYS" "$before" "Left $SYS alone"
fi
exit "$failed"
