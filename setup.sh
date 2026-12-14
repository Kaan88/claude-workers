#!/usr/bin/env bash
# Setup and update of the Claude Workers Rust bridge on macOS and Linux:
#   curl -fsSL https://raw.githubusercontent.com/Kaan88/claude-workers/main/setup.sh | bash
# Installs Claude Code if missing, builds the Rust workers-bridge binary from source using Cargo,
# installs it into ~/.claude/mcp-servers/workers/workers-bridge, and registers it with Claude Code
# and Claude Desktop.
# Safe to run again: existing worker configuration and env vars are preserved.
set -euo pipefail

REPO="https://github.com/Kaan88/claude-workers"
DIR="$HOME/.claude/mcp-servers/workers"
say() { printf '\033[36m==> %s\033[0m\n' "$*"; }
warn() { printf '\033[33mWARN  %s\033[0m\n' "$*"; }
have() { command -v "$1" >/dev/null 2>&1; }
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"

# 1. Claude Code
if ! have claude; then
  say "Installing Claude Code"
  curl -fsSL https://claude.ai/install.sh | bash
  export PATH="$HOME/.local/bin:$PATH"
fi
have claude && say "Claude Code $(claude --version)" || warn "Claude Code not found on PATH; the bridge is still added to Claude Desktop if present."

# 2. Optional worker runtimes (informational only; no Node.js/npm required)
have opencode && say "OpenCode $(opencode --version)" || warn "OpenCode not found; install it from https://opencode.ai/docs/ if you use OpenCode workers."
have codex && say "Codex CLI $(codex --version) (sign it in once with: codex login)" || warn "Codex CLI not found; install it from https://developers.openai.com/codex/cli if you use Codex workers."

# 3. Source checkout and Rust build
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" 2>/dev/null && pwd || true)"
BRIDGE_BIN=""
if [ -n "$SCRIPT_DIR" ] && [ -x "$SCRIPT_DIR/workers-bridge" ]; then
  BRIDGE_BIN="$SCRIPT_DIR/workers-bridge"
else
  if [ -n "$SCRIPT_DIR" ] && [ -f "$SCRIPT_DIR/bridge/Cargo.toml" ]; then
    SRC_DIR="$SCRIPT_DIR"
  else
    SRC_DIR="$DIR/src"
    if [ -d "$SRC_DIR/.git" ] && have git; then
      say "Updating repository in $SRC_DIR"
      git -C "$SRC_DIR" pull -q --ff-only 2>/dev/null || warn "Could not update repository (local changes or no network); using existing checkout."
    elif have git; then
      say "Cloning Claude Workers into $SRC_DIR"
      mkdir -p "$(dirname "$SRC_DIR")"
      rm -rf "$SRC_DIR"
      git clone -q "$REPO" "$SRC_DIR"
    else
      say "Downloading Claude Workers into $SRC_DIR"
      tmp="$(mktemp -d)"
      curl -fsSL "$REPO/archive/refs/heads/main.tar.gz" | tar -xz -C "$tmp"
      rm -rf "$SRC_DIR"
      mkdir -p "$SRC_DIR"
      cp -R "$tmp"/claude-workers-main/. "$SRC_DIR"/
      rm -rf "$tmp"
    fi
  fi

  if ! have cargo; then
    echo "Rust (cargo) is needed to build workers-bridge on macOS/Linux. Install it from https://rustup.rs and run this again." >&2
    exit 1
  fi
  say "Building workers-bridge (release)"
  cargo build --manifest-path "$SRC_DIR/bridge/Cargo.toml" --release --locked
  if [ -n "${CARGO_TARGET_DIR:-}" ]; then
    BUILT="$CARGO_TARGET_DIR/release/workers-bridge"
  else
    BUILT="$SRC_DIR/bridge/target/release/workers-bridge"
  fi
  [ -x "$BUILT" ] || { echo "Built workers-bridge binary not found at $BUILT." >&2; exit 1; }
  mkdir -p "$DIR"
  cp -f "$BUILT" "$DIR/workers-bridge"
  chmod +x "$DIR/workers-bridge"
  BRIDGE_BIN="$DIR/workers-bridge"
fi

# 4. Register the Rust bridge and optionally add a worker.
say "Registering $BRIDGE_BIN"
if [ -t 1 ] && ( : </dev/tty ) 2>/dev/null; then
  "$BRIDGE_BIN" install --signin </dev/tty
  "$BRIDGE_BIN" cli add --offer </dev/tty ||
    warn "Worker setup did not finish. Run \"$BRIDGE_BIN\" cli add to try again."
else
  "$BRIDGE_BIN" install --skip-smoke </dev/null
fi
