# Claude Workers for Windows

Install the app and its bridge with `claude-workers-setup-<version>.exe`. The app installs per user without administrator rights. A prerequisite installer may request elevation. The app opens to **Bridge**, where you can see the bridge version, location, Claude Code registration, and available runtimes.

- **Run bundled setup** registers the bundled `workers-bridge.exe` as `workers` in Claude Code (and Claude Desktop if present), replacing any earlier Node.js registration while keeping existing `env` settings and `workers.json`. If Claude Code is missing, the app shows how to complete registration once you install it.
- Windows setup leaves your gateway settings, keys, and OpenCode configuration files alone during installer registration. Upgrading from 0.5.x removes old `.mjs` files from the app's `bridge` folder and switches the `workers` registration to `workers-bridge.exe`.
- The installer shows Claude Code as required (no Node.js prerequisite), with OpenCode, Codex CLI, and Git as optional choices. Watch setup progress and review the results page for versions, failure details, and download links.
- The Bridge page checks versions and lets you install or retry one tool at a time. Run Bridge setup once Claude Code is ready. Install and sign in to the runtime you want for your workers. See [worker sign-ins](bridge.md#signing-in-for-workers).
- The app stores `workers-bridge.exe` in `{app}\bridge\` beside its executable and registers that binary directly. Uninstalling the app through Windows Settings runs `workers-bridge.exe uninstall` to remove the `workers` MCP registration while leaving `~/.config/claude-workers/workers.json` intact.

The app grew out of Workers Studio, the Tauri app previously in `studio/`, and the Model Gateway desktop app. Gateway credentials and operator settings retain their existing paths. The [design notes](MERGED-DESIGN.md) and [desktop backlog](TODO.md) preserve that work.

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
