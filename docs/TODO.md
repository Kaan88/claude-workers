# To do

## Codex settings page (Workers side of the app)

Settings that decide what Codex workers can do, editable in the UI instead of by hand in `~/.codex/config.toml`
or in Claude Workers' `server.mjs`.

- **Network switch per Codex worker.** Built in Claude Workers (76067dd): `"network": true` in `workers.json`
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

## Antigravity quota per model group (in progress: branch `agy-quota-groups`)

`agy usage --json` now reports separate limits for "Gemini Models" and "Claude and GPT models", each with a
weekly and a 5-hour window. Bridge 4.5.0 merges them into one "antigravity" plan, so a low Claude/GPT limit also
refuses Gemini jobs (and the other way round), and it labels the 5-hour window "plan".

- Store one reading per group (`antigravity/gemini`, `antigravity/3p`). A worker's group comes from its model
  (`gemini-*` or empty → Gemini, anything else → Claude/GPT). Show and refuse per group. Label `5h` as 5-hour.
- `agy` accepts a bare model family with `--effort` (`--model gemini-4-neon --effort low`), but a suffixed id with a
  different effort fails (`gemini-4-neon-high` + `--effort low`: "conflicts with --effort"). The app's editor
  should offer families with their effort levels, and the bridge should refuse or fix a mismatched pair.
- Find out whether the 0.5.0 app's editor drops an Antigravity worker's model on save (seen once on 2026-12-14).

## Antigravity models in the gateway

Serve the `agy` models (Gemini 4 families, and Claude/GPT through Antigravity) from the gateway, the way it
serves Codex models with `codex exec`.

- Run `agy` print mode per request with the conversation on stdin, bare model family + `--effort`, and no
  session kept. Find out how to turn off `agy`'s built-in tools (file, shell, browser) so a request can't touch
  the server, and route the client's tools through the gateway's MCP endpoint as for Claude and Codex.
- Each `agy` run starts with about 13–17k tokens of overhead, so short requests are expensive in quota.
- Before building: check Google's terms. Its FAQ calls using a Google AI subscription through third-party clients
  such as OpenCode a violation, and the gateway would put `agy` behind an API those clients call.
