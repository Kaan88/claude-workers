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

Built on branch `gateway-agy`: `--agy` (default `agy`) and repeatable `--agy-model <family>` serve
`agy` models alongside Claude and Codex on every text route, with tool lockdown via a per-run
workspace custom agent (`.agents/agents/gateway.md` with `excludeDefaultComponents: true`,
`tools: []`, `commandExecutionPolicy: off`) plus strict `--settings` deny rules, MCP tool routing
via `.agents/mcp_config.json`, effort/suffix conflict handling, and `fake-agy` integration tests.
Using `excludeDefaultComponents: true` also drops per-run prompt overhead from ~13–17k tokens to
~420–680 tokens (verified with `agy 1.5.30`).

What is left:
- **Terms:** Google prohibits this use ([antigravity-gateway-terms.md](research/antigravity-gateway-terms.md)).
  The owner accepted the risk for a secondary Google account on 2026-12-14. Keep gateway keys to the owner:
  sharing one plan across users is a separate violation.
- **Deployed 2026-12-14** on the LAN server with `--agy-model gemini-4-neon-medium` (gateway `b6e83af`, agy 1.5.30).
  Plain and streamed chat requests answered. Sign in with the SSH variables hidden (see the gateway docs,
  "Signing in on a server over SSH").
- **Left:** prune saved conversations now and then with `agy conversations clean` (agy 1.5.30 has no
  no-session flag); Google's own tools-through-MCP path is checked only on Windows.

## Moved from Claude Switch's to-do (2026-12-14)

- **Fewer jobs at once by default.** `WORKERS_MAX_CONCURRENT` defaults to 10 (`server.mjs`). Lower it to 4 or 5,
  or admit a job only when enough memory is free.
- **Lighter same-account jobs.** A job on the session's own account costs about 0.5 GB as a separate process;
  an in-session subagent would not. On hold while the `cc-*` workers are off (anthropics/claude-code#97074).
- **One bridge for all sessions.** Each Claude Code tab starts its own bridge (about 325 MB together); share one
  over a named pipe. Also A/B `BUN_OPTIONS=--smol` on one job.
- **`codexCommand` misreads some commands** (only the label shown for a Codex shell step):
  `pwsh -Command 'a' ; 'b'` gives `a' ; 'b`, doubled `''` inside single quotes are not undone, and
  `bash -x script.sh` gives `script.sh` alone. Switch fixed its own copy on 2026-12-07.
