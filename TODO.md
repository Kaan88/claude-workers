# To do

## Codex settings page (Workers side of the app)

Settings that decide what Codex workers can do, editable in the UI instead of by hand in `~/.codex/config.toml`
or in claude-flash-bridge's `server.mjs`.

- **Network for read-only jobs.** The workers server starts a read-only Codex job with
  `sandbox_mode="read-only"` and `approval_policy="never"` (`server.mjs`, the `if (codex)` block in the job
  runner), so the job has no network: `gh`, `git fetch` and web lookups fail. Add a per-worker switch
  (e.g. `"network": true` in `workers.json`) that adds `-c sandbox_read_only.network_access=true` or the
  equivalent Codex accepts, and show it on the worker's page.
- **Network for edit jobs.** Edit jobs run `workspace-write` with `approvals_reviewer="auto_review"`: network use
  goes to Codex's automatic reviewer and may be refused. Offer `[sandbox_workspace_write] network_access = true`
  as a switch (global, or per worker via `-c`).
- **Show the Codex sign-in** (`codex login status`: ChatGPT or API key) with Sign in / Sign out buttons; workers
  always use whatever account Codex on this PC is signed in to.
- **Show and edit the rest of the sandbox settings** that matter for workers: `[windows] sandbox`, trusted
  project folders, MCP servers enabled for Codex.
- Each setting says which jobs it affects (read-only, edit, all) and is tested with a **Test** button that runs
  `gh api rate_limit` (or similar) as that worker and shows whether it got through.
