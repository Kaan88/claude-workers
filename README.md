# Claude Workers

Have Claude Code hand off code reviews, edits, or research to **workers** running on other models or subscriptions. A worker can use an OpenCode agent, GPT models through Codex with your ChatGPT account, or a Claude Code account. Claude starts the job and can pick up the result while you keep working.

- **Workers bridge** is the MCP server named `workers` inside Claude Code. It starts jobs and returns their results.
- **Claude Workers app** is the Windows interface for adding workers, managing sign-ins, and setting up the bridge.

The **Node.js bridge has been retired**. Use the native Rust bridge included in the Windows installer or built by `setup.sh` on macOS and Linux. Node.js is still used for development tests.

## What you need

- **Claude Code** hosts the `workers` MCP bridge (no Node.js required).
- **OpenCode** runs workers that use OpenCode agents.
- **Codex CLI** runs GPT workers using your Codex sign-in.
- **Antigravity CLI (`agy`)** runs Gemini workers using your Antigravity plan.
- **Claude Code accounts** supply the logins or subscriptions for Claude workers. Use your existing login or configure another account.
- **Gateway (optional, Linux server).** [Install model-gateway](gateway/README.md#install-on-linux) to serve Claude Code and Codex models to OpenCode and other clients.

## Install

**Windows (x64).** Download `claude-workers-setup-<version>.exe` from [Releases](https://github.com/Kaan88/claude-workers/releases), or [build the installer](docs/windows-app.md#build-the-installer). On **What to install**, select the optional tools you want. Setup checks versions and reports any fixes. Open **Bridge setup** in the app to install or retry a tool and register the bridge.

**macOS and Linux.** Run this in a terminal to build (with Rust/Cargo) and install the Rust bridge. The bridge works on its own, with a guided terminal setup for adding workers.

```sh
curl -fsSL https://raw.githubusercontent.com/Kaan88/claude-workers/main/setup.sh | bash
```

## Try a worker

1. Sign in to the backend you want to use. For example, install Codex and run `codex login`, or configure an agent and provider in OpenCode.
2. In the Windows app, open **Workers → New worker**, give it a name such as `reviewer`, select its backend, and save. With the terminal on any OS, run `workers-bridge cli add` (`workers-bridge.exe cli add` on Windows) from the bridge folder. See the [configuration guide](docs/configuration.md).
3. Start a new Claude Code session. Ask Claude, “Use the `reviewer` worker to review this change. Bring me the findings before editing.”

## Documentation

- [Terminal and JSON configuration](docs/configuration.md) for the worker picker, copy-paste examples, and real test jobs.
- [Bridge reference](docs/bridge.md) for worker configuration, tools, sign-ins, terminal setup, and [migration from earlier versions](docs/bridge.md#renamed-in-400).
- [Windows app guide](docs/windows-app.md) for setup, updates, and the optional gateway pages.
- [Working-mode prompt](WORKING-MODE.md) for choosing when Claude should delegate.
- [Windows release process](docs/release.md) for building and publishing the installer and Hub assets.
- [Security policy](SECURITY.md) for vulnerability reporting.
