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
#!/bin/sh
# Written by orchestra's setup/gh.sh. Agents have no GH_TOKEN: read it from
# ~/.orchestra/env, for gh only.
if [ -z "\${GH_TOKEN:-}\${GITHUB_TOKEN:-}" ] && [ -f "\$HOME/.orchestra/env" ]; then
  GH_TOKEN="\$(. "\$HOME/.orchestra/env" >/dev/null 2>&1; printf %s "\${GH_TOKEN:-\${GITHUB_TOKEN:-}}")"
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
for host in github.com gist.github.com; do
  current="$(git config --global --get-urlmatch credential.helper "https://$host" || true)"
  case "$current" in
    "" | *"gh auth git-credential"*)
      git config --global --replace-all "credential.https://$host.helper" ""
      git config --global --add "credential.https://$host.helper" "!$WRAPPER auth git-credential"
      ;;
    *) echo "git already has a credential helper for $host: left as it is" ;;
  esac
done
echo "gh and git push read GH_TOKEN from ~/.orchestra/env ($WRAPPER)"
