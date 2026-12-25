#!/usr/bin/env bash
# setup/gh.sh <bin dir>: let agent sessions use gh and push to GitHub.
#
# Agents do not get GH_TOKEN (tui/src/agent_env.rs). This installs a gh wrapper
# in <bin dir> that reads it from ~/.orchestra/env on each call, and makes the
# wrapper git's credential helper. The token is never written anywhere else.
# install.sh runs this; running it again is safe.
set -euo pipefail

BIN_DIR="${1:?usage: setup/gh.sh <bin dir>}"
WRAPPER="$BIN_DIR/gh"

# The real gh: the first one on PATH that is not a wrapper.
REAL_GH=""
while IFS= read -r candidate; do
  if ! grep -qF '.orchestra/env' "$candidate"; then
    REAL_GH="$candidate"
    break
  fi
done < <(type -aP gh)

if [ -z "$REAL_GH" ]; then
  echo "gh not found: install it and re-run install.sh so that agents can push to GitHub"
  exit 0
fi
if [ -e "$WRAPPER" ] && ! grep -qF '.orchestra/env' "$WRAPPER"; then
  echo "$WRAPPER is gh itself, so agents get no GH_TOKEN: use 'gh auth login', or set ORCHESTRA_BIN_DIR to another directory" >&2
  exit 0
fi

SUDO=""
[ -w "$BIN_DIR" ] || SUDO="sudo"
tmp="$(mktemp)"
trap 'rm -f "$tmp"' EXIT
cat > "$tmp" <<EOF
#!/usr/bin/env bash
# Written by orchestra's setup/gh.sh. Agents have no GH_TOKEN: read it from
# ~/.orchestra/env, for gh only. ORCHESTRA_GH_WRAPPER: that file may call gh.
if [ -z "\${GH_TOKEN:-}\${GITHUB_TOKEN:-}\${ORCHESTRA_GH_WRAPPER:-}" ] && [ -f "\$HOME/.orchestra/env" ]; then
  GH_TOKEN="\$(export ORCHESTRA_GH_WRAPPER=1; . "\$HOME/.orchestra/env" >/dev/null 2>&1; printf %s "\${GH_TOKEN:-\${GITHUB_TOKEN:-}}")"
  if [ -n "\$GH_TOKEN" ]; then export GH_TOKEN; else unset GH_TOKEN; fi
fi
# gh writes this path into git config (gh auth setup-git).
export GH_PATH="$WRAPPER"
exec "$REAL_GH" "\$@"
EOF
# Replace it in one step: running sessions may be calling it.
$SUDO cp "$tmp" "$WRAPPER.new"
$SUDO chmod 755 "$WRAPPER.new"
$SUDO mv -f "$WRAPPER.new" "$WRAPPER"

# Same entries as `gh auth setup-git`, which needs a login first. The empty
# helper drops the ones configured before it.
push=" and git push"
for host in github.com gist.github.com; do
  key="credential.https://$host.helper"
  configured="$(git config --global --get-all "$key" || git config --global --get-all credential.helper || true)"
  if grep -qvE '^$|gh auth git-credential' <<<"$configured"; then
    echo "git already has a credential helper for $host: left as it is"
    push=""
  else
    git config --global --replace-all "$key" ""
    git config --global --add "$key" "!$WRAPPER auth git-credential"
  fi
done
if [ "$(type -P gh)" != "$WRAPPER" ]; then
  echo "$BIN_DIR must come before $(dirname "$REAL_GH") on PATH, or agents run gh without GH_TOKEN" >&2
fi
echo "gh$push read GH_TOKEN from ~/.orchestra/env ($WRAPPER)"
