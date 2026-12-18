# Configure Claude Workers in a terminal

Run these commands using `workers-bridge` (`workers-bridge.exe` on Windows, installed in `%LOCALAPPDATA%\Programs\Claude Workers\bridge`, or `~/.claude/mcp-servers/workers` on macOS/Linux).

```sh
workers-bridge cli list
workers-bridge cli add
workers-bridge cli default reviewer
workers-bridge cli test reviewer
workers-bridge cli remove reviewer
```

`add` opens a picker in a terminal. It shows the OpenCode agents and models visible to the bridge, the Codex
models available to your local Codex profile, or the Claude Code model aliases. Select a listed number or
type an ID. You can supply a known ID if discovery is unavailable. Use `list` to see the effective default
and which entries are disabled. Removing the explicit default restores automatic selection.

For scripts, pass the worker name and `--runs opencode`, `--runs claude`, or `--runs codex`. `--agent` is
required for OpenCode. Optional flags are `--model`, `--effort`, `--description`, `--instructions`,
`--read-only`, `--disabled`, `--network`, and `--default`. The last flag also selects the new worker as the
default. The CLI keeps keys it does not recognize and refuses to overwrite an existing saved worker.

```sh
workers-bridge cli add reviewer --runs opencode --agent deepseek-flash --read-only --default
workers-bridge cli add claude-review --runs claude --model sonnet --effort medium --read-only
workers-bridge cli add gpt-review --runs codex --effort high --read-only
```

Interactive terminal setup offers to add a worker if you have no enabled entries in your saved list.
Press Enter or answer `n` to skip. Set `WORKERS_ADD_WORKER=1` before running either setup script to request
the offer with an existing list, or `WORKERS_ADD_WORKER=0` to skip the offer. Setup only offers the picker when it has a terminal for input and output. You can run `workers-bridge cli add` at any time.

## Where settings live

Edit `~/.config/claude-workers/workers.json` in any text editor. If `WORKERS_HOME` is set, the default
location is `workers.json` in that folder. `WORKERS_FILE` overrides the file path. Use plain JSON with
double quotes, no comments, and no trailing commas. The bridge rereads the file as it changes.

Without a saved file, the bridge offers the configured default OpenCode agent (`deepseek-flash` by
default) and entries from the older `~/.claude/claude-workers.json` file if present. The terminal CLI
carries those entries forward on its first edit. Save `{"workers": {}}` for an explicitly empty list.

The app and CLI use a lock beside the actual workers file, including when opening it through a symlink. If a crashed editor leaves `workers.json.lock` behind, close all workers-file editors before removing the lock and retrying.

## Top-level fields

| Field | What the bridge reads |
|---|---|
| `workers` | Object keyed by the name you give each worker. Start a name with a letter or digit. After that, letters, digits, underscores, dots, and dashes are accepted. |
| `default` | Name to use when a new job does not select one. When omitted or when the named worker is unavailable in the list, the bridge picks the first enabled OpenCode worker, then the first enabled worker of any kind. |
| `claudeAccounts` | Ordered list of Claude Code configuration folders. Use full paths and put your standard `~/.claude` folder first. This is used for Claude Code account selection. |
| `claudeWorkersUse` | `"same"` uses the calling Claude session’s account, `"other"` picks the first listed account different from it, or supply one of the listed folder paths to use that account. The bridge falls back to the calling account if there is no match or no other account. From an ordinary terminal this starts with its `CLAUDE_CONFIG_DIR`, or the standard login if unset. |
| `quotaReserve` | Defaults to `0`: cached usage neither blocks jobs nor appears in agent listings. Set a positive percentage to enforce a reserve using recent readings. |
| `magicContextInJobs` | `true` switches OpenCode workers to the personal OpenCode service and its sign-ins, including Magic Context if configured. By default the bridge uses its isolated worker service and disables that plugin there. In Studio, change this setting under Configuration → Context → Worker service. It applies to all OpenCode workers. |

## Worker fields

| Field | What the bridge reads |
|---|---|
| `runs` | Required. `"opencode"`, `"claude"`, `"codex"`, or `"antigravity"`. |
| `agent` | Required for OpenCode. The exact OpenCode agent ID, including a hidden agent if configured. The agent supplies the prompt and permissions. For Antigravity, optionally name an agent from the project’s `.agents/agents` or `~/.gemini/config/agents`. |
| `model` | For OpenCode, an optional `provider/id` overriding the agent’s model. The loader strips a `#` suffix here. Set `effort` separately. For Claude Code, `fable`, `opus`, `sonnet`, or `haiku`. Missing or unrecognized aliases become `sonnet`. For Codex, use the bare model ID, or omit it to use the configured Codex model. For Antigravity, use an ID from `agy models` or omit it to use its default. |
| `effort` | Default reasoning level. OpenCode accepts the selected model’s advertised variants. Claude Code recognizes `low`, `medium`, `high`, `xhigh`, and `max`. Codex also recognizes `ultra`. Antigravity recognizes `none`, `low`, `medium`, `high`, `xhigh`, and `max`. The selected CLI and model must support the level. Omit it to use the backend’s default. A supported per-job effort can override it. |
| `readOnly` | `true` makes the bridge refuse edit jobs for this worker. Leave it out to allow both read-only and edit jobs as requested by the caller. An OpenCode agent needs global edit and shell rules that ask or deny for the bridge to run it on a read-only job. The inspection presets allow common shell commands and block others in read-only jobs, and allowed tests and checks can still write build output. |
| `disabled` | `true` keeps the entry in the file and excludes it from the bridge’s active list. |
| `description` | Text to help Claude choose the worker. The bridge reads up to 200 characters. |
| `instructions` | Claude Code appends this text to its system prompt. Codex puts it before the task prompt when starting a new session. Antigravity adds it before the task. OpenCode uses the agent’s own instructions. |
| `network` | For Codex, `true` enables network access in read-only jobs. See the caveat below. For Antigravity, `true` allows the read URL tool in read-only jobs. |

### Codex network and GitHub access

Codex edit jobs have network access. So do read-only jobs for a worker with `"network": true`. Codex’s
read-only sandbox lacks a network switch, so the bridge runs those jobs in Codex’s workspace-write
sandbox and instructs them to leave files alone. In that mode, read-only is an instruction. If `gh` is
signed in, the bridge can pass its GitHub token to these jobs, and the job can use the permissions of
that account, including actions such as pushing or posting. Omit `network` to keep read-only Codex jobs
in the read-only sandbox.

## Copy-paste worker examples

Each JSON block is a complete worker-list file. To combine examples, copy their named entries into one
`workers` object and choose one `default`.

### OpenCode agent

Choose an existing agent and sign in for its model. Terminal setup creates `deepseek-flash`. The
[worker sign-in instructions](bridge.md#signing-in-for-workers) cover credentials for the isolated profile.

```json
{
  "default": "reviewer",
  "workers": {
    "reviewer": { "runs": "opencode", "agent": "deepseek-flash", "readOnly": true,
      "description": "Review changes using the DeepSeek Flash agent." }
  }
}
```

### Claude Code in an interactive terminal

To use interactive Claude Code for bridge workers, put `claudeMode` alongside `workers`:

```json
{
  "claudeMode": "cli",
  "workers": {
    "reviewer": { "runs": "claude", "model": "sonnet", "readOnly": true }
  }
}
```

The default is `"json"` (`claude -p`). [CLI mode](bridge.md#claude-code-workers) passes prompts
on the command line and requires local transcripts. Use `session` for follow-ups. It does not refresh
the bridge's quota readings.

In the desktop app, choose **Workers → Claude Code mode → Interactive CLI**, apply to the draft,
save, then reconnect the bridge to refresh the agent's tool descriptions. Choose **Print JSON (-p)**
to switch back. Existing and new `runs: "claude"` entries share this setting. Add a worker as usual in the Workers
page or with `workers-bridge cli add review --runs claude --model haiku --read-only`.
`workers-bridge cli list` shows `interactive CLI` or `print JSON` for enabled Claude workers.
Disabled entries stay disabled. To continue a task, pass the same worker, directory, edit permission
and session ID with just the follow-up. Claude starts another process and resumes the saved conversation.
The provider determines which input tokens are still cached.

### Claude Code on another account

Sign in to the other account by running `claude` with `CLAUDE_CONFIG_DIR` set to its folder. Replace
both paths below with your own absolute paths, using forward slashes in Windows paths. This example
pins all Claude Code workers to the work login. Set `claudeWorkersUse` to `"other"` to pick whichever
listed account is different from the calling session instead, or omit both account fields to use the
calling login.

```json
{
  "claudeAccounts": ["/home/me/.claude", "/home/me/.claude-accounts/work/cli"],
  "claudeWorkersUse": "/home/me/.claude-accounts/work/cli",
  "workers": {
    "claude-review": { "runs": "claude", "model": "sonnet", "effort": "medium", "readOnly": true,
      "description": "Review on my work Claude account.", "instructions": "Report findings with file and line numbers." }
  }
}
```

### Codex/GPT

Sign in once with `codex login`. This example uses the model configured in Codex. To choose a different
GPT model, use the model ID shown by the picker for your account.

```json
{
  "workers": {
    "gpt-review": { "runs": "codex", "readOnly": true,
      "description": "Review with the GPT model configured in Codex.", "instructions": "Summarize the top three findings." }
  }
}
```

### Antigravity CLI

Run `agy` in a terminal to sign in. The CLI shares sign-in with the Antigravity desktop app.
On Windows, the installer makes `agy.exe` available on PATH. The bridge also checks
`%LOCALAPPDATA%\agy\bin\agy.exe`. Set `AGY_EXE` to use a specific executable.

```sh
workers-bridge cli add agy-review --runs antigravity --model gemini-4-hydrogen-high --effort high --agent reviewer --read-only
workers-bridge cli test agy-review
```

The test asks for `PONG` and uses Antigravity plan quota.

### A model-gateway model through OpenCode

Add the gateway’s OpenAI-compatible endpoint to your OpenCode configuration. Merge this example’s
`home-gateway` entry into `providers` in `~/.config/opencode/opencode.json` (or `.jsonc`). Change the
host and port to match your [gateway](../gateway/README.md) and select a model the
gateway lists. For a keyed gateway, make `MODEL_GATEWAY_API_KEY` available to the bridge’s environment.
A local gateway configured without authentication can omit `apiKey`.

```json
{
  "providers": {
    "home-gateway": {
      "name": "Home gateway",
      "package": "@opencode/ai/providers/openai-compatible",
      "settings": { "baseURL": "http://127.0.0.1:18090/v1", "apiKey": "{env:MODEL_GATEWAY_API_KEY}" },
      "compatibility": { "maxTokensField": "max_tokens" },
      "models": { "sonnet": { "name": "Sonnet", "capabilities": { "tools": true, "input": ["text"], "output": ["text"] } } }
    }
  }
}
```

Then point a worker at that provider’s model. The agent still controls its instructions and permissions.

```json
{
  "workers": {
    "gateway-review": { "runs": "opencode", "agent": "deepseek-flash",
      "model": "home-gateway/sonnet", "readOnly": true, "description": "Review through my gateway." }
  }
}
```

## Check a worker

Run `workers-bridge cli list` to check its name and then `workers-bridge cli test <name>`. The test sends a
small real read-only request through the bridge and can use model quota. The CLI succeeds when the
worker replies `PONG`. A failed test prints the bridge’s error or the reply it received and exits with
a failure status. Verify the backend is installed and signed in, and the named agent, model, and effort
are available. For OpenCode, also verify the agent’s permissions and the sign-in for the worker’s profile.

After the test passes, start or return to a Claude Code session with the `workers` MCP server and ask
Claude to use the worker by name. See the [bridge tools](bridge.md#tools) for job results and cancellation.
