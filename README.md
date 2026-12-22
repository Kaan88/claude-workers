# Claude Workers

**Ask Claude Code to hand a task to another model and bring the answer back to the same chat.** You can keep working while a second model reviews your changes, investigates a failing test, or writes a patch.

[Download for Windows](https://github.com/Kaan88/claude-workers/releases/latest) · [macOS and Linux](#macos-and-linux) · [Configuration guide](docs/configuration.md)

For example, give a Codex worker the name `reviewer`. Then ask Claude Code:

> Have `reviewer` check my uncommitted changes for bugs. Ask for file names, line numbers, and a test that would catch each bug. Don't edit anything.

Claude sends the task to Codex in your project and brings back the findings. You can ask a follow-up in the same worker session or have Claude make the fixes.

![Workers on Windows showing six sample workers, their models, and controls to edit or test each one](docs/screenshots/workers.png)

## What runs where?

A **worker** is a saved name for a model or agent, its instructions, and the permissions you give it. You can set up several workers, such as a read-only reviewer and an editor, and choose between them by name.

- **The Windows app** is where you add workers, manage sign-ins, and check job progress. You still give tasks to Claude Code.
- **The bridge** is the local program that starts jobs and returns results. Claude Code lists it as an MCP server named `workers`. It works without the Windows app, including on macOS and Linux.
- **The optional [Model Gateway](gateway/README.md)** is for a different use case: letting other apps call your models through OpenAI-compatible or Anthropic APIs. You don't need a server or a gateway to use workers.

## Set up your first worker

Start with Claude Code and **one** of the following. Each worker uses the account or provider you configure for it, so its usage counts against that plan or API budget.

| To delegate to… | Set up… |
| --- | --- |
| GPT models | Codex CLI and `codex login` |
| Claude models | Your existing Claude Code sign-in or another Claude account |
| Gemini models | Antigravity CLI (`agy`) and your Antigravity sign-in |
| An OpenCode agent | OpenCode with the agent and its model provider configured |

### Windows

1. Download `claude-workers-setup-<version>.exe` from the [latest release](https://github.com/Kaan88/claude-workers/releases/latest) and run it on Windows x64. For the example above, select **Codex CLI** if you don't have it yet.
2. Open **Bridge setup** in Claude Workers. Check that the bridge is registered with Claude Code, then [sign in to your chosen tool](docs/bridge.md#signing-in-for-workers).
3. Open **Workers → New worker**. Name it `reviewer`, choose Codex and an available model, and set **Worker job access** to **Accept only read-only jobs**. Click **Apply to draft**, then **Review & save**.
4. Start a new Claude Code session in your project and try the review prompt above. Open **Activity** in Claude Workers to follow the job.

The same access setting works with other tools. Here, `gateway-reviewer` uses an OpenCode agent and declines edit requests before the job starts.

![Edit worker dialog with the review-sol OpenCode agent selected and job access limited to read-only jobs](docs/screenshots/edit-worker.png)

### macOS and Linux

With Rust and Cargo installed, run the [setup script](setup.sh) to build and register the bridge. It offers to add a worker if you don't have one yet.

```sh
curl -fsSL https://raw.githubusercontent.com/Kaan88/claude-workers/main/setup.sh | bash
```

If you skipped the picker, here's how to add the same Codex reviewer after signing in:

```sh
~/.claude/mcp-servers/workers/workers-bridge cli add reviewer --runs codex --read-only
~/.claude/mcp-servers/workers/workers-bridge cli list
```

Start a new Claude Code session in your project and ask for the review.

## Learn more

- [Windows app guide](docs/windows-app.md) — setup, updates, troubleshooting, and [building the installer](docs/windows-app.md#build-the-installer).
- [Terminal and JSON configuration](docs/configuration.md) — add workers, choose a default, and run a test job.
- [Bridge reference](docs/bridge.md) — tools, backend-specific permissions, and [migration from older versions](docs/bridge.md#renamed-in-400). Read-only protections vary by backend and network settings.
- [Working-mode prompt](WORKING-MODE.md) — tell Claude when to delegate and when to ask first.
- [Install the optional Gateway on Linux](gateway/README.md#install-on-linux) · [Antigravity terms and limitations](docs/research/antigravity-gateway-terms.md)
- [Security policy](SECURITY.md) · [Release process](docs/release.md)
