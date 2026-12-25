#!/usr/bin/env bash
# install.sh — Install orchestra, an agent orchestration platform for Claude Code,
# Codex and pi (TUI + pi + pi look).
#
# One-liner (public repo):
#   curl -fsSL https://raw.githubusercontent.com/rohansonecha/orchestra/main/install.sh | bash
#
# One-liner (private repo, needs gh auth):
#   curl -fsSL -H "Authorization: Bearer $(gh auth token)" \
#     https://raw.githubusercontent.com/rohansonecha/orchestra/main/install.sh | bash
#
# From a local clone:
#   bash install.sh
#
# Re-running is safe — it updates the repo, rebuilds the TUI, and upgrades
# CLI deps. Config in ~/.orchestra is never overwritten.
#
# Env knobs:
#   ORCHESTRA_HOME     clone location        (default: ~/orchestra)
#   ORCHESTRA_BIN_DIR  where to link `orchestra` (default: /usr/local/bin or ~/.local/bin)
#   ORCHESTRA_REPO     git repo slug         (default: rohansonecha/orchestra)
#   SKIP_DEPS=1        skip dependency installs (just clone + build + link)

set -euo pipefail

# --------------------------------------------------------------------------
# Pretty output
# --------------------------------------------------------------------------
if [ -t 1 ]; then
  BOLD=$'\033[1m'; DIM=$'\033[2m'; RED=$'\033[31m'; GREEN=$'\033[32m'
  YELLOW=$'\033[33m'; CYAN=$'\033[36m'; RESET=$'\033[0m'
else
  BOLD=""; DIM=""; RED=""; GREEN=""; YELLOW=""; CYAN=""; RESET=""
fi

step()  { printf "\n${BOLD}${CYAN}==>${RESET} ${BOLD}%s${RESET}\n" "$*"; }
info()  { printf "    %s\n" "$*"; }
ok()    { printf "    ${GREEN}✓${RESET} %s\n" "$*"; }
warn()  { printf "    ${YELLOW}!${RESET} %s\n" "$*" >&2; }
die()   { printf "\n${RED}error:${RESET} %s\n" "$*" >&2; exit 1; }

need_cmd() { command -v "$1" >/dev/null 2>&1; }

# --------------------------------------------------------------------------
# Config
# --------------------------------------------------------------------------
ORCHESTRA_HOME="${ORCHESTRA_HOME:-$HOME/orchestra}"
ORCHESTRA_REPO="${ORCHESTRA_REPO:-rohansonecha/orchestra}"
SKIP_DEPS="${SKIP_DEPS:-0}"

OS="$(uname -s)"   # Darwin | Linux
ARCH="$(uname -m)" # arm64 | x86_64

printf "${BOLD}orchestra installer${RESET} ${DIM}(%s/%s)${RESET}\n" "$OS" "$ARCH"

# --------------------------------------------------------------------------
# Are we running from inside a clone, or standalone (curl | bash)?
# --------------------------------------------------------------------------
SCRIPT_DIR=""
if [ -n "${BASH_SOURCE[0]:-}" ] && [ "${BASH_SOURCE[0]}" != "bash" ] \
   && [ "${BASH_SOURCE[0]}" != "-bash" ] && [ -e "${BASH_SOURCE[0]}" ]; then
  SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fi

IN_CLONE=0
if [ -n "$SCRIPT_DIR" ] && [ -f "$SCRIPT_DIR/tui/Cargo.toml" ]; then
  IN_CLONE=1
  ORCHESTRA_HOME="$SCRIPT_DIR"
  info "Running from local clone: $ORCHESTRA_HOME"
fi

# --------------------------------------------------------------------------
# Dependencies
# --------------------------------------------------------------------------
install_node() {
  if [ "$OS" = "Darwin" ]; then
    if need_cmd brew; then
      brew install node
    else
      die "Node.js missing and Homebrew not found. Install Node 24+: https://nodejs.org"
    fi
  else
    curl -fsSL https://deb.nodesource.com/setup_24.x | sudo -E bash -
    sudo apt-get install -y nodejs
  fi
}

# npm -g, using sudo only when needed AND non-interactive.
npm_global() {
  if npm install -g "$@" 2>/dev/null; then
    return 0
  fi
  if sudo -n true 2>/dev/null; then
    sudo npm install -g "$@"
  else
    return 1
  fi
}

# pi requires Node >=22.19.
node_ok_for_pi() {
  local major minor
  major="$(node -p 'process.versions.node.split(".")[0]')"
  minor="$(node -p 'process.versions.node.split(".")[1]')"
  [ "$major" -gt 22 ] || { [ "$major" = "22" ] && [ "$minor" -ge 19 ]; }
}

install_rust() {
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
  # shellcheck disable=SC1091
  source "$HOME/.cargo/env"
}

if [ "$SKIP_DEPS" != "1" ]; then
  step "Checking dependencies"

  need_cmd git || die "git is required. On macOS: xcode-select --install"
  ok "git"

  if ! need_cmd node; then
    info "Installing Node.js 24..."
    install_node
  fi
  node_ok_for_pi \
    || die "Node $(node --version) is too old: pi needs Node 22.19 or newer (24 recommended). Upgrade Node, then re-run this installer."
  ok "node $(node --version)"

  if ! need_cmd tmux; then
    info "Installing tmux..."
    if [ "$OS" = "Darwin" ]; then
      need_cmd brew && brew install tmux || die "tmux missing and no Homebrew. Install tmux manually."
    else
      sudo apt-get install -y tmux
    fi
  fi
  ok "tmux"

  if ! need_cmd cargo; then
    info "Installing Rust (rustup)..."
    install_rust
  else
    # shellcheck disable=SC1091
    [ -f "$HOME/.cargo/env" ] && source "$HOME/.cargo/env" || true
  fi
  ok "rust $(rustc --version | awk '{print $2}')"

  if ! need_cmd pi; then
    info "Installing pi coding agent..."
    npm_global --ignore-scripts @earendil-works/pi-coding-agent \
      || die "pi install failed (npm global not writable and no passwordless sudo)"
  fi
  ok "pi"
else
  step "Skipping dependency installs (SKIP_DEPS=1)"
  # shellcheck disable=SC1091
  [ -f "$HOME/.cargo/env" ] && source "$HOME/.cargo/env" || true
fi

# --------------------------------------------------------------------------
# Clone or update the repo
# --------------------------------------------------------------------------
# Earlier versions of this script cloned with the GitHub token in the remote
# URL, which left it in .git/config. Remove it from the clone's remotes.
strip_url_tokens() {
  local key url urls user clean found write
  local login='^(https?://)([^/@]*)@(github\.com/.*)$'
  local token='(:|^gh[a-z]_|^github_pat_)' # user:password, or only a token
  [ -e "$ORCHESTRA_HOME/.git" ] || return 0
  while IFS= read -r key; do
    urls=()
    found=0
    while IFS= read -r url; do
      if [[ "$url" =~ $login ]]; then
        user="${BASH_REMATCH[2]}"
        clean="${BASH_REMATCH[1]}${BASH_REMATCH[3]}"
        if [[ "$user" =~ $token ]]; then
          url="$clean"
          found=1
        fi
      fi
      urls+=("$url")
    done < <(git -C "$ORCHESTRA_HOME" config --local --get-all "$key")
    [ "$found" = "1" ] || continue
    # A remote can have several URLs: the first write replaces them all.
    write="--replace-all"
    for url in "${urls[@]}"; do
      git -C "$ORCHESTRA_HOME" config --local "$write" "$key" "$url" \
        || die "Could not remove the GitHub token from $key in $ORCHESTRA_HOME"
      write="--add"
    done
    warn "removed a GitHub token from $key in the git config of $ORCHESTRA_HOME; revoke the token if others could read that file"
  done < <(git -C "$ORCHESTRA_HOME" config --local --name-only --get-regexp '^remote\..*\.(url|pushurl)$' | sort -u)
}

# git before 2.28 also wrote the clone URL, with the token, to the reflog.
strip_log_tokens() {
  local dir file clean
  [ -e "$ORCHESTRA_HOME/.git" ] || return 0
  dir="$(cd "$ORCHESTRA_HOME" && cd "$(git rev-parse --git-common-dir)" && pwd)" || return 0
  [ -d "$dir/logs" ] || return 0
  while IFS= read -r file; do
    clean="$(sed -E 's#(clone: from https?://)[^/@ ]*@(github\.com/)#\1\2#' "$file")"
    printf '%s\n' "$clean" > "$file" || die "Could not remove the GitHub token from $file"
    warn "removed a GitHub token from $file; revoke the token if others could read that file"
  done < <(grep -rlE 'clone: from https?://[^/@ ]*:[^/@ ]*@github\.com/' "$dir/logs")
}

# git with $token as the password for github.com. It is passed in the
# environment, so it is not in .git/config, the arguments or a stored login:
# the empty helper drops the configured ones, which git would tell to save it.
git_with_token() {
  if [ -z "$token" ]; then
    git "$@"
    return
  fi
  # shellcheck disable=SC2016 # expanded by the shell that git starts
  ORCHESTRA_CLONE_TOKEN="$token" git \
    -c credential.https://github.com.helper= \
    -c credential.https://github.com.helper='!f() { [ "$1" != get ] || printf "username=x-access-token\npassword=%s\n" "$ORCHESTRA_CLONE_TOKEN"; }; f' \
    "$@"
}

strip_url_tokens
strip_log_tokens

if [ "$IN_CLONE" = "0" ]; then
  step "Fetching orchestra repo → $ORCHESTRA_HOME"

  # For private repos: a token, or else an SSH key.
  clone_url="https://github.com/${ORCHESTRA_REPO}.git"
  token="${GITHUB_TOKEN:-}"
  if [ -z "$token" ] && need_cmd gh; then
    token="$(gh auth token 2>/dev/null || true)"
  fi
  if [ -z "$token" ] && { [ -e "$HOME/.ssh/id_ed25519" ] || [ -e "$HOME/.ssh/id_rsa" ]; }; then
    clone_url="git@github.com:${ORCHESTRA_REPO}.git"
  fi

  if [ -d "$ORCHESTRA_HOME/.git" ]; then
    info "Repo exists — pulling latest"
    git_with_token -C "$ORCHESTRA_HOME" pull --rebase --autostash || warn "git pull failed; continuing with existing checkout"
  else
    git_with_token clone "$clone_url" "$ORCHESTRA_HOME" || die "Clone failed. For a private repo, set GITHUB_TOKEN or run 'gh auth login'."
  fi
  ok "$(git -C "$ORCHESTRA_HOME" log -1 --format='%h %s')"
fi

# --------------------------------------------------------------------------
# Build the TUI
# --------------------------------------------------------------------------
step "Building orchestra"
cargo build --release --manifest-path "$ORCHESTRA_HOME/tui/Cargo.toml"
TUI_BIN="$ORCHESTRA_HOME/tui/target/release/orchestra"
[ -x "$TUI_BIN" ] || die "Build succeeded but $TUI_BIN missing?"
ok "built $TUI_BIN"

# --------------------------------------------------------------------------
# Link onto PATH
# --------------------------------------------------------------------------
step "Installing 'orchestra' command"
BIN_DIR="${ORCHESTRA_BIN_DIR:-}"
if [ -z "$BIN_DIR" ]; then
  if [ -w /usr/local/bin ]; then
    BIN_DIR="/usr/local/bin"
  elif [ -w /opt/homebrew/bin ]; then
    BIN_DIR="/opt/homebrew/bin"
  elif sudo -n true 2>/dev/null; then
    BIN_DIR="/usr/local/bin"
  else
    BIN_DIR="$HOME/.local/bin"
  fi
fi
mkdir -p "$BIN_DIR"
if [ "$BIN_DIR" = "/usr/local/bin" ] && [ ! -w "$BIN_DIR" ]; then
  sudo ln -sf "$TUI_BIN" "$BIN_DIR/orchestra"
else
  ln -sf "$TUI_BIN" "$BIN_DIR/orchestra"
fi
ok "linked $BIN_DIR/orchestra → $TUI_BIN"

case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *) warn "$BIN_DIR is not on your PATH — add it to your shell profile" ;;
esac

# --------------------------------------------------------------------------
# Bootstrap config (never overwrite existing)
# --------------------------------------------------------------------------
step "Bootstrapping config"
mkdir -p "$HOME/.orchestra"

if [ ! -f "$HOME/.orchestra/env" ]; then
  cp "$ORCHESTRA_HOME/env.example" "$HOME/.orchestra/env"
  ok "created ~/.orchestra/env from env.example"
else
  ok "~/.orchestra/env already exists — left untouched"
fi

[ -L "$HOME/.orchestra/skills" ] || ln -sfn "$ORCHESTRA_HOME/skills" "$HOME/.orchestra/skills"
ok "~/.orchestra/skills → $ORCHESTRA_HOME/skills"

# gh and git push in agent sessions, which do not get GH_TOKEN.
bash "$ORCHESTRA_HOME/setup/gh.sh" "$BIN_DIR" | while IFS= read -r line; do info "$line"; done \
  || warn "could not set up gh for agent sessions"

# pi look and feel, matching Claude Code: tool calls rendered like Claude's
# (extension), Claude's light/dark palettes (themes), reasoning hidden and a
# quiet startup. Existing pi settings are kept; only missing keys are added.
mkdir -p "$HOME/.pi/agent/extensions" "$HOME/.pi/agent/themes"
ln -sfn "$ORCHESTRA_HOME/pi/extensions/claude-look.ts" "$HOME/.pi/agent/extensions/claude-look.ts"
ln -sfn "$ORCHESTRA_HOME/pi/extensions/image-limit.js" "$HOME/.pi/agent/extensions/image-limit.js"
ln -sfn "$ORCHESTRA_HOME/pi/themes/orchestra-light.json" "$HOME/.pi/agent/themes/orchestra-light.json"
ln -sfn "$ORCHESTRA_HOME/pi/themes/orchestra-dark.json" "$HOME/.pi/agent/themes/orchestra-dark.json"
python3 - "$HOME/.pi/agent/settings.json" <<'PY' || warn "could not update pi settings"
import json, os, sys
p = sys.argv[1]
s = json.load(open(p)) if os.path.exists(p) else {}
for k, v in {"theme": "orchestra-light", "hideThinkingBlock": True, "quietStartup": True, "collapseChangelog": True}.items():
    s.setdefault(k, v)
json.dump(s, open(p, "w"), indent=2)
PY
ok "pi: claude-look and image-limit extensions, orchestra themes, quiet settings"

# --------------------------------------------------------------------------
# Done
# --------------------------------------------------------------------------
step "Verifying"
"$BIN_DIR/orchestra" version >/dev/null 2>&1 \
  || warn "binary exists but 'orchestra version' failed"
ok "orchestra installed"

cat <<EOF

${BOLD}${GREEN}Done!${RESET} Next steps:

  1. Fill in secrets:        ${CYAN}\$EDITOR ~/.orchestra/env${RESET}
  2. Add pi model config:    ${CYAN}cp $ORCHESTRA_HOME/pi/models.json.example ~/.pi/agent/models.json${RESET} ${DIM}(edit host)${RESET}
  3. Run the TUI:            ${CYAN}orchestra${RESET}

${DIM}Docs: https://github.com/${ORCHESTRA_REPO}${RESET}
EOF
