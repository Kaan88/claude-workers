#!/usr/bin/env bash
# One-step setup and update of Claude Workers (the bridge) on macOS and Linux:
#   curl -fsSL https://raw.githubusercontent.com/Kaan88/claude-workers/main/setup.sh | bash
# Installs only what is missing: Claude Code, OpenCode, the Codex CLI, Node.js (through Homebrew on macOS) and this bridge. A
# bridge already installed is used where it is (the copy Claude is registered with, else
# ~/.claude/mcp-servers/workers; a git clone is updated). Signs OpenCode in to DeepSeek if it has no key yet
# (the key is typed into OpenCode's own prompt and never passes through this script), then runs install.mjs.
# An installation from before 4.0.0 (in ~/.claude/mcp-servers/opencode-agent, registered as "opencode") is moved to
# the new names by install.mjs: the bridge is installed into the new folder, and the old one is removed there
# unless something still runs from it.
# Safe to run again. WORKERS_UPGRADE=1 also upgrades OpenCode to its latest release.
set -euo pipefail

REPO="https://github.com/Kaan88/claude-workers"
DIR="$HOME/.claude/mcp-servers/workers"
INSTALL_ARGS=()
for arg in "$@"; do
  case "$arg" in
    --rust|--node) INSTALL_ARGS+=("$arg") ;;
  esac
done
say() { printf '\033[36m==> %s\033[0m\n' "$*"; }
warn() { printf '\033[33mWARN  %s\033[0m\n' "$*"; }
have() { command -v "$1" >/dev/null 2>&1; }
export PATH="$HOME/.local/bin:$PATH"
# 1. Node.js
if ! have node; then
  if have brew; then say "Installing Node.js"; brew install node
  else echo "Node.js 18+ is needed: install it (https://nodejs.org or your package manager) and run this again." >&2; exit 1; fi
fi
[ "$(node -p "process.versions.node.split('.')[0]")" -ge 18 ] || { echo "Node.js 18 or newer is needed (found $(node -v))." >&2; exit 1; }
say "Node.js $(node -v)"

# 2. Claude Code
if ! have claude; then
  say "Installing Claude Code"
  curl -fsSL https://claude.ai/install.sh | bash
  export PATH="$HOME/.local/bin:$PATH"
fi
have claude && say "Claude Code $(claude --version)" || warn "Claude Code not found on PATH; the bridge is still added to Claude Desktop."

# 3. OpenCode (a user-owned npm prefix when the global one needs root)
npm_global() {
  if npm install -g "$@"; then return; fi
  warn "global npm install failed; using ~/.npm-global"
  npm config set prefix "$HOME/.npm-global"
  export PATH="$HOME/.npm-global/bin:$PATH"
  npm install -g "$@"
}
if ! have opencode; then
  say "Installing OpenCode"; npm_global @opencode/cli
elif [ "${WORKERS_UPGRADE:-}" = "1" ]; then
  say "Upgrading OpenCode"; npm_global @opencode/cli@latest
fi
have opencode || { echo "OpenCode still not found after installing; open a new terminal and run this again." >&2; exit 1; }
say "OpenCode $(opencode --version)"

# 3b. Codex CLI (for workers that run Codex; optional, so a failure here does not stop the setup)
if ! have codex; then
  say "Installing the Codex CLI"
  npm_global @openai/codex || warn "Codex CLI not installed; only workers that run Codex need it."
fi
have codex && say "Codex CLI $(codex --version) (sign it in once with: codex login)" || warn "Codex CLI not found; workers that run Codex stay unavailable until it is installed."

# 4. The bridge itself: an installed copy is used as it is; only a missing one is installed.
# A copy registered in Claude Code or Claude Desktop is found wherever it lives, not only in $DIR: as "workers"
# first, else under a name of before 4.0.0, unless that is the old install folder, whose place $DIR takes.
registered="$(node - 2>/dev/null <<'EOF' || true
const fs = require("fs"), os = require("os"), p = require("path");
const desktop = process.platform === "win32" ? p.join(process.env.APPDATA || "", "Claude", "claude_desktop_config.json")
  : process.platform === "darwin" ? p.join(os.homedir(), "Library", "Application Support", "Claude", "claude_desktop_config.json")
  : p.join(os.homedir(), ".config", "Claude", "claude_desktop_config.json");
const same = (a, b) => process.platform === "win32" ? p.resolve(a).toLowerCase() === p.resolve(b).toLowerCase() : p.resolve(a) === p.resolve(b);
const before = p.join(os.homedir(), ".claude", "mcp-servers", "opencode-agent");
const found = [];
for (const f of [p.join(os.homedir(), ".claude.json"), desktop]) {
  try {
    const m = JSON.parse(fs.readFileSync(f, "utf8")).mcpServers || {};
    for (const s of [m.workers, m.opencode, m["deepseek-flash"]]) {
      const server = ((s && s.args) || []).find((a) => /server\.mjs$/.test(a))
        || (s && !(s.args && s.args.length) && /workers-bridge(?:\.exe)?$/i.test(s.command || "") ? s.command : null);
      if (server && fs.existsSync(server) && !same(p.dirname(server), before)) found.push([s === m.workers ? 0 : 1, p.dirname(server)]);
    }
  } catch {}
}
found.sort((a, b) => a[0] - b[0]);
if (found.length) console.log(found[0][1]);
EOF
)"
[ -n "$registered" ] && DIR="$registered"

if [ -f "$DIR/server.mjs" ]; then
  if [ -d "$DIR/.git" ] && have git; then
    say "Bridge found in $DIR; updating it"
    git -C "$DIR" pull -q --ff-only 2>/dev/null || warn "Could not update it (local changes, or no network); using it as it is."
  else
    # a copied folder (not a clone) was never updated: make it a clone of the latest version, keeping a backup
    say "Bridge found in $DIR (not a git clone); updating it to the latest version"
    backup="$DIR.old-$(date +%Y%m%d-%H%M%S)"; cp -R "$DIR" "$backup"
    tmp="$(mktemp -d)"
    if have git; then git clone -q "$REPO" "$tmp/b"
    else mkdir -p "$tmp/b" && curl -fsSL "$REPO/archive/refs/heads/main.tar.gz" | tar -xz -C "$tmp/b" --strip-components=1; fi
    [ -f "$tmp/b/server.mjs" ] || { echo "Could not download the bridge; the old copy is unchanged." >&2; exit 1; }
    cp -R "$tmp/b/." "$DIR/"; rm -rf "$tmp"
    say "Updated; the previous copy is in $backup"
  fi
elif have git && [ -z "$(ls -A "$DIR" 2>/dev/null)" ]; then
  say "Installing the bridge into $DIR"
  mkdir -p "$(dirname "$DIR")"
  git clone -q "$REPO" "$DIR"
else
  # no git, or a folder that holds other files but no bridge: add the bridge's files beside them
  say "Installing the bridge into $DIR"
  tmp="$(mktemp -d)"
  curl -fsSL "$REPO/archive/refs/heads/main.tar.gz" | tar -xz -C "$tmp"
  mkdir -p "$DIR"
  cp -R "$tmp"/claude-workers-main/. "$DIR"/
  rm -rf "$tmp"
fi

# 5. Registration, sign-in and smoke test against the worker's actual profile.
say "Registering the bridge"
[ -f "$DIR/install.mjs" ] || { echo "$DIR has no install.mjs (an old copy?); register it by hand or delete the folder and run this again." >&2; exit 1; }
cd "$DIR"
# Piped setup still uses the controlling terminal for the interactive sign-in and picker.
if [ -t 1 ] && ( : </dev/tty ) 2>/dev/null; then
  node install.mjs --signin "${INSTALL_ARGS[@]}" </dev/tty
  if [ -f workers.mjs ]; then
    node workers.mjs add --offer </dev/tty ||
      warn "Worker setup did not finish. Run node workers.mjs add from $DIR to try again."
  fi
else
  node install.mjs "${INSTALL_ARGS[@]}" </dev/null
fi
