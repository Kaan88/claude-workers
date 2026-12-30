# Claude Workers for Windows

Install the app and its bridge with `claude-workers-setup-<version>.exe`. The app installs per user without administrator rights. A prerequisite installer may request elevation. The app opens to **Connections**. Choose **By worker**, **By agent** or **By model** to see local assignments. Open **Bridge setup** for the bridge version, location, Claude Code registration and available runtimes.

Under **Workers → Worker settings**, **OpenCode MCP** offers configured workers to OpenCode, including OpenCode agents under `oc-` aliases. The bundled server uses `bridge\opencode-v1\workers-bridge.exe` so an older installer cannot replace it with a bridge that ignores the filter. Before downgrading, disable OpenCode MCP and save. Uninstall removes the recognized bundled entry; custom launchers and separately installed copies remain yours to manage.

- **Run bundled setup** registers the bundled `workers-bridge.exe` as `workers` in Claude Code (and Claude Desktop if present), migrating the recognized development-clone and bundled Node registrations while keeping existing `env` settings and `workers.json`. If only Claude Desktop is installed, setup can register the bridge in its existing profile folder.
- Windows setup leaves your gateway settings, keys, and OpenCode configuration files alone during installer registration. Upgrading from 0.5.x removes the known 0.5.1 scripts from the app's `bridge` folder and switches the `workers` registration to `workers-bridge.exe`.
- The installer shows Claude Code as required (no Node.js prerequisite), with OpenCode, Codex CLI, and Git as optional choices. Watch setup progress and review the results page for versions, failure details, and download links.
- The Bridge page checks versions and lets you install or retry one tool at a time. Run Bridge setup once Claude Code is ready. Install and sign in to the runtime you want for your workers. See [worker sign-ins](bridge.md#signing-in-for-workers).
- The app stores `workers-bridge.exe` in `{app}\bridge\` beside its executable and registers that binary directly. Uninstalling the app through Windows Settings runs `workers-bridge.exe uninstall` to remove the `workers` MCP registration while leaving `~/.config/claude-workers/workers.json` intact.

The app grew out of Workers Studio and the Model Gateway desktop app. Gateway credentials and operator settings retain their existing paths. The [design notes](MERGED-DESIGN.md) and [desktop backlog](TODO.md) preserve that work.

## Updates

When it starts, the app asks GitHub whether there is a newer release and, if so, shows a bar with its version and an **Update** button. **Update** downloads the setup, checks its size and SHA-256 and opens it; nothing is installed before that. The setup asks for Claude Code and Claude Desktop to be closed, as described below. **Settings → About** has **Check now** and the switch for the check at start. No account or token is involved. Allow access to GitHub and its release download hosts.

Versions up to 0.8.9 have no update check. Install the next version by hand once.

## Upgrading and recovering on Windows

Finish worker jobs, close every Claude Code session and quit Claude Desktop from the tray. Setup checks for running Claude processes before copying files and again before registration. Choose **Retry** once they have exited or **Cancel** to stop. In silent mode a failed pre-install check returns 7. If Claude reopens after that check, setup can return 42. Close Claude and rerun setup before starting new jobs. Do not run old Node sessions alongside the replacement bridge.

Setup checks all discovered account files before applying changes. A conflicting `workers` entry or malformed file stops registration. Correct the reported file and retry. Only the scripts shipped in the 0.5.1 application folder are retired after successful setup. Your development clone is left in place.

Changed profiles have adjacent `.bak-*` backups. The per-user receipt in `~/.config/claude-workers/bridge-registration.json` records each installed entry. Keep both private because they can contain environment values. Uninstall skips entries that have since changed. Review differences before restoring individual settings from a backup.

Before replacing or removing files, Windows setup asks leftover bridges in this installation to exit. The supervisor can stop an idle OpenCode service once its clients have finished. Close Claude Code and quit Claude Desktop before uninstalling too. If a profile is unreadable or a modified entry still points to the executable being removed, back up and correct the indicated file, then choose **Retry**. **Cancel** leaves the app installed. Silent uninstall returns 1 when a check fails.

### Returning to 0.5.1

Finish jobs, close Claude Code and quit Claude Desktop from the tray. Copy `{app}\bridge\workers-bridge.exe` to a private folder outside the installation, such as `%LOCALAPPDATA%\ClaudeWorkersRollback`. Keep your worker settings, state files, backups and registration receipt.

1. Reinstall [0.5.1 for Windows](https://github.com/Kaan88/claude-workers/releases/tag/v0.5.1) over the current installation. That version requires Node.js. Leave the Rust registrations in place until Node setup succeeds so it can carry forward their environment settings.
2. Run `& "$env:LOCALAPPDATA\ClaudeWorkersRollback\workers-bridge.exe" uninstall` in PowerShell using the saved copy. It skips the entries Node replaced and removes only unchanged entries owned by the Rust receipt.
3. Before reopening Claude, check the primary and every additional account's `.claude.json` and the Claude Desktop configuration. Confirm that each `workers` command runs Node with the correct `server.mjs` and that `env` still includes `WORKERS_TASKS` and your other custom values. Recover missing settings from the private backups.

On Windows, cancelling a worker can stop its entire process tree, including detached grandchildren. Normal completion permits detached processes to continue.

## Pages

| Group | Pages |
|---|---|
| Monitor | Overview, Activity (gateway runs and worker jobs), Log |
| Gateway (optional) | Keys, Usage, Limits, Access, Set up the gateway |
| OpenCode | Models & providers, Agents, Configuration (Context, All settings, Raw JSON) |
| Claude Workers | Workers (with worker sign-ins), Bridge |
| Application | Settings |

Use **Agents → New agent** to start from Implementer, Read-only reviewer, Researcher, or Test runner (Rust/Cargo). **OpenCode agent only** starts a blank Custom agent. The live permission preview shows what the same ordered rules do in read-only worker jobs, edit worker jobs, and interactive OpenCode. Open **Exact permission rules** to inspect or edit the ordered list. Changes use **Apply to draft → Review & save**.

With the inspection presets, read-only jobs can run common inspection commands and other shell commands are blocked. Allowed tests and checks can still write build output.

Find (Ctrl+K) jumps to any page or item.

**OpenCode and Claude Workers pages** edit `~/.config/opencode/opencode.json` (or `.jsonc`;
`OPENCODE_GUI_CONFIG` overrides it) and `~/.config/claude-workers/workers.json`. Edits are staged:
nothing is written until **Save**, which shows what changes in each file, keeps comments and
formatting, backs up the old file, and refuses when the file changed on disk meanwhile (the
change is shown field by field). Secrets are masked in Raw JSON.

## Have a model-gateway server? Connect it

Install the [gateway](../gateway/README.md#install-on-linux) on a Linux machine. In Claude Workers, set the server, user, port, and key file in **Settings**. See [gateway remote configuration](../gateway/docs/gateway.md#a-gateway-on-another-machine---remote).

**Set up the gateway** walks through installing
it on a Linux server: every command can be copied, and with SSH set up each one has a Run button
that runs it on the server, with its output underneath and Stop. Commands that change the server
show exactly what they will run (for a service file that differs from the installed one, the
diff) and ask first. Sign-ins that need typing (`claude`, `codex login`, the web panel's
password) open a terminal with `ssh -t` instead. A key created there is shown once, masked until
Reveal.

- **Connect to OpenCode** adds the gateway's models to OpenCode as a provider, with each model's
  context and output limits. It creates (or reuses) one key named `opencode`, used by both your
  own OpenCode and Claude Workers, keeps it in a file only your Windows account can read
  (`%LOCALAPPDATA%\ModelGateway\credentials`), and puts only a `{file:…}` reference in
  `opencode.json`. A provider that already points at the gateway is updated in place, keeping
  its ID. **Undo connection** removes what it added and revokes the key it created.
- **Create agent** on a gateway model makes an OpenCode agent on it and, optionally, offers it to
  Claude as a worker.
- **Test route** checks the gateway API, an OpenCode subagent and a Claude worker stage by stage.
  A test sends a real request and so uses the model's quota; the app says so before it runs.

## Build the installer

With Rust and Inno Setup installed, run from the repository root:

```powershell
$env:CARGO_TARGET_DIR = 'D:\cw-target'
pwsh -File packaging\inno\build.ps1
```

The script builds both the desktop app (`desktop/Cargo.toml`) and the Rust bridge (`bridge/Cargo.toml`) in release mode and writes `dist\claude-workers-setup-<version>.exe`. It accepts `-OutDir` and `-Iscc`. To build or test the crates independently, use `cargo test --locked --manifest-path desktop/Cargo.toml` or `cargo test --locked --manifest-path bridge/Cargo.toml`. The app compiles the library from the sibling `gateway/` directory. Install the Linux executable on the server with the [gateway installer](../gateway/README.md#install-on-linux).

The former `model-gateway-setup-<version>.exe` packaged the Windows app and gateway command line together. It was built in the gateway repository with `packaging\inno\build.ps1` using Inno Setup 6 or 7 and installed per user. The Claude Workers setup has a new app identity, so Windows can manage it separately from that package.
