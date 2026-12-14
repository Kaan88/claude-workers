# To do

## Round 5 follow-ups for the Windows bridge

Likelihood estimates assume one per-user installation and closed Claude sessions during maintenance.

| Issue | Likelihood | Proposed fix |
| --- | --- | --- |
| B1. Another writer replaces a profile after the final comparison | Low with Claude closed | Keep the actual displaced bytes during atomic replacement and reconcile late conflicts, including restoration. |
| B3. Interruption leaves published entries without a receipt | Low, requires a crash or competing writer during publication | Persist a pending transaction before the first replacement and reconcile it on repair or uninstall. |
| B4. An unrelated clone has the same legacy script suffix | Low | Restrict automatic migration to known installation and configured Claude roots. |
| B4. Two installations share one user's receipt | Low, requires multiple installations | Bind the receipt to an installation and provide explicit ownership transfer for upgrades. |
| B5. Initial standalone OpenCode fallback skips effective project permissions, also present in Node | Low, requires fallback and a permissive project override | Check the initial standalone agent through the same leased helper used on refresh. |
| B6. Detached OpenCode grandchildren survive cancellation as in Node | Low, requires a detached process with an exited parent | Attach standalone and personal attempts, including reconnects, to per-job Windows Job Objects. |
| 3.1. Process names miss Node-hosted Claude or orphaned Node bridges | Low with native Claude | Check verified Node command lines for known Claude and bridge entry points before cutover. |
| 3.1. Legacy cleanup can miss locked scripts or delete local edits | Low | Compare packaged hashes, retain modified copies and report deletion failures. |
| 3.1. New setup script replaces the old one before registration succeeds | Low, requires failed upgrade | Stage the script or retain the previous copy until registration succeeds. |
| 3.3. Account inventory changes while registration is staged | Low | Recheck discovery inputs and retry if the target list changes. |
| 3.3. Project-local registrations shadow the migrated entry | Low, requires a project override | Detect project references to legacy scripts and warn before retiring those files. |
| Reinstall after uninstall loses per-entry environment settings | Likely on a fresh reinstall with custom settings | Offer selective recovery of values such as `WORKERS_TASKS` from private profile backups. |
| 4.1. A custom short Codex shutdown deadline drops trailing quota frames | Low with default settings | Reserve a bounded read-drain interval before flushing quota writes. |
| 4.2. A second Claude result masks an earlier failure | Low, seen in a synthetic stream | Track terminal errors by turn and test legitimate steered multi-result sessions. |
| 4.5. Damaged leases or a failed retirement write lose child protection | Low, requires damaged state or repeated I/O failure | Treat unreadable identity records conservatively and make retirement recovery durable. |
| 4.6. A rejected OpenCode steering request can permanently block session reuse | Low, requires failed admission and inconclusive cleanup | Clear definitive rejections and add a recovery check for ambiguous delivery. |
| 4.7. Unsupported model exclusions disable unrelated runners | Low, requires an unsupported pattern | Report the offending policy and restrict the refusal to affected models or runners. |
| 5. Desktop repair shows a generic registration failure | Occasional on malformed or conflicting profiles | Surface the affected filename and bridge diagnostic in the setup result. |
| 5. Desktop status and sign-in can select different executables | Low, requires an explicit bridge override | Share executable selection and show the active override in status. |
| 5. Rewriting a profile rounds unrelated floating-point values | Low user impact | Patch only the registration subtree and preserve unrelated JSON tokens. |
| 5. Bridge guide overstates legacy migration and manual registration coverage | Occasional for manual installs | Document the recognized paths, receipt ownership and supported registration commands. |
| 5. The prerequisite wizard requires Claude Code for Desktop-only users | Likely for Desktop-only installs | Allow registration against a detected Desktop profile without selecting Claude Code. |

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

- **Lighter same-account jobs.** A job on the session's own account costs about 0.5 GB as a separate process;
  an in-session subagent would not. On hold while the `cc-*` workers are off (anthropics/claude-code#97074).
- **One bridge for all sessions.** Each Claude Code tab starts its own bridge (about 325 MB together); share one
  over a named pipe. Also A/B `BUN_OPTIONS=--smol` on one job.

- **Test suite leaks Node supervisors** (found 2026-12-15, likely on every full run): `node test/test.mjs` (the Node reference suite) leaves its `supervisor.mjs` children running after the suite ends; 33 had built up from one day of runs, about 1 GB. Fix: have the test harness stop the supervisors of its temp homes in its cleanup. The Rust bridge left none.
