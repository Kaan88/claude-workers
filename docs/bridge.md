# Claude Workers bridge reference

A native Rust MCP server (`workers-bridge`, no Node.js required) that lets Claude hand work to **workers**: other models working on
their own. (Until 4.0.0 it was the "OpenCode bridge"; see [Renamed in 4.0.0](#renamed-in-400) if you have an
older installation.) A worker runs an agent in [OpenCode](https://opencode.ai) (DeepSeek Flash by default, on DeepSeek's
API, which doesn't count against your Claude usage limits), Claude Code itself in the background (which does), or
OpenAI's Codex CLI (on your ChatGPT plan, with image generation), or Google's Antigravity CLI (on your Antigravity plan).
Claude plans and reviews; the workers do the hands-on work.

The legacy Node.js bridge (`server.mjs`) has been retired. Use `workers-bridge` for new installations and upgrades.

## What does what

| Piece | What it is |
|---|---|
| **OpenCode** | A separate coding agent with its own models, agents and plugins. Its configuration is its own. |
| **Workers** | The list of what Claude may run, in `~/.config/claude-workers/workers.json`. Each worker runs one OpenCode agent, Claude Code itself, the Codex CLI, or the Antigravity CLI. |
| **The bridge** | This server, registered in Claude as `workers`. Claude asks it for a worker by name. Anything that is not on the list is refused: no other OpenCode agent or model can be reached. |

The **Claude Workers** desktop app for Windows edits OpenCode's models and agents, the worker list, and
worker sign-ins. It installs and updates the bridge. Its optional gateway pages operate a
[model-gateway](../gateway/README.md) server on Linux and can add the gateway's models to OpenCode
and offer them as workers. See the [Windows app guide](windows-app.md) for setup.

## What is where

| Path | What |
|---|---|
| `bridge/` & `crates/workers-core/` | The native Rust MCP bridge (`workers-bridge` / `workers-bridge.exe`). On Windows, the installer places it in `%LOCALAPPDATA%\Programs\Claude Workers\bridge\workers-bridge.exe`. |

## Tools

Claude sees them as `mcp__workers__run`, `mcp__workers__result`, `mcp__workers__message`, `mcp__workers__cancel` and `mcp__workers__list`.

| Tool | What it does |
|---|---|
| `run` | Starts a job on a worker and returns **at once** with a job id (`job_k3x_2`). Inputs: `prompt`, `label` (optional: a short name shown in the task list; it becomes the tail of the job id, `job_k3x_2-card-fixes`, and the job still answers to `job_k3x_2`), `worker` (one of the listed names; the default worker when left out), `directory`, `allow_edits`, `session`, `effort` (one of that worker's model's levels), `files`, `timeout_seconds`, `idle_seconds`, `tool_idle_seconds`. |
| `result` | `{ job }` or `{ jobs: [...] }`, plus `wait_seconds?`. **One call waits** for the job, or for **any** of the jobs (50 seconds by default, see "Waiting"), then returns each finished reply (ending in `session: ses_…`) and one progress line per job still running (elapsed time, last output, last tool, the tool call in flight, files edited, why it is queued). When a job finishes normally while others in `jobs` are still running, it pauses briefly to return nearby completions together; failures, timeouts, cancellations, lost jobs, and replies with a question or a marked blocker (see "Waiting") return at once. With `jobs`, each reply is returned once; call again only while it says jobs are still running. |
| `message` | `{ job, text }`. Sends a follow-up user instruction to a running job if its transport supports it. The call reports transport confirmation. Read the agent's reply with `result`. `result` progress and `list` show pending and delivered message counts. |
| `cancel` | `{ job }`. Stops a queued or running job from **any** session. For a lost job, the bridge can still stop the child process tree if its PID and recorded creation time match. A lost job with a reused PID or missing creation time stays marked lost. Cancellation can also interrupt an OpenCode session that the job left busy. The reply's `resume:` line reports whether the session is idle or still busy. Edits stay on disk and the session can be continued. |
| `list` | No input. Shows workers, the wait limit, queued and running jobs from all sessions, pool holders, and OpenCode sessions left busy by ended jobs. Each active job shows its id, state, model, owner, timing, last tool and output, in-flight tool call, or queue position as applicable. Jobs whose bridge exited appear under **Lost jobs** and use no queue or pool places. |

Since bridge 4.1.2, lost status is saved for `result` and `cancel`. The bridge checks for lost jobs on startup, while running, and during job lookups. Lost state records expire 24 hours after their last update by the owner.

For OpenCode, `message` works across bridge instances sharing the state directory. The owner sends the text to
the job's verified service with `delivery: "steer"` and `resume: false`. `admitted` means the service stored it
in the session inbox. OpenCode normally reads it at the next model step after current tools finish. If the session
goes idle before pickup, the bridge withdraws its pending messages. If cleanup cannot be verified, the bridge
retries cleanup before starting another job on that session. Private standalone jobs refuse messages.

For Claude Code in the default JSON mode, `written` means the worker's streaming input pipe accepted the frame. Claude reads it after
the current tool calls finish, or in the next turn if the current one ends first. `result` marks messages delivered
when Claude reports their UUIDs, which can be several in one result. Separate turns produce separate answers in
the job result. After a result, Claude gets a grace period for any queued turn to start. A follow-up with no
receipt after that period is reported as unconfirmed.

In Claude CLI mode, `queued` means the bridge accepted a short follow-up (up to 512 UTF-8 bytes,
six lines, no other control characters). The bridge submits one at a time through the terminal.
Claude decides when to pick it up. Delivery requires a matching user message or a matching
mid-turn `queued_command` attachment in the job's transcript.
The job waits for the follow-up answer and includes separate completed turns in order. If the
composer or delivery cannot be verified, check the job summary before resuming with `session`.

For Antigravity, `message` writes a queued instruction. It runs as the next turn after the current turn's result, and the job includes each turn’s answer.

For all runtimes, a bridge that shares the state directory can relay messages to the running job's owner.
The owner uses its own transport and returns that transport's confirmation. An older bridge or a job that is no
longer reachable cannot confirm the message. A relay timeout does not establish whether the worker received it.

### Workers

Use the [configuration guide](configuration.md) to add, list, or test workers in a terminal and look up every field.

```json
{
  "default": "deepseek-flash",
  "workers": {
    "deepseek-flash": { "runs": "opencode", "agent": "deepseek-flash", "effort": "high", "description": "Default implementer." },
    "astra": { "runs": "opencode", "agent": "deepseek-flash", "model": "openai/gpt-6.2-astra", "description": "A stronger model for hard tasks." },
    "cc-reviewer": { "runs": "claude", "model": "opus", "effort": "high", "readOnly": true,
      "description": "Reviews code for correctness bugs.", "instructions": "Report correctness bugs only, file:line first." }
  }
}
```

- `runs: "opencode"` needs an `agent` (its instructions and permissions apply; it may be hidden in OpenCode, which
  suits an agent made only for a worker) and may name a `model` (`provider/id`)
  to run that agent on, and a usual `effort`.
- `runs: "claude"` runs Claude Code's own CLI: `model` is fable, opus, sonnet or haiku, `effort` the usual level,
  `instructions` are appended to its system prompt.
- `runs: "codex"` runs OpenAI's Codex CLI. See [Codex workers](#codex-workers).
- `runs: "antigravity"` runs Google’s `agy` CLI. See [Antigravity workers](#antigravity-workers).
- `network: true` on a Codex worker lets its read-only jobs use the network (`gh`, `git fetch`, the web). Codex's read-only sandbox has no network, so those jobs run in its write sandbox instead, told not to change files. Edit jobs always have the network.
- `readOnly` workers are refused for edit jobs, `disabled: true` hides one, `description` is what Claude reads when
  it chooses. `default` runs when a call names no worker; without it, the first OpenCode worker does.

The tool's `worker` parameter lists exactly these names, each with what runs it and whether it uses the Claude plan,
so "ask cc-reviewer to check src/" is enough. There is no `model` or `agent` parameter: a call that names one is
refused with the list of workers. A continued `session` goes back to the worker that started it. The bridge re-reads
the file when it changes and tells Claude to refresh its tool list, so no restart is needed.

What a call carries is checked before anything starts (since **3.8.1**): `directory` must be an existing folder (a
job never falls back to the server's own folder without a word), `files` are made full paths (a relative one is
taken from the job's folder), `session` must be an id, and no name may begin with a dash, so nothing a caller
sends is read by a CLI as one of its options. A value of the wrong kind is refused with the reason.

While `workers.json` does not exist, the list is the default OpenCode agent (`WORKERS_OPENCODE_AGENT`, `deepseek-flash`) plus
the workers of the older `~/.claude/claude-workers.json`, so an install from before the list keeps working. Calls
written for older versions that name a worker with `agent` still run; `model: "claude-code/opus"` and other models no
longer do. `WORKERS_ALLOW_ANY=1` brings the old behaviour back: every OpenCode model and agent is listed and can be
asked for with `model` and `agent`.

### Several Claude accounts

Claude Code workers run on the standard login (`~/.claude`) unless `workers.json` says otherwise with two top-level
keys:

```json
{ "claudeAccounts": ["C:/Users/me/.claude", "C:/Users/me/.claude-accounts/work/cli"],
  "claudeWorkersUse": "other" }
```

`claudeAccounts` are the accounts' config folders (what `CLAUDE_CONFIG_DIR` names), the standard one first.
`claudeWorkersUse` is `"same"` (the account of the session that started the job; the default), `"other"` (the first
account that is not that one, so workers spend the plan you are not working on) or one of the folders (always that
account). A session of the desktop app is told apart by its account id, since it uses the standard folder whichever
account it is signed in to. The bridge reads only `oauthAccount.accountUuid` from each folder's `.claude.json`.

### Magic Context in jobs

Plain `opencode` keeps your usual settings, sign-ins and Magic Context. Since **3.4.0**, all bridge processes share
one separate worker service. Its config is a copy of your global OpenCode config (JSON or JSONC); the copy omits
your `service.json`, removes `@cortexkit/opencode-magic-context` and enables native compaction when it removes the
plugin. An agent's opt-out line alone would leave the plugin's tools and summaries running. Set
`"magicContextInJobs": true` in `workers.json` to use your **personal service and sign-ins** instead.

The first catalog request, job or worker sign-in starts the service on loopback. Every job pins its `opencode run`
client to that endpoint. Killing the client alone does **not** interrupt its session: the bridge sends an
explicit interrupt and records the session on its lease for crash recovery. Bridges check the process creation
time and OS listener owner **before** authenticating and coordinate starts and config updates under a cross-process lock. An update waits for an idle
service: even a client preparing to start or signing in holds a place. If the service can't start, jobs fall back
to `run --standalone` with the **worker** config, credentials and DB. Live session inspection is unavailable in
that fallback. Standalone jobs run side by side, and no service is started while one of them runs. When such
jobs have overlapped for ten minutes, a new job waits (it can be cancelled) until they are done, so the service
gets a chance to start again. A live but unresponsive service reserves the database; jobs wait for it instead
of opening it standalone. Closing a Claude session does not stop the shared service.

Every worker admission checks the source OpenCode config for changes, even with other bridge clients attached.
New jobs wait up to two minutes for the service to drain before they can use the previous config.
`WORKERS_CONFIG_DRAIN_WAIT_MS` sets that wait in milliseconds. At most three jobs across all bridge clients
can use that fallback per pending refresh. Further jobs wait so fresh work cannot indefinitely postpone the update.
A job that needs a model or agent missing from the current service waits for the new copy, with the reason shown
in its progress. Jobs waiting with no fallback stop at their wall-clock limit if the new copy is still unavailable.
Once the service is idle, the bridge stops it and installs the new copy. The next worker uses a fresh service on
the same `jobs.db`. Standalone jobs also finish before the copy changes. An unreadable edit leaves the last copy in use.

An independent supervisor (`workers-bridge supervise`, started by the first bridge that needs the service) owns the
service process. It retires the service after ten minutes without leases or active sessions, and ends one that
stops answering (after 90 seconds; a first start gets 270), so the next job starts a fresh one. On Windows it
receives the bridge's environment directly from the bridge, not through PowerShell.

**Cost:** on the owner's Windows machine 3.3.0 used ~350–370 MB working set per private server **plus** ~125 MB per
client (~2.4 GB for five jobs). Normal 3.4.0 usage is **one worker server plus ~125 MB per concurrent job**.
An idle scratch worker service measured 411 MiB after provider discovery; its footprint depends on loaded
projects and models. Your personal service is separate; the
bridge no longer needs to wake it in worker mode.

### Signing in for workers

Open **Claude Workers › Workers › Worker sign-ins** and click **Check sign-ins**. Choose **Enter API key** for DeepSeek, or **Sign in**
for OpenAI and finish OpenCode's browser flow. Click **Check sign-ins** afterwards. This list reflects saved
workers; Claude Code workers use their existing Claude accounts. Missing worker credentials are reported before
the model is called. In a terminal, using `workers-bridge` (`workers-bridge.exe` on Windows):

```sh
workers-bridge auth list
workers-bridge auth login deepseek
workers-bridge auth login openai
workers-bridge auth logout openai
```

These run OpenCode's own `auth` commands. Type keys only in the prompt or the app's password field. OpenCode v2.4.1
stores saved credentials in its SQLite database alongside sessions. A separate database is essential: a managed
service tries to recover unfinished work from its entire DB at startup. Worker history and stored credentials
therefore belong only to workers. No personal credential rows are copied. Changing modes does not migrate old
`ses_…` IDs; start a fresh session when switching databases.

**Disk usage:** a fresh v2.4.1 worker DB measured ~13.4 MiB, plus ~13.5 MiB of SQLite WAL just after bootstrap.
`--archived` hides sessions; it doesn't delete their messages, tool output or usage history. Growth depends on
the work, not simply the number of jobs. If needed, run `workers-bridge auth prune 30` while workers are idle.
It examines up to the oldest 100 archived sessions, removing only childless sessions archived **and** last updated
more than 30 days ago. Removed sessions can't be continued. SQLite can reuse freed pages; the file need not shrink.
This is separate from `WORKERS_KEEP_DAYS`, which cleans bridge logs.

### Worker service contract (Claude Workers, Claude Switch and other clients)

The bridge atomically publishes `~/.config/claude-workers/job-service.json` on first use. `WORKERS_HOME`
overrides its parent. Contract **version 1** has these fields:

| Field | Meaning |
|---|---|
| `env` | Absolute `OPENCODE_CONFIG_DIR`, `XDG_STATE_HOME`, `XDG_DATA_HOME`, `OPENCODE_DB` paths. Defaults are `job-service/{config,state,data,jobs.db}` under the bridge folder. `WORKERS_OPENCODE_CONFIG_DIR` overrides the generated config location. |
| `registration` | `<XDG_STATE_HOME>/opencode/service.json`, written by OpenCode. Contains private endpoint authentication; never display it. |
| `address` | Last observed healthy worker URL, or `null`. It is a hint, not proof of liveness. |
| `sourceConfig`, `workers` | Paths to the **editable** personal config directory and the bridge workers file. |

The contract contains no credentials. Use `workers-bridge auth status` on request to check sign-ins.
Never send the password based on the contract or registration alone. Use the coordinator for API access: it
checks the recorded creation time and OS listener owner before `GET /api/info`. Use `/api/session/active` there
for live worker sessions; the personal service has its own list.
Show the two services by name and version. Don't use personal `service restart` for workers, edit the generated
copy, or run automatic service discovery with the worker environment: the bridge owns worker startup and rotation.

**Upgrading from 3.4.0:** let current jobs finish, then close or restart every Claude session that still runs
the old bridge before using the new one. A 3.4.0 bridge does not know the supervisor: it would stop, replace or
bypass the supervised service. So 3.5.0 refuses to work beside it and says why:

- "An older bridge (3.4.0, process N) is still using the worker profile": a job of an old bridge is running.
  Close or restart the Claude session that runs it, then retry.
- "A worker service that this bridge did not start is running unsupervised (process N, port P)": an old bridge
  started the worker service. Close the old bridges, end process N (it is the **worker** service, not your
  personal one), then retry; the next request starts a supervised instance.

An old bridge that is open but idle cannot be seen until it starts a job.

For settings older than 4.0, follow [the manual migration instructions](#manual-migration-from-before-400) before upgrading.

For an OpenCode worker the bridge reads the agent's model and its effort levels from OpenCode
(`opencode api model.list` / `agent.list`, cached per project folder), so `effort` is checked per model and a wrong
level is refused with the valid ones. `WORKERS_OPENCODE_MODEL_EXCLUDE` and the blocklist file still switch a model off for
every worker that would run on it.

### Waiting

A wait is one tool call, and a tool call that is waiting costs nothing; each repeated call costs one model request,
with the whole conversation read again. `result` therefore waits as long as it safely can:

- **50 seconds by default.** The Claude desktop app gives up on a tool call after about 60 seconds and then closes
  the server, which cancels every job that server runs. Version 3.0.0 waited up to 25 minutes in Claude Code and lost
  jobs that way in the desktop app; 3.0.1 took that back.
- **`WORKERS_WAIT_SECONDS`** sets a longer wait where the client allows it. In the Claude Code CLI a 154-second
  wait was tried and worked. Set it in the server's registration (`claude mcp add -e WORKERS_WAIT_SECONDS=1500 …`)
  only for a client you have tried it in.
- `wait_seconds: 0` in a call only looks.
- **Grouping routine reports (`WORKERS_GROUP_MS`, 5000 ms by default, capped at 30000 ms, `0` disables).** When `result`
  waits on several `jobs` and a job finishes normally (`status: "done"` with `ok: true`) while another awaited job is
  still pending, `result` pauses up to that window from the first undelivered routine completion (never past the caller's
  wait limit, and never extending the window on further routine completions) so nearby completions come back together in
  one wake-up. Nothing is held when no other awaited job is pending, on a single-job call, or with `wait_seconds: 0`.
  Failures, timeouts, cancellations, lost jobs, and successful replies with questions or blockers return at once with any
  routine reports already gathered. If a worker needs a decision or cannot continue, begin that line with `Question:`,
  `Blocked:`, or `Blocker:` so the bridge can recognize it even without a question mark. A list number before the marker,
  `Status: blocked`, and `-`, `–`, `.` or `(` in place of the colon also count. A marker followed by "none", web
  addresses, Markdown code, and the bridge's own footer do not. A wording the bridge misses only waits for the window; it
  is never lost. The same rule applies to saved replies when the next chat takes over the wait.

While it waits it sends a progress message every 20 seconds to a client that asked for progress. A call the client
gave up on (the user interrupted it, its own limit ran out, or a handover happened while routine reports were held) is
not answered, so a reply is never counted as delivered without having been read; the next call returns it (anchored to
the original completion time so a handover does not restart the full grouping window).

### Jobs as background tasks (no waiting at all)

With `WORKERS_TASKS=1` in the server's registration (`claude mcp add --scope user workers -e WORKERS_TASKS=1 -- <path-to-workers-bridge>`) the
server also speaks MCP protocol 2026-07-28 with the tasks extension. Claude Code asks for that protocol first and
falls back to the older one when a server does not know it, so without the switch nothing changes.

With it, `run` returns at once as a task. Claude Code looks at the task by itself and hands the session the
job's reply when the job has ended, also when the session was idle. No call is held open and the model spends no
request on waiting. A job that timed out, failed or was cancelled arrives the same way, as its usual summary.
`result` stays for a look at a running job.

Tried in the Claude Code CLI 2.1.332 (interactive). Claude Code's documentation says tasks need an interactive
session, and in the desktop app version 2.1.331 or later; `claude -p` gets the plain reply. `list` says
what the client of that server offered ("MCP tasks offered"), and `clients.jsonl` in the state folder keeps it.

### When OpenCode's service drops a job

`opencode run` is a client of OpenCode's background service. When that service restarts under a running job (a
second OpenCode of another version taking it over, or a CLI that found it slow), the client ends with
`Transport: ECONNRESET`. The session is intact, so the bridge waits five seconds and carries on in the same
session, up to twice per job, and the reply says so. Keep the `opencode` on the PATH at the version of the OpenCode
desktop app if both are installed: two versions take the service from each other.

The bridge asks the selected service directly which sessions are busy, what tool is running and to interrupt one.
In personal-service mode it retains the older `opencode api` fallback.

### Idle limits and background commands

A job is ended as silent after `idle_seconds` (20 minutes) without output, or after `tool_idle_seconds` (45 minutes)
while something it started is still running: a tool call in flight, or, since **3.6.0**, a command the worker moved
to the background before ending its turn. Both runtimes keep such a job going by themselves: OpenCode's `run` ends the
turn with a `background_wait` event and waits, and Claude Code (`claude -p`) reports its tasks in
`background_tasks_changed` and stays up after its result. When the command ends, its result starts the session's
next turn, which finishes the task. The bridge reads those two events, so the job is not killed while the build
runs; `result` and `list` show it as `in flight: background shell "…"`. Before 3.6.0 such jobs
were ended after 20 minutes with "no tool call in flight", although their runtime was still waiting for the build.

The bridge does not continue a session itself: the runtime already does it, and a second prompt would race with
it. A background command that hangs still ends the job at the tool idle limit, and the wall-clock limit applies as
before. Give a job whose builds can stay silent for longer a larger `tool_idle_seconds` and `timeout_seconds`.

## Claude Code workers

A worker with `runs: "claude"` runs Claude Code through the same jobs: `result`,
`cancel`, the shared limits, and `session` to continue.

Set **`"claudeMode": "cli"`** at the top level of `workers.json` to launch interactive Claude Code
in a private terminal for each Claude job. Omit it or use `"json"` for the default `claude -p` stream.
This setting affects the bridge's Claude Code workers only. It never enables disabled workers.
An [upstream report](https://github.com/anthropics/claude-code/issues/97074) describes higher plan
usage in print mode; the bridge makes no guarantee about the difference.

- CLI mode sends the initial request as a positional argument after `--`. It can be visible to local
  process inspection and is subject to OS command-line length limits. Use JSON mode for sensitive or long prompts.
- Sign in and review folder trust in Claude Code first. For steering, the bridge checks the rendered
  input box before pasting and checks the echoed message before sending Enter.
  It requires local transcript recording. If the prompt is missing after 30 seconds, the job fails.
  It never retries in print mode.
- The bridge follows the selected account's session transcript, waits for the current prompt's
  `end_turn` answer and `turn_duration` record, and waits for recorded background shell tasks.
  To resume, use the same worker, directory and edit permission. The bridge must still have
  the previous job's ownership record. Start a new session after that record expires or when
  switching between interactive and print mode.
  Changes to Claude Code's transcript or terminal layout can break this mode. Dollar costs and fresh
  quota readings require JSON mode. An explicitly configured quota reserve still applies at launch.

- It runs on your Claude plan with Claude Code's full toolset and your CLAUDE.md files, but loads no MCP servers
  (`--strict-mcp-config`), so a worker can't start this bridge again.
- Read-only jobs run in "don't ask" mode, allowed to read, search, fetch web pages and run git status/diff/log/show.
  Since **3.8.1** the tools that write files (Edit, Write, NotebookEdit) and `git diff/log/show --output=<file>` are
  denied outright, whatever your own Claude Code settings allow: before, an allow rule of yours for Write applied
  to read-only jobs too, and `git diff --output` wrote a file. What your settings allow beyond that (say
  `Bash(npm test*)`) still runs in a read-only job; anything else is denied. Edit jobs run in Claude's `auto`
  permission mode, where Claude's own safety check approves actions.
- On an edit job the worker is told (appended to its system prompt, before the worker's own `instructions`) to start a
  command that may take over 10 minutes with `run_in_background` and a long enough timeout: Claude Code moves a
  foreground call to the background after 10 minutes and stops it there later, which lost cold builds.
- The calling session's `CLAUDE_*` environment variables are not passed on, so the worker is a separate session.
- Set `WORKERS_CLAUDE=0` to switch these workers off (it holds even where `CLAUDE_EXE` is set), or `CLAUDE_EXE`
  when `claude` isn't found.

## Codex workers

Since **3.7.0** a worker with `runs: "codex"` runs OpenAI's [Codex CLI](https://developers.openai.com/codex/cli)
(`codex app-server` over stdio) through the same jobs: `result`, `cancel`, the shared limits, and `session`
to continue (`thread/resume`). `message` sends `turn/steer` with the active turn id. `accepted for turn` means
the server accepted the input for that turn. Delivery appears when Codex publishes the user message item.

```json
"codex": { "runs": "codex", "model": "gpt-6.2-sol", "effort": "high", "description": "Second opinion; makes images." }
```

- It runs on whatever Codex is signed in to (your ChatGPT plan or an API key; sign in once with `codex login`), with
  Codex's own config, skills and MCP servers. It does not use the Claude plan. `model` is a Codex model id; leave it
  out for the one Codex's config names. `effort` is low, medium, high, xhigh, max or ultra (Codex refuses a level
  the model does not have). `instructions` are put before the prompt of a new session.
- Read-only jobs run in Codex's read-only sandbox with approvals off, so a tool of one of your MCP servers that
  needs approval is refused there (seen with codex-cli 0.170.0). Edit jobs may write in the working folder
  (`workspace-write`); what needs more, such as the network, goes to Codex's automatic reviewer, since nobody is
  there to ask.
- A build that writes outside the working folder, such as Cargo with a shared `build-dir` in `~/.cargo/config.toml`, fails inside that sandbox with "Access is denied". Edit jobs are told to run such commands with escalated permissions, which the automatic reviewer approves. The bridge does not add those folders as writable roots, because the sandbox re-grants access to every writable root before each command, and that is slow on a large folder tree.
- Each Codex job uses a fresh temp directory under the bridge state directory. This keeps Windows sandbox setup off the shared user Temp tree, and the bridge removes the directory after job teardown. If the app-server crashes during a turn and the bridge cannot verify which processes remain, it leaves the directory in place. Startup cleanup removes old job temp directories after the configured retention period when the job is no longer active.
- **Images:** Codex can generate images with its built-in image tool, on read-only jobs too. It saves them under
  `~/.codex/generated_images/<session>/`, and the job's reply lists the files generated during that job under
  `images generated`. Ask for a copy in the project on an edit job. Image files passed in `files` are attached to
  the prompt (`-i`), so the worker sees them; other files are named for it to read.
- A Codex session id looks like a Claude Code one. A continued session goes back to the worker that started it
  while the bridge still has that job's record (three days by default); after that, name the worker.
- The calling session's `CLAUDE_*` and `ANTHROPIC_*` variables and the keys the bridge keeps for OpenCode's
  providers are not passed on; `OPENAI_API_KEY` is, since Codex may sign in with it.
- Do not register this bridge as an MCP server in Codex: a Codex worker would start it again. Since **3.8.1** such
  a copy refuses `run` (see "A worker does not hand work on"), but it is still started for nothing.
- Set `WORKERS_CODEX=0` to switch these workers off (it holds even where `CODEX_EXE` is set), or `CODEX_EXE` when
  `codex` isn't found (on Windows an npm install is a `.cmd` shim, which can't be started directly: name the real
  `codex.exe`).

## Antigravity workers

The bridge starts one `agy` process per job. It sends the task over stream-json and lists attachments
by path. Pass the returned conversation UUID as `session` to continue it. Messages sent while a turn
runs are queued for the next turn. In allow-any mode, use `antigravity/<model>` to select a model directly.

Edit jobs use Antigravity’s auto mode. It requires a personal account and terminal sandbox support
(Windows 11 24H2 with the August 2026 update or later, or supported macOS and Linux). The bridge fails
the job if the CLI reports a fallback from auto mode.

Read-only jobs use per-run inspection rules. Common source-reading commands, Git inspection, and test
and check commands are allowed. Tests and checks can write their normal build output. The rules deny
file edits, shell redirection, common mutating commands, output flags, and URL execution.
Set `network: true` to permit URL reads. If an unlisted command ends the turn because headless mode
cannot ask for permission, the bridge prompts the same conversation to continue, up to three times.

The bridge checks `agy usage --json` before a job and shares the reading among jobs for 60 seconds.

## Context caps

Set `"maxContext"` at the top level of `workers.json` to cap every worker's conversation context (number of tokens; `0` or omitted means no cap). Any worker entry may set its own `"maxContext"` override: a positive integer caps that worker at that size, `0` disables capping for that worker, and omitting it inherits the top-level default. You can also edit both settings on the **Workers** page (and the global default under **Configuration › Context**) in the Claude Workers app, or pass `--max-context` to `workers-bridge cli add`.

Each runner enforces the cap differently (only when the model's context window exceeds the cap):

| Runner | Context window source | Cap mechanism | Limitations |
|---|---|---|---|
| **Codex** (`runs: "codex"`) | `~/.codex/models_cache.json` (`context_window`; falls back to top-level `model` in `~/.codex/config.toml` when the worker omits `model`) | Passes `-c model_auto_compact_token_limit=<cap>` to `codex app-server` and `config: { model_auto_compact_token_limit: <cap> }` in both `thread/start` and `thread/resume`. | Skipped when the model's known window is already at or below the cap (for example `gpt-6.3-astra` at 272k with a 400k cap). |
| **OpenCode** (`runs: "opencode"`) | Owner's `opencode.json(c)` (`providers.<p>.models.<m>.limit.context`) or OpenCode's catalog (`opencode api model.list`) | Sets `limit.context = min(model's, cap)` for worker models in the separate worker config copy (`job-service/config/opencode.json`) and ensures `compaction.auto: true` even when Magic Context is not installed. The owner's own `opencode.json` is never edited. | Not configurable in personal-service mode (`"magicContextInJobs": true`), because jobs run directly against the owner's OpenCode service and config. If multiple OpenCode workers share the same model with different overrides, the tightest active cap applies to that model in the worker copy. |
| **Claude Code** (`runs: "claude"`) | Built-in alias windows (`fable`, `opus`, `sonnet`: 1M variants; `haiku`: 200k) | Sets `CLAUDE_CODE_AUTO_COMPACT_WINDOW=<cap>` in the worker's environment (Claude Code compacts near that size or the model's own window if smaller). For caps below Claude Code's 100k floor, sets `CLAUDE_CODE_AUTO_COMPACT_WINDOW=100000` with `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE`. | Skipped when the model's known window is already at or below the cap. |
| **Antigravity** (`runs: "antigravity"`) | Not exposed by `agy models` (CLI prints `id\tLabel` only, with no JSON mode) | **Not supported.** Neither `agy --help` nor `agy`'s `--settings` / `settings.json` schema exposes a context cap or auto-compaction threshold knob (`maxOutputTokens` limits output only). | The app and tool list report that Antigravity does not support a cap. |

The `worker` parameter description in `run` includes each worker's effective window and cap compactly (for example `context 500k, compacts at 400k` or `context 272k`).

## Plan quota

Codex and Claude Code (JSON mode) report quota in their job streams. The bridge stores the latest readings per
plan in `quota.json` in its job state directory (`WORKERS_STATE_DIR`). Each reading has a timestamp
and the remaining quota and reset time for each reported window. The Windows Workers page shows the
tightest recent window. OpenCode workers have no reading. Claude Code may only report near its limits.

By default (`"quotaReserve": 0`), cached usage cannot block jobs and agents see no cached percentages.
The provider can still reject a request. Set `"quotaReserve": 10` at the top level of `workers.json`
to refuse new jobs below 10% or after a reported rejection. With a reserve, `list` shows recent
readings. Tool descriptions omit them because clients can cache descriptions across account changes.

Readings expire after 15 minutes or at the window reset, whichever comes first. A newer Codex
`auth.json` also invalidates earlier Codex readings. The bridge checks only the file timestamp.
Readings contain no account identifiers, so changes that leave that timestamp unchanged can go
undetected until the next reading or expiry.

## A worker does not hand work on

A worker whose own MCP configuration lists this bridge starts a second copy of it, and through that copy could
run workers from inside a job. Claude Code workers load no MCP servers, so they never do. For the others, since
**3.8.1** a copy that was started under a worker refuses `run` and says why; `result`,
`list` and `cancel` still work there. The copy knows in two ways: every worker's process carries
`WORKERS_INSIDE_WORKER` (its job id) in its environment, and so does the worker service; and because Codex hands
an MCP server only a few system variables, the copy also looks for a running job's process among its own parent
processes (the two share the state folder). An OpenCode worker in personal-service mode (`magicContextInJobs`)
runs in your own OpenCode service, which carries no mark: there the rule is yours to keep. `WORKERS_ALLOW_NESTED=1`
in the copy's registration lifts the refusal.

## Install or update

**Windows (x64):** Download and run `claude-workers-setup-<version>.exe` from [Releases](https://github.com/Kaan88/claude-workers/releases). See the [Windows app guide](windows-app.md). The installer places `workers-bridge.exe` in `%LOCALAPPDATA%\Programs\Claude Workers\bridge\workers-bridge.exe`, registers it as `workers` in Claude Code (and Claude Desktop if present), replaces any earlier Node.js registration while preserving existing environment variables, and removes the registration on uninstall.

**macOS / Linux:**

```sh
curl -fsSL https://raw.githubusercontent.com/Kaan88/claude-workers/main/setup.sh | bash
```

Piped setup downloads the latest tagged release into a temporary directory. Running a checked-out `setup.sh` directly uses that checkout. Setup installs Claude Code if missing, builds `workers-bridge` with Cargo (requires Rust from [rustup.rs](https://rustup.rs)), installs it to `~/.claude/mcp-servers/workers/workers-bridge`, runs `workers-bridge install`, and offers `workers-bridge cli add --offer` in an interactive terminal.

On Unix, use a private directory owned by your user (mode 0700) for `WORKERS_STATE_DIR`. For the default location the bridge tries a per-user suffix if the shared temporary location is unsafe. Old state in an unsafe directory is not imported.

## Install by hand

Needs Rust/Cargo (when building from source) and Claude Code and/or Claude Desktop (no Node.js required).

1. Build `workers-bridge`:
   ```sh
   cargo build --manifest-path bridge/Cargo.toml --release --locked
   ```
2. Copy the resulting `workers-bridge` (`workers-bridge.exe` on Windows) binary to its install folder (or register it in place) and run:
   ```sh
   workers-bridge install
   ```
   It:
   - registers the server as `workers` in Claude Code (`~/.claude.json`, every account in `claudeAccounts`, or via `claude mcp add --scope user workers -- <exe>` if `~/.claude.json` does not exist yet), replacing any earlier Node.js registration while preserving existing `env` variables (and sets `OPENCODE_EXE` only when OpenCode isn't on PATH),
   - adds or updates `workers` in Claude Desktop's `claude_desktop_config.json` when Claude Desktop is installed,
   - unless `--register-only` is passed, ensures the `deepseek-flash` agent in `~/.config/opencode/opencode.json(c)` and sets `MCP_TOOL_TIMEOUT=1800000` in `~/.claude/settings.json`,
   - backs up every file it changes (`.bak-<timestamp>`).
   To remove the registration later, run `workers-bridge uninstall`.
   Sign in in Claude Workers › Workers or run `workers-bridge auth login deepseek`.
3. Restart Claude Code / the desktop app.

## OpenCode as the MCP client

Use a bridge build whose `--help` lists `--opencode-mcp`. Older binaries can
ignore unknown flags and expose the full catalog. Add this entry under
`mcp.servers` in OpenCode 2, substituting absolute paths:

```json
{
  "cliworkers": {
    "type": "local",
    "command": ["/path/to/workers-bridge", "--opencode-mcp"],
    "environment": { "WORKERS_STATE_DIR": "/path/to/separate/job-state" },
    "protocol": "legacy"
  }
}
```

The bridge reads enabled workers from `workers.json` directly. An OpenCode
worker such as `glm-5.4-read` appears as `oc-glm-5.4-read` and uses the original
agent and permissions. OpenCode, Claude, Codex and Antigravity names receive
`oc-`, `cc-`, `codex-` and `agy-` respectively unless
already prefixed. An optional alias after the flag selects the default.
Otherwise the configured default wins if available, then the first visible
worker. Use the same alias to resume a job.

The bridge checks global `opencode.json` and `opencode.jsonc` for agent and
provider names. A duplicate alias or unreadable host configuration leaves
the catalog empty until corrected. Project-specific names are outside this
check. Listing tools does not launch OpenCode. The bridge checks its model
catalog when dispatching an OpenCode worker. Arbitrary model selection,
nested delegation and MCP tasks remain disabled. The separate state path
isolates job lists, slot counts and quota files. Claude's usual registration
can continue to run without the flag.

## Updating sessions that are already open

Each session runs its own copy of the server. After updating `workers-bridge`: in a session type `/mcp`, pick
**workers**, then **Reconnect**, or quit and reopen the app (conversations stay).

## Subcommands

`workers-bridge` is a single native binary:

- **No arguments**: serves MCP over stdio (`run`, `result`, `message`, `cancel`, `list`).
- **`workers-bridge cli ...`**: manages `workers.json` (`list`, `add`, `remove <name>`, `default <name>`, `test <name>`).
- **`workers-bridge auth ...`**: manages isolated OpenCode worker profile sign-ins (`list`, `login <provider>`, `logout <provider>`, `status`, `key <provider>`, `prune <days>`).
- **`workers-bridge install [--register-only]`**: registers `workers-bridge` with Claude Code and Claude Desktop.
- **`workers-bridge uninstall`**: removes the `workers` registration from Claude Code and Claude Desktop.
- **`workers-bridge --version`**: prints the bridge version.

## Settings (environment variables)

| Variable | Default | |
|---|---|---|
| `OPENCODE_EXE` | found on PATH | full path to `opencode.exe` when it's not on PATH |
| `WORKERS_OPENCODE_AGENT` | `deepseek-flash` | agent for edit jobs |
| `WORKERS_OPENCODE_READONLY_AGENT` | `<agent>-ro` | agent for read-only jobs |
| `WORKERS_OPENCODE_MODEL` | `deepseek/deepseek-flash` | model used for the `effort` variants |
| `WORKERS_TIMEOUT_MS` | 60 min | default wall-clock limit per job; normally left unset (pass `timeout_seconds` per job instead, max 4 h) |
| `WORKERS_IDLE_MS` | 20 min | default limit without any output while no tool call is in flight and no background command runs (`idle_seconds` overrides) |
| `WORKERS_TOOL_IDLE_SECONDS` | 2700 (45 min) | default limit without any output while a tool call is in flight or a background command the worker started still runs (`tool_idle_seconds` overrides) |
| `WORKERS_OPENCODE_PROBE_MS` | 30000 | how often a silent OpenCode job is asked which tool call is running |
| `WORKERS_MAX_CONCURRENT` | 10 | jobs running at once on this machine, all sessions together |
| `WORKERS_MIN_FREE_MB` | 2048 (2 GB) | minimum free memory to admit a job while another job is already running; `0` turns the check off |
| `WORKERS_LOCAL_CONCURRENT` | 6 | jobs running at once on one local model |
| `CLAUDE_EXE` | found on PATH or in `~/.local/bin` | Claude Code CLI for workers that run Claude Code |
| `WORKERS_CLAUDE` | on | `0` switches off the workers that run Claude Code, also where `CLAUDE_EXE` is set |
| `CODEX_EXE` | found on PATH or in Codex's install folder | Codex CLI for workers that run Codex |
| `WORKERS_CODEX` | on | `0` switches off the workers that run Codex, also where `CODEX_EXE` is set |
| `WORKERS_ALLOW_NESTED` | off | `1`: a copy of the bridge started under a worker may run workers (see "A worker does not hand work on") |
| `CODEX_HOME` | `~/.codex` | Codex's own folder; the bridge reads only the images a job generated from it |
| `WORKERS_MAX_REPLY_CHARS` | 20000 | cap on any reply (at least 2000) |
| `WORKERS_OPENCODE_INCLUDE_FREE` | off | `1` lists OpenCode's own free models too |
| `WORKERS_OPENCODE_KEEP_OLD_MODELS` | off | `1` lists older versions of each model line too |
| `WORKERS_OPENCODE_MODEL_EXCLUDE` | none | regex on `provider/id`: those models are left out of the tool description **and refused** when a job asks for them (by name, by alias or through an agent's own model), e.g. `deepseek-v4-pro` or `-(flex|ultrafast)$`. Fixed at start; for a switch you can flip while sessions run, use the blocklist file below |
| `WORKERS_OPENCODE_BLOCKLIST` | `~/.config/claude-workers/blocked-models.json` | `{"blocked": ["deepseek/deepseek-v4-pro"]}`: exact `provider/id` names, refused like the regex above but read again on every call, so editing the file takes effect at once in every running session, with no restart. A missing or broken file blocks nothing |
| `WORKERS_STATE_DIR` | `<tmp>/claude-workers` | job state and raw logs, shared by every server copy; made again if something deletes it while a server runs |
| `WORKERS_KEEP_DAYS` | 3 | general retention for job files at bridge startup. Set to `0` to disable general cleanup. Lost state records expire after 24 hours independently of this setting |
| `WORKERS_FILE` | `~/.config/claude-workers/workers.json` | the worker list |
| `WORKERS_HOME` | `~/.config/claude-workers` | the settings folder: the worker list, `job-service.json` and the worker service's own files |
| `WORKERS_CLAUDE_FILE` | `~/.claude/claude-workers.json` | the older Claude workers file, read only while the worker list does not exist |
| `WORKERS_WAIT_SECONDS` | 50 | how long one `result` call may wait; raise it only for a client that keeps a long call open |
| `WORKERS_GROUP_MS` | 5000 | how long `result { jobs: [...] }` pauses after a routine `done` completion to return nearby sibling completions together (ms, max 30000; `0` disables grouping) |
| `WORKERS_TASKS` | off | `1`: jobs run as MCP background tasks where the client offers them (see "Jobs as background tasks") |
| `WORKERS_OPENCODE_RESUMES` | 2 | how often a job whose connection OpenCode's service dropped is carried on in its session; 0 switches it off |
| `WORKERS_ALLOW_ANY` | off | `1`: accept any OpenCode agent or model. Ignored in `--opencode-mcp` mode. |

A number that is no number (a typo) falls back to the default.

## Renamed in 4.0.0

Until 4.0.0 this was the "OpenCode bridge" (repository `claude-flash-bridge`), registered in Claude as `opencode`.
Since Claude Code and Codex became workers too, the names said the wrong thing. 4.0.0 renames everything at once and
keeps no old name alive: the server does not answer to the old tool names, read the old variables or look in the
old folders. The current Rust installer requires manual migration of pre-4.0 settings.

| What | Before | Since 4.0.0 |
|---|---|---|
| Repository | `Kaan88/claude-flash-bridge` | `Kaan88/claude-workers` |
| MCP server, as Claude registers it | `opencode` (before that `deepseek-flash`) | `workers` |
| `serverInfo` name | `opencode-agent` | `claude-workers` |
| Tools | `opencode_run`, `opencode_result`, `opencode_cancel`, `opencode_list` | `run`, `result`, `cancel`, `list` |
| Tools as Claude names them | `mcp__opencode__opencode_run`, … | `mcp__workers__run`, `mcp__workers__result`, `mcp__workers__cancel`, `mcp__workers__list` |
| Settings folder | `~/.config/opencode-bridge` | `~/.config/claude-workers` |
| Install folder | `~/.claude/mcp-servers/opencode-agent` | `~/.claude/mcp-servers/workers` |
| Job state folder | `<tmp>/opencode-agent` | `<tmp>/claude-workers` |
| Desktop app | `OpenCodeConfigStudio.exe`, identifier `app.opencode-config-studio`, package `opencode-config-studio` | `WorkersStudio.exe`, `app.workers-studio`, `workers-studio` |

Unchanged: `workers.json` and its keys, `job-service.json` and its fields, job ids (`job_…`), the worker kinds
(`opencode`, `claude`, `codex`), the tools' parameters.

### Variables

Every variable that configures the bridge now begins with `WORKERS_`, and those that concern OpenCode workers only
with `WORKERS_OPENCODE_`. The old names are not read any more.

| Before | Since 4.0.0 |
|---|---|
| `OPENCODE_TASKS` | `WORKERS_TASKS` |
| `OPENCODE_WAIT_SECONDS` | `WORKERS_WAIT_SECONDS` |
| `OPENCODE_STATE_DIR` | `WORKERS_STATE_DIR` |
| `OPENCODE_KEEP_DAYS` | `WORKERS_KEEP_DAYS` |
| `OPENCODE_MAX_CONCURRENT` | `WORKERS_MAX_CONCURRENT` |
| `OPENCODE_LOCAL_CONCURRENT` | `WORKERS_LOCAL_CONCURRENT` |
| `OPENCODE_TIMEOUT_MS` | `WORKERS_TIMEOUT_MS` |
| `OPENCODE_IDLE_MS` | `WORKERS_IDLE_MS` |
| `OPENCODE_TOOL_IDLE_SECONDS` | `WORKERS_TOOL_IDLE_SECONDS` |
| `OPENCODE_MAX_REPLY_CHARS` | `WORKERS_MAX_REPLY_CHARS` |
| `OPENCODE_PROGRESS_MS` | `WORKERS_PROGRESS_MS` |
| `OPENCODE_TASK_POLL_MS` | `WORKERS_TASK_POLL_MS` |
| `OPENCODE_LOOK_AGAIN_MS` | `WORKERS_LOOK_AGAIN_MS` |
| `OPENCODE_SHUTDOWN_MS` | `WORKERS_SHUTDOWN_MS` |
| `OPENCODE_ALLOW_ANY` | `WORKERS_ALLOW_ANY` |
| `OPENCODE_ALLOW_NESTED` | `WORKERS_ALLOW_NESTED` |
| `OPENCODE_BRIDGE_WORKER` | `WORKERS_INSIDE_WORKER` |
| `OPENCODE_BRIDGE_NO_MAIN` | `WORKERS_NO_MAIN` |
| `OPENCODE_CLAUDE` | `WORKERS_CLAUDE` |
| `OPENCODE_CODEX` | `WORKERS_CODEX` |
| `BRIDGE_WORKERS_FILE` | `WORKERS_FILE` |
| `CLAUDE_WORKERS_FILE` | `WORKERS_CLAUDE_FILE` |
| `BRIDGE_JOB_HOME` | `WORKERS_HOME` |
| `FLASH_BRIDGE_UPGRADE` | `WORKERS_UPGRADE` |
| `OPENCODE_AGENT` | `WORKERS_OPENCODE_AGENT` |
| `OPENCODE_READONLY_AGENT` | `WORKERS_OPENCODE_READONLY_AGENT` |
| `OPENCODE_MODEL` | `WORKERS_OPENCODE_MODEL` |
| `OPENCODE_MODEL_EXCLUDE` | `WORKERS_OPENCODE_MODEL_EXCLUDE` |
| `OPENCODE_BLOCKLIST` | `WORKERS_OPENCODE_BLOCKLIST` |
| `OPENCODE_INCLUDE_FREE` | `WORKERS_OPENCODE_INCLUDE_FREE` |
| `OPENCODE_KEEP_OLD_MODELS` | `WORKERS_OPENCODE_KEEP_OLD_MODELS` |
| `OPENCODE_PROBE_MS` | `WORKERS_OPENCODE_PROBE_MS` |
| `OPENCODE_RESUMES` | `WORKERS_OPENCODE_RESUMES` |
| `OPENCODE_RESUME_WAIT_MS` | `WORKERS_OPENCODE_RESUME_WAIT_MS` |
| `BRIDGE_JOB_CONFIG_DIR` | `WORKERS_OPENCODE_CONFIG_DIR` |
| `BRIDGE_SERVICE_IDLE_MS` | `WORKERS_OPENCODE_SERVICE_IDLE_MS` |
| `BRIDGE_SERVICE_HUNG_MS` | `WORKERS_OPENCODE_SERVICE_HUNG_MS` |
| `BRIDGE_STANDALONE_CHAIN_MS` | `WORKERS_OPENCODE_STANDALONE_CHAIN_MS` |
| `BRIDGE_PROVIDER_<hash>` (made by the bridge for the worker service, never set by hand) | `WORKERS_PROVIDER_<hash>` |

These keep their names, because they are OpenCode's, Claude Code's or Codex's own, or only say where one of those
is: `OPENCODE_EXE`, `OPENCODE_CONFIG_DIR`, `OPENCODE_DB`, `OPENCODE_PASSWORD`, `OPENCODE_SERVER_PASSWORD`,
`OPENCODE_SERVICE_FILE` (where OpenCode's own service keeps its registration), `XDG_CONFIG_HOME`,
`XDG_STATE_HOME`, `XDG_DATA_HOME`, `CLAUDE_EXE`, `CLAUDE_CONFIG_DIR`, `CODEX_EXE`, `CODEX_HOME`; and the desktop app's
`OPENCODE_GUI_CONFIG`. Use `WORKERS_BRIDGE_BIN` to select an absolute path to the worker sign-in executable.

### Manual migration from before 4.0.0

The Rust installer handles the usual 0.5.x registration change. It does not move older profiles or rename permission rules.

1. Let all jobs finish, close Claude and wait for the worker service to stop. Back up both settings folders, Claude account files and permission settings.
2. Move the old settings into `~/.config/claude-workers` if the new location is absent. If both folders exist, compare them and resolve conflicts first. Update embedded paths in configuration files. Leave the databases intact.
3. Use the tables above to update environment names, project registrations, tool permissions, hooks and prompts for each account. Review obsolete `opencode` and `deepseek-flash` entries individually.
4. Run `workers-bridge install --register-only` with Claude closed. Verify the Workers entry in each account before restarting Claude. See [Windows cutover and recovery](windows-app.md#upgrading-and-recovering-on-windows).

## Tests

Run `cargo test --locked --manifest-path bridge/Cargo.toml` for Rust tests, including the frozen protocol and configuration fixtures in `bridge/tests/fixtures`. The interoperability tests run two Rust processes against shared state.

Build the release binary, set `WORKERS_BRIDGE_BIN` to its absolute path, then run:

```sh
node test/test.mjs
node test/workers-cli.mjs
node test/rust-streams.mjs
node test/install-rust.mjs
```

Node.js 24 runs the test harness and fake worker CLIs. The installed bridge runs without Node.js. Several tests time service startup; use an unloaded machine.

## The working-mode prompt

[WORKING-MODE.md](../WORKING-MODE.md) is the prompt to paste into a Claude session (or a CLAUDE.md) so it routes work to the
workers, waits with one call and keeps its own tokens for planning and review.
