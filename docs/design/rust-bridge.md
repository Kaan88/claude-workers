# Rust Port Plan for the Claude Workers MCP Bridge

This document evaluates porting the Node MCP bridge (`server.mjs` and its helper modules, ~5,500 lines) to Rust to cut per-session memory from ~70 MB (Node/V8, ~500 MB across 7 Claude Code sessions) to ~5–10 MB *(Rust figure unverified until measured)*.

---

## 1. Inventory of Current Bridge Responsibilities

Line counts come from the working tree at commit `847e744` (`server.mjs` 3,881 lines, `job-service.mjs` 738, `migrate.mjs` 468, `process-identity.mjs` 322, `workers.mjs` 311, `install.mjs` 213, `worker-config-edit.mjs` 177, `quota.mjs` 145, `bridge-auth.mjs` 67, `worker-config.mjs` 59, `supervisor.mjs` 9 — **6,390 lines total**, **5,532 lines** excluding `install.mjs` and `migrate.mjs`).

| Area | Primary files & lines | Approx. lines | Tricky behaviours & hard-won fixes to preserve |
|---|---|---:|---|
| **MCP protocol & tool schemas** | `server.mjs:1320-1518`, `3512-3881` | ~560 | Newline-delimited JSON-RPC 2.0 over stdio (`server.mjs:3864`). Five tools: `run`, `result`, `message`, `cancel`, `list`. Descriptions must stay under Claude Code's ~2,048-char cut (`f460770`, `server.mjs:969`). `notifications/cancelled` aborts a waiting `result` without marking replies delivered (`server.mjs:3710-3713`, `3766`). `notifications/progress` every 20 s (`WORKERS_PROGRESS_MS`) keeps long waits alive (`server.mjs:3767-3771`). `WORKERS_TASKS=1` enables protocol `2026-07-28` (`server/discover`, `tasks/get`, `tasks/cancel`, `resultType: "complete"\|"task"`, `LOOK_AGAIN_MS` anti-polling throttle; `server.mjs:3539-3564`, `3660-3690`, `3749-3756`). `watchFile` on `workers.json`, legacy workers file, and `quota.json` emits `notifications/tools/list_changed` (`server.mjs:3859-3862`). Uncaught errors and broken stdout pipes must never crash the server (`fb3fd5c`, `server.mjs:3520-3526`, `3843-3850`). |
| **Worker config & validation** | `worker-config.mjs:1-59`, `worker-config-edit.mjs:1-177`, `server.mjs:93-148`, `671-714`, `1018-1318` | ~520 | Strict allowlist mode vs `WORKERS_ALLOW_ANY=1` (`server.mjs:93`, `1291-1318`). Fallback to implicit default OpenCode worker + legacy `~/.claude/claude-workers.json` when `workers.json` is absent (`worker-config.mjs:30-41`). Keeps last good list if a hand-edited file has broken JSON (`server.mjs:103-116`). Pre-flight `checkArgs` rejects leading dashes (prevents CLI flag injection such as `--auto` as a session id), control chars, non-existent `directory`, and resolves relative `files` (`897fff8`, `server.mjs:1219-1256`). `envNumber` guards against `NaN` typos (`1d9a64b`, `server.mjs:342-347`). Model exclude regex (`WORKERS_OPENCODE_MODEL_EXCLUDE`) and live-reloaded `blocked-models.json` (`70457f6`, `e2630ac`, `server.mjs:679-713`). |
| **OpenCode runner & shared service** | `job-service.mjs:1-738`, `supervisor.mjs:1-9`, `bridge-auth.mjs:1-67`, `server.mjs:717-1004`, `1846-1965`, `2306-2332`, `2476-2540`, `2612-2634`, `2759-2864`, `2925-2972` | ~1,450 | Isolated worker profile (`~/.config/claude-workers/job-service`) strips `@cortexkit/opencode-magic-context` and enables native compaction (`a483703`, `job-service.mjs:78-92`). Extracts literal provider keys into `WORKERS_PROVIDER_<sha256>` env vars so keys stay out of generated config (`job-service.mjs:112-126`). Cross-process Lamport bakery lock (`job-service.mjs:225-254`). Independent `supervisor.mjs` owns the `opencode serve --service` child, retires after 10 min idle, kills hung service after 90 s (270 s on cold start; `job-service.mjs:390-454`). Verifies listener PID + birth + OS socket ownership on the **exact** connected TCP socket before sending HTTP Basic auth (`93d4167`, `job-service.mjs:194-219`). Config refresh drains active service with 2-min wait and max 3 compatible fallbacks (`37a0dc9`, `1327d69`, `job-service.mjs:524-562`). Falls back to `--standalone` with 10-min overlap chain cap (`job-service.mjs:571-587`). Direct HTTP `/api/session/*` probing avoids `opencode api` CLI restarting the service (`server.mjs:717-773`). Auto-resumes up to 2 times on `ECONNRESET` service drops (`d8672e1`, `server.mjs:1880-1886`, `2927-2972`). Refuses to coexist with legacy 3.4.0 bridges/services (`job-service.mjs:282-286`, `514-518`). |
| **Codex app-server runner** | `server.mjs:48-60`, `79-80`, `143-185`, `246-258`, `423-459`, `2120-2305`, `2561-2593`, `2680-2756`, `3085-3105` | ~420 | Speaks JSON-RPC over stdio to `codex app-server` (`b925038`, `server.mjs:2120-2261`): `initialize` -> `initialized` -> `thread/start` or `thread/resume` -> `turn/start`. Unarchives archived sessions via `thread/unarchive` with fallback to `codex unarchive <id>` CLI (`c1952e5`, `server.mjs:2157-2173`). Rejects interactive server-initiated approval/elicitation requests (`server.mjs:2218-2223`). Per-job isolated temp dir under `<state>/codex-tmp/<id>-XXXXXX` keeps Windows sandbox off user Temp; retains temp if app-server crashes with unverified descendants (`ba60b34`, `325206d`, `server.mjs:428-459`, `2680-2684`). Network jobs pass `GH_TOKEN` + OpenSSL git config because Codex's Windows sandbox user cannot see host sign-ins (`76067dd`, `server.mjs:2575-2584`). Edit jobs get `CODEX_SANDBOX_NOTE` to escalate out-of-workspace builds (`5f9ec20`, `server.mjs:254-258`). Scans `~/.codex/generated_images/<session>/` for generated images (`server.mjs:155-167`). Forces completion after 1.5 s if app-server ignores stdin EOF (`server.mjs:2752`, `3085-3094`). |
| **Claude Code runner** | `server.mjs:29-46`, `259-333`, `2012-2118`, `2608-2611`, `2743-2744`, `3113-3119` | ~230 | Runs `claude -p --output-format stream-json --input-format stream-json --verbose --strict-mcp-config` (`685b638`, `server.mjs:277-286`). Keeps stdin open across turns for steering; tracks `user_message_uuids` receipts; applies a settle grace timer (`min(15s, idleMs/2)`) before closing stdin (`server.mjs:2047-2118`). Multi-account selection (`claudeAccounts` + `claudeWorkersUse: "same"\|"other"\|<dir>`) using `oauthAccount.accountUuid` from `.claude.json` (`5cc9ca9`, `server.mjs:293-333`). Appends `CLAUDE_LONG_COMMANDS` on edit jobs so workers use `run_in_background` for >10 min builds (`server.mjs:262-266`). |
| **Antigravity (`agy`) runner** | `server.mjs:61-77`, `188-245`, `2334-2459`, `2594-2607`, `2757-2758`, `3106-3112` | ~260 | Runs `agy --input-format stream-json --output-format stream-json --print=` (`4c25033`, `server.mjs:2594-2607`). Edit jobs use `--mode auto` and fail fast if init/stderr warns of fallback from auto mode (`server.mjs:2338-2342`, `2376-2380`). Strips PowerShell `InitializeDefaultDrives` noise from output (`server.mjs:2334-2336`). Read-only jobs pass JSON `--settings` with RE2-safe regex allow/deny rules (including no-lookahead `git branch` rule and `git grep -o/--open-files-in-pager` denial; `9568a62`, `server.mjs:189-223`). Auto-continues up to 3 times if headless mode denies an unlisted command (`server.mjs:2417-2427`). Pre-checks `agy usage --json` (20 s timeout, 60 s shared cache; `server.mjs:225-245`). |
| **Read-only enforcement** | `server.mjs:187-223`, `246-248`, `267-286`, `802-809`, `1092-1094`, `2501-2502`, `2568-2574`, `2597-2598`, `2629` | ~120 | Enforced per runner, not just prompted: OpenCode omits `--auto` and checks `guardedAgent` (last matching `*` rule for both `edit` and `shell` must not be `allow`, checked against project-effective rules; `4533f10`, `9029651`). Claude uses `--permission-mode dontAsk` + `--disallowedTools` for write tools and `git diff/log/show --output*` (`e62cd83`). Codex uses `sandbox_mode="read-only"` + `approval_policy="never"` (unless worker has `network: true`, which uses `workspace-write` + prompt note; `22622f8`, `5050e41`). Antigravity uses `toolPermission: "request-review"` + explicit allow/deny regex rules (`server.mjs:218-223`). Read-only workers always decline `allow_edits: true` (`server.mjs:809`). |
| **State files & cross-instance coordination** | `server.mjs:367-421`, `475-668`, `1520-1718`, `3131-3505` | ~700 | Shared `WORKERS_STATE_DIR` (recreated if deleted under a running server; `cffeef1`, `server.mjs:581-589`, `1641-1648`). Machine-wide (`all.N`) and per-local-model (`local-<sha1>.N`) exclusive `wx` slot files with 5 s `utimes` heartbeat and 30 s staleness (`ef58cc2`, `ee32060`, `db9d25a`). Instance token files `instances/<pid>` distinguish reused PIDs (`aa9a23b`, `server.mjs:1536-1587`). Cross-session `<id>.cancel` files polled every 1 s (`c8de442`). Lost-job reconciliation persists `status: "lost"`, drops slots, expires after 24 h (`dfbdf79`, `server.mjs:3263-3297`). Progress writes retry on Windows sharing violations (`617cef2`, `server.mjs:2006`, `2912-2916`). Label slugs (`job_<pid36>_<n>-<slug>`) resolve by short or full id (`0207bb0`, `server.mjs:1596-1610`). |
| **Timeouts, idle & background work** | `server.mjs:349-361`, `1757-1828`, `2865-2923` | ~180 | Three limits: wall-clock (`WORKERS_TIMEOUT_MS`, 60 m, max 4 h), plain idle (`WORKERS_IDLE_MS`, 20 m), tool/background idle (`WORKERS_TOOL_IDLE_SECONDS`, 45 m). OpenCode tool calls are probed via `session.message.list` (fallback `session.messages`) every `PROBE_MS` (30 s) when silent inside an open step (`603cf4e`, `server.mjs:1864-1876`, `2873-2890`). Recognizes OpenCode `background_wait` and Claude `background_tasks_changed` so background builds count as in-flight activity (`74882c7`, `server.mjs:1794-1806`). |
| **Steering messages** | `server.mjs:2047-2118`, `2187-2202`, `2306-2332`, `2356-2375`, `2760-2822`, `3140-3261` | ~300 | `message { job, text }` (`8014e49`, `d68d409`). OpenCode posts `delivery: "steer", resume: false` to `/api/session/<id>/prompt`, polls `/message/<id>` for delivery, and withdraws undelivered messages via `DELETE /inbox/<id>` on idle/finish (`9325052`, `server.mjs:2311-2332`, `2791-2818`). Claude writes stream-json user frame (`685b638`). Codex sends `turn/steer` with `clientUserMessageId` correlation (`6bc4b91`). Antigravity queues next-turn user frame. Cross-instance relay via `<id>.<uuid>.message` files with `relayMessageOnce` idempotency (`cd44d4b`, `server.mjs:3162-3240`). |
| **Resume & session routing** | `server.mjs:1258-1318`, `1830-1844`, `2476-2482`, `2512-2531`, `2703-2710` | ~130 | Looks up prior session in memory + state folder to route back to the worker/runner that started it (`server.mjs:1259-1286`). Prevents crossing worker vs personal OpenCode DB (`server.mjs:2479-2480`). Verifies unknown sessions in OpenCode DB before starting (`server.mjs:2512-2518`). Refuses duplicate concurrent runs on the same OpenCode session and retries pending inbox cleanup (`server.mjs:2519-2531`). |
| **Plan quota & reserve** | `quota.mjs:1-145`, `server.mjs:225-245`, `1133-1157`, `2467-2475`, `2976-2990` | ~210 | Parses Codex `account/rateLimits/updated`, Claude `rate_limit_event`, and Antigravity `agy usage --json` into normalized windows (`4d93ef4`, `accd954`). Strips raw rate-limit frames from `.jsonl` logs so account details are not persisted (`server.mjs:2983-2990`). Serializes `quota.json` updates under `lockWorkers`. Refuses new jobs when tightest unexpired window is rejected or below `quotaReserve`% (default 5%). |
| **Process identity & Windows trees** | `process-identity.mjs:1-322`, `server.mjs:1568-1578`, `1720-1742`, `2652-2661`, `2716-2742` | ~380 | Cross-platform process `birth(pid)` (Windows: persistent PowerShell `lineHelper` using `.NET Process.StartTime.Ticks` with CIM `~ticks` fallback; Linux: `<boot_id>:<starttime>`; macOS: `ps -o lstart=`). `processDescendants`, `ancestors`, `commandLines`, `ownsPort` (`netstat.exe` / `/proc/net/tcp` / `lsof`). Windows process-tree kill via `taskkill.exe /PID <p> /T /F` (Unix: `kill(-pid, SIGKILL)`). Windows `independentNode` launches `supervisor.mjs` via `Win32_Process.Create` (outside host kill-on-close Job Object) and hands over the full environment over loopback with a one-time 32-byte hex token (`process-identity.mjs:268-322`). |
| **Env scrubbing & nested-worker refusal** | `server.mjs:168-181`, `316-333`, `1446-1467`, `2674`; `job-service.mjs:178-192` | ~110 | Strips `CLAUDE*`, `ANTHROPIC_*`, `OPENCODE_PASSWORD`, `OPENCODE_SERVER_PASSWORD`, `WORKERS_PROVIDER_*` (and `*_API_KEY`/`*_TOKEN` for service-backed OpenCode clients). Sets `WORKERS_INSIDE_WORKER=<jobId>` on every worker and `"the worker service"` on OpenCode serve. Copies started under a worker (detected via env var or `ancestors()` matching a running job's `childPid`) refuse `run` unless `WORKERS_ALLOW_NESTED=1` (`7e93475`, `server.mjs:1456-1465`). |
| **Logs & startup pruning** | `server.mjs:388-421`, `437-459`, `2640-2647`, `3242-3252` | ~110 | Writes raw event stream to `<state>/<id>.jsonl` (best effort; errors ignored). Startup timer (5 s) prunes files older than `WORKERS_KEEP_DAYS` (default 3) if not pending/lost/having pending OpenCode messages; truncates `clients.jsonl` at 256 KB; prunes old `codex-tmp` dirs (`server.mjs:390-459`). Minute timer sweeps lost jobs and stale `.message` files (`server.mjs:3857`). |
| **`workers.mjs` CLI** | `workers.mjs:1-311` | 311 | Subcommands: `list`, `add` (flags or interactive guided wizard with live OpenCode/Codex/Agy discovery), `remove`, `default`, `test` (runs read-only PONG smoke test via `server.mjs`). Preserves unknown JSON keys and exact numeric formatting via `memberText`/`patchMembers` under `lockWorkers` (`7293410`, `19c2741`). |
| **Install & 4.0.0 migration** | `install.mjs:1-213`, `migrate.mjs:1-468` | 681 | Migrates pre-4.0.0 `opencode`/`deepseek-flash` installs, settings, env vars, and permission rules with `.bak-<stamp>` backups; registers `workers` in every Claude account's `.claude.json` and Claude Desktop; configures `deepseek-flash` OpenCode agent; runs optional smoke test. |

---

## 2. Reuse from `gateway/` and `desktop/`

### What exists and how much is reusable

| Existing module | What it does today | Direct reuse in Rust bridge? |
|---|---|---|
| `desktop/src/local/worker_lock.rs` (359 lines) | Native Win32 `OpenProcess` + `GetProcessTimes` (`ticks + 504_911_232_000_000_000`), Linux `/proc/<pid>/stat` + `boot_id`, macOS `ps`; `same_birth`; `WorkerFileLock` + `MutationGuard` (`.claim-*` / `.guard-N` hard-link lock matching `worker-config-edit.mjs`). | **High — reuse directly.** Already interoperates with Node's `worker-config-edit.mjs` and replaces PowerShell for `birth(pid)` on Windows. |
| `desktop/src/local/quota.rs` (146 lines) | `WorkerQuotas`, `PlanReading`, `QuotaWindow`, `worker_label`, `worker_quota_file` (matches `quota.json` schema and Antigravity group slug fallback). | **High — reuse directly** and extend with serializers + stream parsers (`codexQuota`, `claudeQuota`, `antigravityQuota`) and `quotaStore` write-under-lock. |
| `desktop/src/local/workers.rs` (373 lines) | `WorkerRuns`, `valid_worker_name`, `valid_cli_model`, `WORKER_MODELS`, `WORKER_EFFORTS`, `CODEX_EFFORTS`, `AGY_EFFORTS`, `effective_default_worker`, `check_workers`. | **High — reuse directly** for `workers.json` parsing/validation. |
| `desktop/src/local/paths.rs` (229 lines) | `LocalPaths`, `unmigrated()`, `registered_server()`, `registered_mcp_command()`. | **Medium — reuse path resolution.** Note: `registered_server` / `registered_mcp_command` (`paths.rs:142-179`) currently match only `server.mjs` and must be updated for a Rust binary. |
| `desktop/src/local/jsonc.rs` (187 lines) | `decode_jsonc`, `patch_jsonc` (CST-preserving JSON/JSONC edits via `jsonc-parser`). | **High — reuse directly** for OpenCode config parsing (`job-service.mjs:94-98`) and `workers.json` editing (`workers.mjs`). |
| `desktop/src/local/runtime.rs` (580 lines) | `select_opencode_program` (`runtime.rs:24-51`), `antigravity_models` / `parse_antigravity_models` (`runtime.rs:54-87`). | **Medium — reuse executable lookup & agy model parser.** |
| `gateway/src/codex.rs` (887 lines) | Runs `codex exec - --json --ephemeral --ignore-user-config --ignore-rules` (locked-down stateless inference). | **Low.** Bridge uses stateful `codex app-server` JSON-RPC (`thread/start`, `thread/resume`, `thread/unarchive`, `turn/start`, `turn/steer`, `turn/interrupt`). Only small helpers (`toml_string`, `valid_model_name`, `CODEX_HOME` resolution) transfer. |
| `gateway/src/codex_rollout.rs` (186 lines) | Scans Codex private rollout `.jsonl` for image tool moderation errors. | **None.** Bridge reads `~/.codex/generated_images/<session>/` directly (`server.mjs:155-167`). |
| `gateway/src/agy.rs` (432 lines) | Runs locked-down `agy --agent gateway` with `tools: []` and `commandExecutionPolicy: off`. | **Low.** Bridge runs full coding-agent `agy` (`--mode auto` or inspection regex `--settings`, multi-turn queue, auto-continue on denied commands). Only `EFFORTS`, `user_message_line`, and stream event field names overlap. |
| `gateway/src/cli.rs` (522 lines) | Runs locked-down `claude -p --tools "" --no-session-persistence --setting-sources ""`. | **Low.** Bridge runs full Claude Code with session persistence, `--input-format stream-json`, `--permission-mode auto\|dontAsk`, `--allowedTools`/`--disallowedTools`. |
| `gateway/src/run.rs` (2,404 lines), `mcp.rs` (159 lines), `limits.rs` (286 lines), `usage.rs` (402 lines) | HTTP API gateway run actor, loopback HTTP MCP tool-callback server, gateway config limits, gateway request usage counters. | **None directly.** Different protocols and responsibilities; only Tokio child-process management idioms and `rustix` Unix process-group kill patterns (`gateway/Cargo.toml:71`) are useful references. |

### Shared crate (`crates/workers-core`): worth extracting?

**Yes**, if the Rust port proceeds. `desktop/` currently has its own standalone `[workspace]` (`desktop/Cargo.toml:12`) and already depends on `model-gateway = { path = "../gateway" }`. Extracting a small, zero-UI, zero-async `crates/workers-core` crate avoids duplicating the exact on-disk lock/schema logic between `desktop/` and `bridge/`:

What goes into `crates/workers-core`:
1. **Process identity & birth stamps** (from `desktop/src/local/worker_lock.rs:204-276`): `process_birth`, `same_birth`, plus `alive`, `ancestors`, `process_descendants`, `owns_port`.
2. **Worker file lock & atomic replace** (from `desktop/src/local/worker_lock.rs` + `desktop/src/local/mod.rs`): `WorkerFileLock`, `MutationGuard`, Windows-retry atomic rename.
3. **`workers.json` schema & validation** (from `desktop/src/local/workers.rs`): `WorkerRuns`, `WorkerConfig`, `worker_settings`, `implicit_workers`, `valid_worker_name`, `valid_cli_model`, effort/model constants.
4. **Quota store & formatting** (from `desktop/src/local/quota.rs` + `quota.mjs`): `WorkerQuotas`, `PlanReading`, `QuotaWindow`, `tightest_quota`, `quota_text`, `quota_plan`, stream parsers (`parse_codex_quota`, `parse_claude_quota`, `parse_agy_quota`), locked write.
5. **Paths & JSONC** (from `desktop/src/local/paths.rs` and `jsonc.rs`): `WORKERS_HOME`, `WORKERS_STATE_DIR`, `WORKERS_FILE`, `unmigrated()`, `decode_jsonc`, `patch_jsonc`, `without_magic`.

Do **not** put `gateway/` inference runners (`codex.rs`, `agy.rs`, `cli.rs`, `run.rs`) in `workers-core`: their safety lockdown models are intentionally opposite (gateway strips all local tools; bridge runs local coding agents).

---

## 3. On-Disk Format Compatibility (Mixed Node + Rust Instances)

During rollout, Node and Rust bridge instances will share the same `WORKERS_STATE_DIR` and `WORKERS_HOME`. Every on-disk format must remain byte- and schema-compatible:

| Path | Writer(s) | Exact schema / rules to preserve |
|---|---|---|
| `<state>/<id>.json` | Owner bridge; peer bridges on lost reconciliation or OpenCode withdrawal | Job id regex: `^job_[a-z0-9]+_\d+(?:-[a-z0-9-]+)?$` (`pid.toString(36)`, counter, optional 32-char slug; `server.mjs:1523`, `1594-1598`). CamelCase JSON fields: `id`, `owner` (u32 PID), `instance` (16-char hex), `status` (`"queued"\|"running"\|"done"\|"failed"\|"timeout"\|"cancelled"\|"lost"`), `started` (epoch ms), `running?`, `finished?`, `lastEvent?`, `directory`, `session`, `timeoutMs`, `idleMs`, `toolIdleMs`, `lastTool`, `files` (string[]), `reply`, `ok` (bool), `log`, `label?`, `worker?`, `model`, `effort?`, `waitPool?`, `childPid?`, `childBirth?`, `inFlight?` (`{label, since}`), `retry?`, `note?`, `profileNote?`, `previousConfig?`, `resumed?`, `tools?`, `peakIdleMs?`, `images?`, `serviceMode?` (`"worker"\|"standalone"\|"owner"`), `magicContext?`, `messageRelay?` (bool), `messages?` (`[{id, delivered, withdrawn?, unconfirmed?}]`). Atomic write via `<id>.json.<pid>.tmp` + rename (`server.mjs:1633-1658`). |
| `<state>/<id>.jsonl` | Owner bridge | Raw newline-delimited stdout from worker CLI, with Codex `account/rateLimits/updated` and Claude `rate_limit_event` lines stripped (`server.mjs:2976-2990`). Bridge resume notices written as `{"type":"bridge","note":...,"errors":...}\n` (`server.mjs:2931`). |
| `<state>/<id>.cancel` | Any peer bridge | Plain text containing requester PID (`String(process.pid)`). Presence signals cancel; owner unlinks on finish (`server.mjs:1612-1628`). |
| `<state>/<id>.<uuid>.message` | Peer bridge (request), owner bridge (reply) | Atomic JSON `{ "instance": "<16-hex>", "deadline": <epoch_ms>, "text": "..." }`. Owner overwrites atomically with `{ "reply": [<text>] }` or `{ "reply": [<text>, true] }`. Peer unlinks in `finally` (`server.mjs:3162-3240`). |
| `<state>/slots/<pool>.<idx>` | Any bridge | Created with `O_CREAT \| O_EXCL` (`wx`). Pool is `"all"` or `"local-" + sha1(ref.toLowerCase())[0..12]`. Content: `{"pid":<u32>,"job":"<id>"}`. Touched (`utimes`) every 5 s; stale after 30 s or dead owner or non-pending job status (`server.mjs:485-625`). |
| `<state>/instances/<pid>` | Each bridge | Raw 16-char lowercase hex token (no newline), rewritten every 5 s (`SLOT_BEAT_MS`). Unlinked on clean exit. Stale after 30 s (`server.mjs:1541-1587`). |
| `<state>/quota.json` (+ `.lock`, `.claim-*`, `.guard-N`) | Any bridge (writer), desktop (reader) | Map of plan key (`"claude"`, `"codex"`, `"codex/<tier>"`, `"antigravity/<group>"`) -> `{"readAt":<ms>,"groupName?":"...","windows":[{"name":"...","remaining":0..1,"resetsAt":<epoch_s>,"rejected":bool,"resetLabel":"..."}]}`. Updated atomically under `lockWorkers` (`quota.mjs:99-123`). |
| `<state>/catalog-<sha1[0..10]>.json` | Any bridge | Cache key: `sha1(JSON.stringify([cwd.toLowerCase(), personal ? "personal" : OPENCODE_DB]))[0..10]`. JSON `{at, models, agents, defaultModel}` (`server.mjs:714`, `847-855`). |
| `<state>/clients.jsonl` | Any bridge | Append-only JSONL `{at, pid, name, protocol, version, methods, tasks, capabilities?}`; unlinked when >256 KB (`server.mjs:395-396`, `3588-3590`). |
| `<state>/codex-tmp/<id>-XXXXXX/` | Owner bridge | Per-job Codex temp directory (`server.mjs:387`, `437-459`, `2682-2684`). |
| `<home>/workers.json` (+ `.lock`, `.claim-*`, `.guard-N`) | `workers.mjs`, desktop | JSON object `{default?, claudeAccounts?, claudeWorkersUse?, magicContextInJobs?, quotaReserve?, workers: {...}}`. Unknown fields and numeric tokens preserved on edit; locked via `MutationGuard` hard-link protocol (`worker-config-edit.mjs:74-142`, `desktop/src/local/worker_lock.rs:96-202`). |
| `<home>/blocked-models.json` | User | `{"blocked": ["provider/id", ...]}` (`server.mjs:682-705`). |
| `<home>/job-service.json` | Any bridge | Contract v1: `{"version":1,"env":{OPENCODE_CONFIG_DIR,XDG_STATE_HOME,XDG_DATA_HOME,OPENCODE_DB},"registration":"...","sourceConfig":"...","workers":"...","address":string\|null}` (`job-service.mjs:259-264`). |
| `<home>/job-service/generation.json` | Coordinator & supervisor | `{"hash":"<sha256>","files":[...],"pid":u32\|null,"birth":string\|null,"port?":u16,"launch?":uuid\|null,"requested?":ms,"spawning?":bool,"stopping?":ms,"privateSince?":ms,"configDrain?":{"fallbacks":u32}}` (`job-service.mjs:174`, `319`, `327`, `397`, `529`, `580`). |
| `<home>/job-service/admission/<uuid>` | Coordinator & supervisor | Lamport bakery ticket `{"pid":u32,"birth":"...","ticket":u32}` (`job-service.mjs:225-254`). |
| `<home>/job-service/clients/<pid>-<uuid>-{service,private}` | Coordinator | Lease `{"pid":u32\|null,"birth":"...","session?":"...","title?":"...","child?":{"pid":u32,"birth":"..."}}` (`job-service.mjs:590-603`). |
| `<home>/job-service/state/opencode/service.json` | OpenCode | Written by OpenCode (`{pid, url, password}`). Never trust without birth + OS port-ownership verification (`job-service.mjs:194-219`, `265-271`). |

**Birth-stamp interoperability**: Windows stamps must use .NET ticks (`FILETIME_100ns + 504_911_232_000_000_000`, or `~<ticks>` when approximate), Linux `<boot_id>:<starttime>`, macOS C-locale `ps -o lstart=`. `desktop/src/local/worker_lock.rs:204-276` already implements this exact format.

**Atomic replacement on Windows**: must retry `rename` on `EPERM`/`EACCES`/`EBUSY` (up to 80 attempts with 2–25 ms backoff) because concurrent readers briefly hold handles (`job-service.mjs:57-66`).

---

## 4. Tests as the Specification

### Classification of the existing test suite

| Test file | Total tests | Black-box (reusable against Rust binary) | Mixed (server + direct JS) | Direct JS unit tests (port to Rust `#[test]`) | Sub-suite runners |
|---|---:|---:|---:|---:|---:|
| `test/test.mjs` | **95** | **65** *(58 pure + 7 using `birth()` only as harness helper)* | **5** | **23** | **2** |
| `test/workers-cli.mjs` | **15** | **15** *(14 pure CLI + 1 using `birth()` for lock test; 4 use `guide()` TTY spoof)* | 0 | 0 | 0 |
| `test/migrate.mjs` | **10** | 0 | 0 | **10** *(imports `migrate.mjs` directly)* | 0 |
| `test/coordination.mjs` | **1 script** *(~20 assertions)* | 0 | 0 | **1 script** *(imports `job-service.mjs` & `process-identity.mjs`)* | 0 |

In `test/test.mjs`:
- **65 black-box tests** drive the real bridge strictly over MCP stdio against `test/fake-opencode.mjs` and `test/fake-agy.mjs` (fake executables hard-linked from `node.exe` and driven by `NODE_OPTIONS`). Seven of these (#32 `L622`, #35 `L713`, #63 `L1371`, #66 `L1413`, #67 `L1421`, #68 `L1441`, #86 `L1907`) call `birth()` from `process-identity.mjs` only as a harness helper to inspect fake child PIDs or seed synthetic state files; they exercise the bridge binary completely black-box.
- **5 mixed tests** drive `Server` over stdio AND call a direct `bridge.*` export:
  - `#46` (`test/test.mjs:932-962`): `bridge.agyReadOnlySettings`
  - `#54` (`test/test.mjs:1109-1115`): `bridge.listLine`
  - `#59` (`test/test.mjs:1280-1313`): `bridge.CODEX_SANDBOX_NOTE`
  - `#72` (`test/test.mjs:1507-1540`): `bridge.checkArgs`
  - `#88` (`test/test.mjs:1939-1966`): `bridge.labelSlug`
  Splitting the 1–3 direct assertions into Rust unit tests makes all 5 server flows reusable black-box (raising black-box coverage in `test/test.mjs` to **70/95**).
- **23 pure direct-JS tests** in `test/test.mjs` (must become Rust unit tests), by exported symbol:
  1. `bridge.guardedAgent`, `bridge.workerDeclinesEdits` — `#1` (`L62`, shared `test/agent-permission-fixtures.json`)
  2. `bridge.slotIsStale` — `#2` (`L70`)
  3. `bridge.idleVerdict` — `#3` (`L80`), `#5` (`L99`)
  4. `bridge.idleReason` — `#4` (`L90`), `#5` (`L99`)
  5. `bridge.backgroundUpdate` — `#5` (`L99`)
  6. `bridge.CLAUDE_LONG_COMMANDS` — `#6` (`L119`), `#76` (`L1573`)
  7. `bridge.toolLabel` — `#7` (`L124`)
  8. `bridge.findRunningTool` — `#8` (`L132`)
  9. `bridge.statsLine` — `#9` (`L142`)
  10. `bridge.resumeNote` — `#10` (`L147`)
  11. `bridge.listLine` — `#11` (`L155`)
  12. `bridge.envNumber` — `#12` (`L164`)
  13. `bridge.ownerAlive` — `#13` (`L176`)
  14. `process-identity.ancestors` — `#14` (`L195`)
  15. `bridge.relayMessageOnce` — `#17` (`L324`)
  16. `bridge.agyReadOnlySettings` (+ `fake-agy.commandPermission`) — `#45` (`L920`)
  17. `quota.antigravityQuota`, `quota.tightestQuota` — `#52` (`L1081`)
  18. `bridge.codexCommand`, `bridge.absorbCodex`, `bridge.codexImages` — `#58` (`L1230`)
  19. `bridge.cleanupCodexTemp`, `process-identity.processDescendants` — `#69` (`L1456`)
  20. `bridge.claudeArgs` — `#76` (`L1573`)
  21. `bridge.workerConfigDir` — `#79` (`L1659`)
  22. `bridge.serviceDropped`, `bridge.waitLimit`, `bridge.readWorker` — `#80` (`L1686`)
  23. `bridge.withoutMagic` — `#81` (`L1698`)

### Harness changes to target either Node or Rust

1. **`test/test.mjs` (`Server` constructor, `test/test.mjs:215-244`)**:
   - Read `const bridgeBin = process.env.WORKERS_BRIDGE_BIN || "";`.
   - When `bridgeBin` is set, spawn `spawn(bridgeBin, [], { stdio: ["pipe", "pipe", "inherit"], env: this.env })` instead of `spawn(process.execPath, [serverFile], ...)`.
   - Keep `NODE_OPTIONS` in `this.env`! The Rust binary ignores `NODE_OPTIONS`, while the fake CLI child processes (`opencode.exe`, `codex.exe`, `claude.exe`, `agy.exe`, hard-linked to `node.exe`) inherit it and run `fake-opencode.mjs` / `fake-agy.mjs` unchanged.
   - Set `FAKE_SERVER: bridgeBin || serverFile` and update `test/fake-opencode.mjs` (used by `#73` nested-bridge test) to spawn `FAKE_SERVER` directly when it does not end in `.mjs`.
   - Gate Part 1 + the 23 direct-JS tests + 2 sub-suites behind `if (!bridgeBin)` (or a `--blackbox-only` flag) when running against Rust.
2. **`test/workers-cli.mjs` (`test/workers-cli.mjs:47-57`)**:
   - Read `WORKERS_CLI_BIN`; when set, spawn `[bridgeBin, "cli", ...args]` (or a dedicated `workers` binary).
   - For the 4 interactive `guide()` tests (`test/workers-cli.mjs:53-84`), which currently spoof `isTTY` via `NODE_OPTIONS=--import tty.mjs`, pass an env hook `WORKERS_FORCE_TTY=1` honored by the Rust CLI when running under tests (since Rust ignores `NODE_OPTIONS`).

---

## 5. Architecture of the Rust Bridge

### Crate layout

```text
crates/
  workers-core/        # Shared library (used by both desktop/ and bridge/)
    src/
      lib.rs
      identity.rs      # process_birth, same_birth, alive, ancestors, descendants, owns_port
      lock.rs          # WorkerFileLock, MutationGuard, atomic_write_retry
      workers.rs       # workers.json schema, validation, implicit/legacy fallback
      quota.rs         # quota.json store, tightest window, Codex/Claude/Agy parsers
      paths.rs         # WORKERS_HOME, WORKERS_STATE_DIR, unmigrated(), exe discovery
      jsonc.rs         # JSONC decode/patch + without_magic + provider_secrets
bridge/                # New crate (single binary: workers-bridge / workers-bridge.exe)
  Cargo.toml
  src/
    main.rs            # Dispatch: (no args) MCP stdio | cli | auth | supervise
    mcp.rs             # JSON-RPC 2.0 stdio loop, 2025-06-18 + 2026-07-28 tasks, tool schemas
    state.rs           # JobState, slots, instances, cancel, lost sweep, message relay, pruning
    job.rs             # Job lifecycle, wall/idle/tool-idle timers, stats, summaries, caps
    env.rs             # Env scrubbing, nested-worker check, Claude multi-account selection
    runner/
      mod.rs           # Runner trait / enum dispatch
      claude.rs        # claude -p stream-json + stdin steering + UUID delivery tracking
      codex.rs         # codex app-server JSON-RPC + unarchive + codex-tmp + image scan
      agy.rs           # agy stream-json + read-only RE2 rules + auto-mode check + usage
      opencode.rs      # opencode run + service-drop auto-resume + inbox steer/withdraw
    service/
      mod.rs           # job-service coordinator: Lamport bakery, leases, config drain, HTTP API
      supervisor.rs    # Independent OpenCode service supervisor (replaces supervisor.mjs)
    cli.rs             # `workers` CLI (list, add, remove, default, test)
    auth.rs            # `bridge-auth` subcommand (list, login, logout, status, key, prune)
```

One binary (`workers-bridge`) with subcommands (`workers-bridge` for MCP stdio, `workers-bridge supervise <token>`, `workers-bridge auth ...`, `workers-bridge cli ...`) eliminates shipping 4 separate binaries and guarantees identical version/config behavior across the server and its supervisor.

### Sync vs Async runtime

**Use `tokio` with `flavor = "current_thread"`** (single-threaded async runtime), NOT `rt-multi-thread` and NOT one-OS-thread-per-pipe:
- **Memory**: `rt-multi-thread` spawns N worker threads (each with a 2 MB default stack on Windows = 16–32 MB committed/reserved on an 8–16 core PC). `current_thread` uses 1 OS thread for the entire MCP server, all child stdout/stderr/stdin pipes, timers, and loopback HTTP calls to OpenCode, keeping private memory in the ~4–8 MB range *(unverified until measured)*.
- **Consistency with `gateway/`**: `gateway/Cargo.toml:40` already uses `tokio = { version = "1", features = ["macros", "net", "io-util", "process", "signal", "sync", "time"] }`, `serde`, `serde_json`, `sha2`, `getrandom`, `subtle`, and `rustix` (Unix). `bridge/` can reuse the exact same Tokio/serde versions and `http1` over a pre-connected `tokio::net::TcpStream` (matching `job-service.mjs:198-218` socket-pinning before Basic auth, without pulling in `reqwest` or TLS!).
- **One exception**: OpenCode local-server liveness probe (`server.mjs:838`, `GET <baseURL>/models`) only hits local HTTP (`localhost`/`127.0.0.1`/LAN), which raw HTTP/1.1 or `hyper` handles without TLS. (If a local server uses HTTPS, a minimal check or `ureq` can be considered, though `server.mjs` only probes `isLocal` URLs.)

### JSON-RPC / MCP handling

- Read stdin line-by-line via `tokio::io::BufReader::lines()`.
- Deserialize into `serde_json::Value`; dispatch each request in a `tokio::task::spawn_local` (or `tokio::spawn` on `current_thread`) so a blocking `result` wait does not stall `cancel`, `message`, `list`, `tasks/get`, or `notifications/cancelled`.
- Serialize all stdout writes through a single `mpsc::UnboundedSender<String>` writer task so lines never interleave and a broken pipe triggers clean `shutdown()`.

### Process spawning & Windows process trees

This is a **major win** over Node:
- **No PowerShell helpers**: `process-identity.mjs` spawns `powershell.exe` for `birth()` (a persistent `lineHelper`), `processDescendants()`, `ancestors()`, `commandLines()`, and `Win32_Process.Create`. On Windows, each PowerShell instance costs ~40–60 MB RAM and 300–800 ms startup.
- **Native Win32 via `windows-sys`** (already in `desktop/Cargo.toml:46`):
  - `birth(pid)`: `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE)` + `GetProcessTimes` (already written in `desktop/src/local/worker_lock.rs:214-245`).
  - `ancestors()` & `processDescendants()`: `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS)` + `Process32FirstW`/`Process32NextW` + `GetProcessTimes` — sub-millisecond, zero child processes.
  - `ownsPort(pid, port, peerPort)`: `GetExtendedTcpTable(TCP_TABLE_OWNER_PID_ALL)` from `iphlpapi.dll` — replaces `netstat.exe -ano -p tcp` (which needed a 64 MB `maxBuffer` on busy machines; `process-identity.mjs:245`).
  - **Windows Job Objects** (`CreateJobObjectW` + `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` + `AssignProcessToJobObject`): assign each worker child to a per-job Win32 Job Object! Killing a job tree becomes `TerminateJobObject` (instant, atomic, catches grandchildren even if the root already exited, eliminating `taskkill.exe /PID /T /F` races). For the independent OpenCode supervisor, spawn with `CREATE_BREAKAWAY_FROM_JOB | CREATE_NO_WINDOW | DETACHED_PROCESS` (falling back to WMI only if the parent Job Object disallows breakaway — *must be verified under Claude Code's Windows host Job Object*).
  - **Unix**: `setsid()` / `setpgid(0, 0)` on spawn + `rustix::process::kill_process_group` (as in `gateway/Cargo.toml:71`).

### Expected binary size and memory *(unverified estimates)*

- **Binary size**: `gateway` (`opt-level = "s"`, `lto = true`, `codegen-units = 1`, `strip = true`, `gateway/Cargo.toml:80-84`) has no TLS/GUI; a `workers-bridge.exe` with `tokio` (`current_thread`), `serde_json`, `regex`, `sha2`, `jsonc-parser`, `windows-sys` should land around **2–4 MB** *(unverified)*.
- **Private memory per idle MCP session**: **~4–8 MB** (1 OS thread, no V8 heap, no PowerShell child) vs ~70 MB for Node *(unverified; must be measured on Windows with 7 concurrent Claude Code sessions)*.

---

## 6. Migration, Rollout, Packaging, and Rollback

### Opt-in registration
- Add `--rust` flag (or `WORKERS_USE_RUST=1`) to `install.mjs` and a toggle on the desktop app's Bridge page.
- Registration in `~/.claude.json` and `claude_desktop_config.json` changes from:
  ```json
  { "type": "stdio", "command": "node", "args": [".../server.mjs"], "env": { "WORKERS_TASKS": "1" } }
  ```
  to:
  ```json
  { "type": "stdio", "command": ".../workers-bridge.exe", "args": [], "env": { "WORKERS_TASKS": "1" } }
  ```
- **Required desktop update**: `desktop/src/local/paths.rs:142-179` (`registered_server` and `registered_mcp_command`) currently filters strictly for `server.mjs`. Update it to accept either `server.mjs` or `workers-bridge` / `workers-bridge.exe`, and update `migrate.mjs` (`runningFrom`, `oldInstalls`) so future upgrades recognize it.

### Running side by side
- Because every file in `WORKERS_STATE_DIR` and `WORKERS_HOME` keeps its exact schema and lock protocol (Section 3), a user can run Rust in one Claude account or session while Node runs in another.
- One care point: `supervisor.mjs` vs `workers-bridge supervise` both coordinate via `generation.json` and `admission/<uuid>` Lamport tickets. Both write identical `generation.json` fields, so either can launch or retire the shared OpenCode service.

### Cut-over criteria
1. All **65** black-box tests in `test/test.mjs` (plus the 5 split mixed tests = **70**) pass with `WORKERS_BRIDGE_BIN=workers-bridge.exe`.
2. All **15** tests in `test/workers-cli.mjs` pass with `WORKERS_CLI_BIN=workers-bridge.exe`.
3. Rust `cargo test` covers all **23** ported direct-JS unit tests + `coordination.mjs` scenarios + mixed Node/Rust interop test (one Node server + one Rust server sharing a state dir: cross-instance `list`, `result`, `message` relay, `cancel`, slot contention, shared OpenCode service).
4. Measured private working set <= 12 MB per idle session on Windows (at least 5x reduction vs Node).
5. One week of daily dogfooding on the owner's machine across all 4 runners (OpenCode, Claude, Codex, Antigravity) with `WORKERS_TASKS=1`.

### Rollback
- Re-run `node install.mjs` (without `--rust`) or flip the Bridge page toggle back to Node, then `/mcp` -> Reconnect.
- Zero data migration or state cleanup required because on-disk formats are unchanged.

### Release packaging
- `packaging/inno/build.ps1` builds `bridge` alongside `desktop` (`cargo build --manifest-path bridge/Cargo.toml --release --locked`).
- `packaging/inno/claude-workers.iss` adds one line under `[Files]` (`Source: "{#BridgeExe}"; DestDir: "{app}\bridge"; DestName: "workers-bridge.exe"; Flags: ignoreversion`), keeping `*.mjs` bundled until cut-over is complete.
- `.github/workflows/release.yml` already runs `packaging/inno/release.ps1` on `windows-latest` with Rust 1.99.1; add a Linux/macOS build job only if non-Windows binaries are distributed (until then, macOS/Linux can stay on Node or build from source).

---

## 7. Phased Port Plan

*Effort guesses assume 1 experienced Rust worker-day = ~400–600 tested lines of Rust, including debugging platform quirks. All day estimates are rough guesses (unverified).*

| Phase | Scope | Files / functions | Rough effort | Standalone testable deliverable | Main risks |
|---|---|---|---:|---|---|
| **Phase 0: Extract `workers-core` & test harness** | Extract `identity`, `lock`, `workers`, `quota`, `paths`, `jsonc` from `desktop/src/local/` into `crates/workers-core`; wire `desktop/` to use it; add `WORKERS_BRIDGE_BIN` switch to `test/test.mjs`. | ~7 files in `crates/workers-core`, small edits to `desktop/src/local/` & `test/test.mjs` | **2–3 days** | `cargo test` in `desktop/` + `workers-core` passes; existing Node `test/test.mjs` unchanged. | Keeping `desktop/` standalone workspace clean without breaking `packaging/inno/build.ps1` or `--locked` CI. |
| **Phase 1: Minimum useful slice (MCP + state + Claude runner)** | `bridge/` crate: stdio MCP (`initialize`, `tools/list`, `tools/call`, `ping`, `notifications/cancelled`, `notifications/progress`, `WORKERS_TASKS=1` `2026-07-28`), config loading + `checkArgs`, slots/instances/cancel/lost/relay state machine, `env` scrubbing + nested check, Claude Code `stream-json` runner + steering + multi-account. | ~10 files (`main`, `mcp`, `state`, `job`, `env`, `runner/claude`) | **5–7 days** | Working `workers-bridge.exe` that runs Claude workers, shares `WORKERS_STATE_DIR` with Node bridges, passes MCP/state/tasks/Claude black-box tests in `test/test.mjs`. | Subtle MCP task/progress edge cases; Windows file-sharing races on state/slot writes; Win32 Job Object behavior under Claude Code's host job. |
| **Phase 2: Codex, Antigravity & Quota** | `runner/codex.rs` (`codex app-server` JSON-RPC, unarchive + CLI fallback, `codex-tmp`, `GH_TOKEN`, image scan, descendant cleanup), `runner/agy.rs` (stream-json, read-only RE2 rules, auto-mode guard, 3x deny-resume, `agy usage`), full `quota.json` write/reserve integration. | 3 files (`runner/codex.rs`, `runner/agy.rs`, `workers-core/quota.rs` extensions) | **4–6 days** | Passes all Codex, Antigravity, and quota black-box tests in `test/test.mjs`. | Codex app-server protocol edge cases (stdin EOF hang, unarchive race, Windows sandbox temp retention); RE2 regex parity for `agyReadOnlySettings`. |
| **Phase 3: OpenCode runner, `job-service` & supervisor** | `runner/opencode.rs` (event stream, `background_wait`, `session.message.list` probe, `ECONNRESET` auto-resume, inbox steer/withdraw), `service/mod.rs` (Lamport bakery, leases, config snapshot/`withoutMagic`/`providerSecrets`, config drain with 3-fallback cap, standalone chain cap, socket-pinned HTTP Basic auth), `service/supervisor.rs`, `auth.rs`. | 4 files (`runner/opencode.rs`, `service/mod.rs`, `service/supervisor.rs`, `auth.rs`) | **6–9 days** | Passes all **70** black-box tests in `test/test.mjs` + Rust ports of `test/coordination.mjs`; mixed Node+Rust soak test passes. | Highest complexity area: Windows `CREATE_BREAKAWAY_FROM_JOB` for independent supervisor under Claude Code; socket-pinned HTTP auth + `GetExtendedTcpTable`; config-drain timing races. |
| **Phase 4: `workers` CLI, desktop & installer opt-in** | `cli.rs` (`list`, `add` flags + guided wizard, `remove`, `default`, `test`), update `desktop/src/local/paths.rs` to recognize `workers-bridge.exe`, add `--rust` opt-in to `install.mjs` and Inno packaging. | 3 files (`cli.rs`, `desktop/src/local/paths.rs`, `install.mjs`, `claude-workers.iss`) | **2–3 days** | Passes all **15** tests in `test/workers-cli.mjs`; opt-in Rust bridge installable via Inno setup. | Interactive TTY spoofing in `workers-cli.mjs`; keeping `install.mjs` + `migrate.mjs` in Node (no need to port one-time 4.0.0 migration). |
| **Phase 5: Dogfood, cut-over & cleanup** | Mixed-mode dogfooding, memory benchmarking, flip installer default to Rust, keep Node fallback for 1–2 releases before removing `server.mjs`. | Docs, installer default, release workflow | **1–2 days** | Default install uses `workers-bridge.exe` at ~5–10 MB per session. | Regressions only visible with real OpenCode/Codex/Claude/Agy CLIs (not fakes). |

**Total estimated effort**: **20–30 worker-days** (with ~1,200+ lines of `workers-core` already written in `desktop/src/local/`). `install.mjs` and `migrate.mjs` (681 lines) do not need porting — they run once during setup, not per Claude session.

---

## 8. Recommendation: **Conditional (Trim Node First, Then Decide)**

**Do not start a 20–30 worker-day Rust port immediately.** First apply the low-risk Node trim (~1 day), measure actual private memory across 7 real sessions, and re-evaluate:

| Option | Effort | Expected memory (7 sessions) | Risk | Other benefits |
|---|---:|---:|---|---|
| **Status quo (Node)** | 0 | ~500 MB (~70 MB each) | None | Baseline |
| **Option A: Trim Node bridge** (`--max-old-space-size=32`, lazy-load `job-service`/`quota`/catalog, replace `watchFile` polling timers, avoid spawning PowerShell `lineHelper` when idle) | **~1 day** | **~245–280 MB** *(estimated ~220–255 MB saved; unverified until measured)* | Very low | Zero protocol/parity risk; works immediately on Windows, macOS, and Linux |
| **Option B: Full Rust port** (Phases 0–5) | **20–30 days** | **~35–70 MB** (~5–10 MB each; *unverified*) | Medium–High (OpenCode coordinator + Codex app-server + Windows Job Object parity) | Eliminates Node as a runtime prerequisite on Windows; removes PowerShell overhead for process identity; shares `workers-core` with `desktop/` |

**Recommendation**:
1. **Now (1 day)**: Implement Option A (pass `--max-old-space-size=32` or `48` in `install.mjs` registration, audit/trim idle timers and `watchFile` polling in `server.mjs:3857-3862`) and measure real 7-session private memory on Windows.
2. **Go to Rust ONLY IF** after Option A, either:
   - the remaining ~250 MB across 7 sessions is still painful on the owner's machine, **or**
   - dropping the Node.js prerequisite from the Windows installer (`claude-workers-setup-*.exe`) becomes a product goal.
3. **If Go**: start with **Phase 0 + Phase 1** (7–10 days) and measure real private RSS on Windows before committing to Phase 3 (the 6–9 day OpenCode `job-service` coordinator, which is ~40% of the risk and complexity).
