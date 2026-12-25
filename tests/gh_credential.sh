#!/usr/bin/env bash
# setup/gh.sh: the gh wrapper hands git the token from ~/.orchestra/env, and
# the token goes nowhere else. Uses a fake gh and a temporary HOME.
# Run: tests/gh_credential.sh
set -euo pipefail

SETUP="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/setup/gh.sh"
KEY="credential.https://github.com.helper"

T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
export HOME="$T/home"
unset GH_TOKEN GITHUB_TOKEN GH_PATH GIT_CONFIG_GLOBAL XDG_CONFIG_HOME
export GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0

fail() { echo "FAIL: $*" >&2; exit 1; }

mkdir -p "$T/bin" "$T/real" "$HOME/.orchestra"
cat > "$T/real/gh" <<'EOF'
#!/bin/sh
case "$*" in
  "auth git-credential get")
    [ -n "${GH_TOKEN:-}" ] || exit 1
    echo "username=x-access-token"
    echo "password=$GH_TOKEN"
    ;;
  env)
    echo "GH_PATH=$GH_PATH"
    echo "OTHER=${OTHER_KEY:-}"
    ;;
esac
EOF
chmod 755 "$T/real/gh"
cat > "$HOME/.orchestra/env" <<'EOF'
export GH_TOKEN=fake-token
export OTHER_KEY=fake-other
EOF
# The fake gh comes before any installed one.
export PATH="$T/bin:$T/real:/usr/bin:/bin"

# --- 1 ---
bash "$SETUP" "$T/bin" >/dev/null
out="$(printf 'protocol=https\nhost=github.com\n\n' | git credential fill)" \
  || fail "git credential fill failed"
grep -qxF 'password=fake-token' <<<"$out" || fail "git did not get the token"
echo "ok: credential fill"

# --- 2 ---
git config --global --replace-all "$KEY" "!$T/real/gh auth git-credential"
bash "$SETUP" "$T/bin" >/dev/null
bash "$SETUP" "$T/bin" >/dev/null
git config --global --get-all "$KEY" > "$T/helpers"
printf '\n%s\n' "!$T/bin/gh auth git-credential" | cmp -s - "$T/helpers" \
  || fail "helpers are not an empty one and the wrapper: $(cat "$T/helpers")"
echo "ok: old helper replaced"

# --- 3 ---
out="$("$T/bin/gh" env)"
[ "$out" = "GH_PATH=$T/bin/gh"$'\n'"OTHER=" ] || fail "unexpected environment for gh: $out"
echo "ok: gh gets its own path and no other key"

# --- 4 ---
out="$(grep -rlF fake-token "$T")"
[ "$out" = "$HOME/.orchestra/env" ] || fail "the token is also in: $out"
echo "ok: token is only in the env file"

# --- 5 ---
rm "$HOME/.gitconfig"
git config --global credential.helper store
bash "$SETUP" "$T/bin" >/dev/null
if git config --global --get-all "$KEY" >/dev/null; then
  fail "a helper was added next to the user's own"
fi
echo "ok: other helper kept"

# --- 6 ---
cp "$T/real/gh" "$T/gh.before"
bash "$SETUP" "$T/real" >/dev/null 2>&1 || fail "setup/gh.sh failed on gh's own directory"
cmp -s "$T/gh.before" "$T/real/gh" || fail "the real gh was overwritten"
echo "ok: real gh not overwritten"

# --- 7 ---
mkdir "$T/tools" "$T/empty"
for tool in bash grep git; do ln -s "$(command -v "$tool")" "$T/tools/$tool"; done
out="$(PATH="$T/tools" bash "$SETUP" "$T/empty")" || fail "setup/gh.sh failed without gh"
grep -qF 'gh not found' <<<"$out" || fail "no message about the missing gh: $out"
[ ! -e "$T/empty/gh" ] || fail "a wrapper was created without gh"
echo "ok: no gh"
