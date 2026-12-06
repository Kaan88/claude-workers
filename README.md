# Claude Workers

Have Claude Code hand off code reviews, edits, or research to **workers** running on other models or subscriptions. A worker can use an OpenCode agent, GPT models through Codex with your ChatGPT account, or a Claude Code account. Claude starts the job and can pick up the result while you keep working.

- **Workers bridge** is the MCP server named `workers` inside Claude Code. It starts jobs and returns their results.
- **Claude Workers app** is the Windows interface for adding workers, managing sign-ins, and setting up the bridge.

## Install

**Windows (x64).** Download `claude-workers-setup-<version>.exe` from [Releases](https://github.com/Kaan88/claude-workers/releases), or [build the installer](docs/windows-app.md#build-the-installer). Run it, then open Claude Workers. The installer copies the bridge and registers it with Claude Code if it finds the CLI. If you install Claude Code later, open **Bridge → Run bundled setup** to register it.

**macOS and Linux.** Run this in a terminal to install or update the bridge. The bridge works on its own, and you edit the worker list in a text editor.

```sh
curl -fsSL https://raw.githubusercontent.com/Kaan88/claude-workers/main/setup.sh | bash
```

## Try a worker

1. Sign in to the backend you want to use. For example, install Codex and run `codex login`, or configure an agent and provider in OpenCode.
2. In the Windows app, open **Workers → New worker**, give it a name such as `reviewer`, select its backend, and save. On macOS or Linux, add the worker to `~/.config/claude-workers/workers.json` using the [configuration examples](docs/bridge.md#workers).
3. Start a new Claude Code session. Ask Claude, “Use the `reviewer` worker to review this change. Bring me the findings before editing.”

## Have a model-gateway server? Connect it

[model-gateway](https://github.com/Kaan88/model-gateway) serves the Claude Code and Codex models on a machine you control. In the app, open **Settings** to connect over SSH, then use **Connect to OpenCode** to add the server’s models as a provider. See the [Windows app guide](docs/windows-app.md#have-a-model-gateway-server-connect-it).

## Documentation

- [Bridge reference](docs/bridge.md) for worker configuration, tools, sign-ins, terminal setup, and [migration from earlier versions](docs/bridge.md#renamed-in-400).
- [Windows app guide](docs/windows-app.md) for setup, updates, and the optional gateway pages.
- [Working-mode prompt](WORKING-MODE.md) for choosing when Claude should delegate.
- [Security policy](SECURITY.md) for vulnerability reporting.
