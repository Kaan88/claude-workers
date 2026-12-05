# To do

## Codex settings page (Workers side of the app)

Settings that decide what Codex workers can do, editable in the UI instead of by hand in `~/.codex/config.toml`
or in claude-flash-bridge's `server.mjs`.

- **Network switch per Codex worker.** Built in claude-flash-bridge (76067dd): `"network": true` in `workers.json`
  runs the worker's read-only jobs in Codex's write sandbox with network on (Codex has no network setting for its
  read-only sandbox), and edit jobs always get network. Network jobs get gh's token as GH_TOKEN and git set to
  OpenSSL + gh credentials, because Codex's Windows sandbox user sees neither. The UI needs: a switch on the
  worker's page, saying read-only is then only an instruction and the job can use the user's GitHub account.
- **Show the Codex sign-in** (`codex login status`: ChatGPT or API key) with Sign in / Sign out buttons; workers
  always use whatever account Codex on this PC is signed in to.
- **Show and edit the rest of the sandbox settings** that matter for workers: `[windows] sandbox`, trusted
  project folders, MCP servers enabled for Codex.
- Each setting says which jobs it affects (read-only, edit, all) and is tested with a **Test** button that runs
  `gh api rate_limit` (or similar) as that worker and shows whether it got through.
