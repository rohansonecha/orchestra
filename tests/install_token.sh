#!/usr/bin/env bash
# install.sh: a GitHub token is used to clone and pull, but is never written to
# disk or passed as an argument, and one left in a remote URL is removed.
# Uses a fake token, a temporary HOME and a local repo in place of github.com.
# Run: tests/install_token.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CLEAN="https://github.com/rohansonecha/orchestra.git"
TOKEN="ghp_faketoken"
LEAKED="https://x-access-token:$TOKEN@github.com/rohansonecha/orchestra.git"

source "$ROOT/tests/lib/tmp.sh"
T="$(orch_test_mktemp)"
trap 'rm -rf "$T"' EXIT
export HOME="$T/home"
unset GH_TOKEN GITHUB_TOKEN GH_PATH GIT_CONFIG_GLOBAL XDG_CONFIG_HOME ORCHESTRA_REPO
export GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0
export https_proxy="http://127.0.0.1:1" # never reach the real github.com
export SKIP_DEPS=1 ORCHESTRA_HOME="$T/clone" ORCHESTRA_BIN_DIR="$T/bin"

fail() { echo "FAIL: $*" >&2; exit 1; }

# --- a small orchestra repo, which git uses for github.com ---
mkdir -p "$HOME" "$T/bin" "$T/fake" "$T/src/tui" "$T/src/setup" "$T/src/skills"
touch "$T/src/tui/Cargo.toml" "$T/src/env.example" "$T/src/skills/none.md"
cp "$ROOT/setup/gh.sh" "$T/src/setup/"
cp "$ROOT/install.sh" "$T/src/"
cp "$ROOT/install.sh" "$T/install.sh"
git -C "$T/src" init -q
git -C "$T/src" add -A
git -C "$T/src" -c user.name=test -c user.email=test@example.com commit -qm "test repo"
git clone -q --bare "$T/src" "$T/remote/rohansonecha/orchestra.git"
git config --global "url.$T/remote/.insteadOf" "https://github.com/"
git config --global credential.helper store # must not be given the token

# --- fake commands ---
REAL_GIT="$(command -v git)"
# Logs its arguments. For clone and pull, also asks git which login it would
# send to github.com with the same -c options.
cat > "$T/fake/git" <<SH
#!/usr/bin/env bash
echo "\$*" >> "$T/git.args"
opts=()
args=("\$@")
while [ "\${1:-}" = "-c" ]; do opts+=(-c "\$2"); shift 2; done
case " \$* " in *" clone "*|*" pull "*)
  printf 'protocol=https\nhost=github.com\n\n' | "$REAL_GIT" "\${opts[@]}" credential fill > "$T/login" 2>/dev/null || true
  # What git does after a login that worked: offer it to the helpers to save.
  "$REAL_GIT" "\${opts[@]}" credential approve < "$T/login" || true ;;
esac
exec "$REAL_GIT" "\${args[@]}"
SH
cat > "$T/fake/gh" <<'SH'
#!/bin/sh
[ "$*" != "auth token" ] || printf '%s\n' "$FAKE_GH_TOKEN"
[ -n "$FAKE_GH_TOKEN" ]
SH
cat > "$T/fake/cargo" <<SH
#!/bin/sh
mkdir -p "$T/clone/tui/target/release"
printf '#!/bin/sh\n' > "$T/clone/tui/target/release/orchestra"
chmod 755 "$T/clone/tui/target/release/orchestra"
SH
chmod 755 "$T/fake/"*
export FAKE_GH_TOKEN=""
export PATH="$T/fake:$PATH"

# install <script>: run it, and check that the token is in no output,
# argument or file.
install() {
  rm -f "$T/login" "$T/git.args"
  bash "$1" > "$T/out" 2>&1 || fail "$1 failed: $(sed "s/$TOKEN/<token>/g" "$T/out")"
  rm -f "$T/login.checked"
  [ ! -e "$T/login" ] || mv "$T/login" "$T/login.checked"
  local found
  found="$(grep -rlF "$TOKEN" "$T" --exclude=login.checked || true)"
  [ -z "$found" ] || fail "the token is in: $found"
}
sent_token() { grep -qxF "password=$TOKEN" "$T/login.checked"; }
urls() { "$REAL_GIT" -C "$T/clone" config --local --get-all "$1"; }

# --- 1 ---
GITHUB_TOKEN="$TOKEN" install "$T/install.sh"
sent_token || fail "clone did not use GITHUB_TOKEN"
[ "$(urls remote.origin.url)" = "$CLEAN" ] || fail "unexpected remote URL after a clone"
echo "ok: clone with GITHUB_TOKEN"

# --- 2 ---
rm -rf "$T/clone"
FAKE_GH_TOKEN="$TOKEN" install "$T/install.sh"
sent_token || fail "clone did not use gh's token"
[ "$(urls remote.origin.url)" = "$CLEAN" ] || fail "unexpected remote URL after a clone"
echo "ok: clone with gh's token"

# --- 3 ---
git -C "$T/clone" config remote.origin.url "$LEAKED"
GITHUB_TOKEN="$TOKEN" install "$T/install.sh"
sent_token || fail "pull did not use GITHUB_TOKEN"
[ "$(urls remote.origin.url)" = "$CLEAN" ] || fail "the token was not removed from the remote URL"
grep -qF "removed a GitHub token from remote.origin.url" "$T/out" || fail "no message about the removed token"
if grep -qF "git pull failed" "$T/out"; then fail "pull failed after the token was removed"; fi
echo "ok: token removed from an existing clone, then pull"

# --- 4 ---
git -C "$T/clone" config remote.origin.url "$LEAKED"
install "$T/clone/install.sh"
[ "$(urls remote.origin.url)" = "$CLEAN" ] || fail "the token was not removed when run from the clone"
echo "ok: token removed when run from the clone"

# --- 5 ---
git -C "$T/clone" config remote.origin.pushurl "https://$TOKEN@github.com/a/b.git"
git -C "$T/clone" config --add remote.origin.pushurl "git@github.com:a/b.git"
git -C "$T/clone" config remote.fork.url "https://alice:$TOKEN@github.com/alice/b.git"
install "$T/clone/install.sh"
[ "$(urls remote.origin.pushurl)" = "https://github.com/a/b.git"$'\n'"git@github.com:a/b.git" ] \
  || fail "unexpected push URLs"
[ "$(urls remote.fork.url)" = "https://github.com/alice/b.git" ] || fail "unexpected URL of the second remote"
echo "ok: push URLs and other remotes"

# --- 6 ---
git -C "$T/clone" config --unset-all remote.origin.pushurl
git -C "$T/clone" config remote.fork.url "https://alice@github.com/alice/b.git"
git -C "$T/clone" config remote.mirror.url "https://bob:secret@git.example.com/b.git"
cp "$T/clone/.git/config" "$T/config.before"
install "$T/clone/install.sh"
cmp -s "$T/config.before" "$T/clone/.git/config" || fail "a git config without a GitHub token was changed"
if grep -qF "removed a GitHub token" "$T/out"; then fail "reports a token that was not there"; fi
echo "ok: other URLs are left as they are"

# --- 7 ---
rm -rf "$T/clone"
install "$T/install.sh"
[ "$(urls remote.origin.url)" = "$CLEAN" ] || fail "unexpected remote URL after a clone without a token"
echo "ok: clone without a token"

# --- 8 ---
log="$T/clone/.git/logs/HEAD"
cp "$log" "$T/log.before"
sed "s#\(	clone: from \).*#\1$LEAKED#" "$T/log.before" > "$log"
grep -qF "clone: from $LEAKED" "$log" || fail "the test did not put the token in the reflog"
install "$T/clone/install.sh"
grep -qF "clone: from $CLEAN" "$log" || fail "unexpected clone message in the reflog"
[ "$(wc -l < "$log")" = "$(wc -l < "$T/log.before")" ] || fail "the reflog has another number of lines"
git -C "$T/clone" reflog > "$T/reflog" || fail "git cannot read the reflog"
grep -qF "clone: from $CLEAN" "$T/reflog" || fail "git does not show the clone in the reflog"
echo "ok: token removed from the reflog"
