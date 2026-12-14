# Shared Bridge Evaluation and Design

## Summary and recommendation

Running 7 per-session bridge processes currently uses **300.41 MB** working set and **498.90 MB** private bytes (~71.3 MB private each). A bare Node v26.14.0 process already uses **51.89 MB** working set and **19.34 MB** private bytes.

Replacing 7 bridges with one shared Node bridge plus 7 Node stdio shims would save about **270–285 MB** private (~55%), at the cost of refactoring most of `server.mjs`, adding IPC framing, reconnect replay, and upgrade draining, and creating a single point of failure for all tabs. A freshly imported `server.mjs` uses only **31.56 MB** private (**29.31 MB** with `--max-old-space-size=48`), which means ~40 MB per live bridge is post-startup V8 heap growth.

**Recommendation:** Do not build a shared bridge with Node shims now. Instead, keep per-session bridges, cap their V8 heap (`--max-old-space-size=64`, test `48`), trim idle timer/polling allocations in `server.mjs`, and run the `BUN_OPTIONS=--smol` A/B test on the Bun-based `opencode` and `claude` workers. Revisit a shared bridge only if a tiny native shim (e.g., Rust, ~1–2 MB private) is acceptable and tab counts are high enough to justify the complexity.

---

## 1. Measurements

Measured read-only on Windows (Node `v26.14.0`) without stopping or modifying any running process.

### 1.1 Running bridge processes (`mcp-servers\workers\server.mjs`)

| PID | Parent PID | Working Set (MB) | Private (MB) | Working Set (B) | Private (B) |
|---:|---:|---:|---:|---:|---:|
| 46876 | 13108 | 31.28 | 71.07 | 32,800,768 | 74,518,528 |
| 36416 | 9808 | 29.68 | 69.46 | 31,117,312 | 72,839,168 |
| 30236 | 31036 | 61.80 | 72.73 | 64,802,816 | 76,259,328 |
| 39144 | 38644 | 60.05 | 69.30 | 62,963,712 | 72,667,136 |
| 31640 | 15324 | 45.67 | 74.11 | 47,886,336 | 77,705,216 |
| 16672 | 41352 | 2.94 | 74.71 | 3,084,288 | 78,336,000 |
| 38444 | 31644 | 68.99 | 67.53 | 72,343,552 | 70,811,648 |
| **Total (7)** | | **300.41** | **498.90** | **314,998,784** | **523,137,024** |

Private bytes are tightly clustered (67.53–74.71 MB, mean **71.27 MB**). Working set varies widely (2.94–68.99 MB) because Windows trims idle pages out of working set while committed private memory stays allocated.

### 1.2 Minimal Node and startup baselines

| Case | Working Set (MB) | Private (MB) | Working Set (B) | Private (B) |
|---|---:|---:|---:|---:|
| `node -e "setTimeout(()=>{},5000)"` | 51.89 | 19.34 | 54,407,168 | 20,283,392 |
| Minimal ESM shim (`node:net` + `node:readline`) | 52.60 | 19.65 | 55,152,640 | 20,602,880 |
| Minimal ESM shim (`--max-old-space-size=32`) | 50.43 | 17.53 | 52,883,456 | 18,382,848 |
| `server.mjs` import (`WORKERS_NO_MAIN=1`) | 63.09 | 31.56 | 66,158,592 | 33,095,680 |
| `server.mjs` import (`--max-old-space-size=48`) | 61.41 | 29.31 | 64,393,216 | 30,732,288 |

Two key takeaways:
- **Shared pages distort working set:** On Windows, `WorkingSet64` includes ~32 MB of shared `node.exe` and system DLL pages in every active Node process. Summing `WorkingSet64` across N Node processes double-counts those shared pages. `PrivateMemorySize64` is the real per-process memory cost.
- **Most live bridge memory is post-startup growth:** A freshly loaded `server.mjs` takes 31.56 MB private, while the 7 live bridges sit at ~71.3 MB private. The exact split of that ~40 MB growth (V8 old-space heap retention from periodic timers, catalog/state JSON parsing, and lazy GC under Node's multi-GB default heap limit) is **unverified** because no heap snapshot was taken from the live processes.

### 1.3 Realistic savings (N bridges vs 1 shared bridge + N shims)

Assuming one shared bridge uses ~80 MB private (slightly above a single 71 MB bridge due to per-session state), a Node shim uses ~20 MB private, and a native Rust/C shim uses ~2 MB private (**unverified**):

| Sessions (N) | Current N bridges (Private) | 1 bridge + N Node shims | Saving (Node shims) | 1 bridge + N native shims | Saving (native shims) |
|---:|---:|---:|---:|---:|---:|
| 3 | ~214 MB | ~140 MB | ~74 MB (35%) | ~86 MB | ~128 MB (60%) |
| 7 (today) | 499 MB | ~220 MB | ~279 MB (56%) | ~94 MB | ~405 MB (81%) |
| 12 | ~855 MB | ~320 MB | ~535 MB (63%) | ~104 MB | ~751 MB (88%) |

With Node shims, total `WorkingSet64` when tabs are active barely drops because there are now N+1 Node processes instead of N.

### 1.4 `BUN_OPTIONS=--smol` and worker CLIs

Binary inspection of the four installed worker CLIs:

| CLI | Resolved binary | Size (MB) | Bun standalone? | Evidence |
|---|---|---:|---|---|
| `opencode` | `C:\Users\kaank\AppData\Local\Programs\ai.opencode.desktop\resources\opencode-cli.exe` (via symlink `~\.local\bin\opencode.exe`) | 263.64 | **Yes** | `---- Bun! ----` trailer, `BUN_OPTIONS`, `JavaScriptCore` |
| `claude` | `C:\Users\kaank\.local\bin\claude.exe` | 286.72 | **Yes** | `---- Bun! ----` trailer, `BUN_OPTIONS`, `JavaScriptCore` |
| `codex` | `C:\Users\kaank\AppData\Local\Programs\OpenAI\Codex\bin\codex.exe` | 360.99 | **No** | Rust binary (`rustc`); no Bun/JSC markers |
| `agy` | `C:\Users\kaank\AppData\Local\agy\bin\agy.exe` | 286.65 | **No** | `rustc` + `NODE_OPTIONS`; no Bun/JSC markers |

- **Is a one-job A/B meaningful?** **Yes** for `opencode` and `claude`, and **no** for `codex`, `agy`, or `server.mjs` (Node). The shared OpenCode worker service alone was previously measured at 411 MiB idle, plus ~125 MB per concurrent `opencode run` client (`docs/bridge.md:154-155`). Whether these compiled Bun binaries honor `BUN_OPTIONS=--smol` at runtime is **unverified** until tested.
- **How to run the A/B (without changing code):**
  1. **OpenCode worker service + `opencode run`:** `supervisor.mjs:7-9` inherits the launching bridge's environment (`process-identity.mjs:297-321`), `job-service.mjs:178-192` copies `process.env` without stripping `BUN_OPTIONS`, and `server.mjs:2674` spawns `opencode run` with `profile.environment(...)`. Wait until the worker service is idle and stopped, set `BUN_OPTIONS=--smol` on the bridge process launching it, run one fixed read-only job, and sample `WorkingSet64`, `PrivateMemorySize64`, and wall-clock time of both `opencode serve --service` and `opencode run` every 2 seconds. Repeat with `BUN_OPTIONS` unset.
  2. **Claude Code worker (`claude -p`):** `claudeEnv()` (`server.mjs:318-333`) copies `process.env` and deletes only `OPENCODE_*PASSWORD` and `CLAUDE*`, so `BUN_OPTIONS` passes through. Set `BUN_OPTIONS=--smol` on the bridge process, run one fixed read-only Claude worker job, and compare peak/steady `PrivateMemorySize64` and duration against unset.

---

## 2. Per-session state that must stay per-session

Today `server.mjs` assumes one process = one Claude session and stores session state in module-level globals. A shared bridge must move all of the following into a per-connection `Session` object, populated from a `hello` frame sent by the shim on connect.

| Concern | Current behaviour (`file:line`) | How a shared bridge + shim preserves it |
|---|---|---|
| **Session cwd / default directory** | `checkArgs()` resolves relative `files` and error text against `process.cwd()` (`server.mjs:1246, 1253`). `startJob()`, `runAgent()`, and `runClient()` default `directory` to `process.cwd()` (`server.mjs:1688, 2485, 2649`). `catalogFile()` and `fetchCatalog()` key and query OpenCode per `process.cwd()` (`server.mjs:714, 817-822`). | Shim sends `cwd: process.cwd()` in `hello`. Bridge stores `session.cwd` and passes it into `checkArgs`, `startJob`, `runAgent`, `runClient`, and a `Map<cwd, catalog>` cache instead of one global `catalog`. |
| **MCP client identity and capabilities** | Globals `clientName` (`server.mjs:466, 3665, 3692`), `client` (`server.mjs:3565-3594`), and `clientReady` (`server.mjs:879, 3705`) track protocol version, client name/version, `tasks` support, and whether `notifications/tools/list_changed` may be sent (`server.mjs:895, 3861`). | Each shim opens one pipe connection. Bridge tracks `session.clientName`, `session.client`, and `session.clientReady` per connection and fans out `notifications/tools/list_changed` to ready connections. |
| **Job ownership and reply tracking** | `jobs` (`server.mjs:1588`) holds this process's jobs. `delivered` (`server.mjs:1589, 3744, 3794`) tracks multi-job `result` replies already returned. `collected` (`server.mjs:1590, 3423, 3686, 3783, 3795`) drives `list`'s "Ended, reply NOT collected yet (yours)" section. `looked` (`server.mjs:3553, 3753-3754`) rate-limits task `result` polls. | Tag each job with `ownerSessionId`. Move `delivered`, `collected`, and `looked` onto `Session`. `listText(session)` filters "yours" by `job.ownerSessionId === session.id`. |
| **Completion / MCP background task delivery** | With `WORKERS_TASKS=1`, `run` returns `{ resultType: "task", ...taskOf(s) }` (`server.mjs:3732-3733`); Claude Code polls `tasks/get` and `tasks/cancel` (`server.mjs:3677-3689`). There is no server-push completion notification today. | Bridge evaluates `TASKS_ON` per session (from `session.env.WORKERS_TASKS === "1"`) and serves `tasks/get` / `tasks/cancel` on that session's connection, updating `session.delivered` and `session.collected`. |
| **Progress notifications and call cancellation** | `result` sends `notifications/progress` using `params._meta.progressToken` (`server.mjs:3762-3771`). `notifications/cancelled` adds `requestId` to global `cancelledCalls` (`server.mjs:1469, 3710-3712, 3766, 3777`). | Because JSON-RPC request IDs repeat across sessions (`1, 2, 3...`), `cancelledCalls` must be per-session, and `notifications/progress` must write only to the originating session's pipe socket. |
| **Cancellation on session exit** | `stdin` end, `stdout` error, or `SIGINT`/`SIGTERM`/`SIGHUP` calls `shutdown()` (`server.mjs:3815-3840`), cancelling all jobs in `jobs` with `fast = true` (`"its Claude session closed"`). | When a tab closes, the shim sees `stdin` EOF and closes its pipe (or is hard-killed, which closes the OS pipe handle). Bridge cancels only queued/running jobs with `ownerSessionId === session.id` using `fast = true`, leaving other sessions untouched. |
| **Inherited environment variables** | `claudeEnv()` reads host `CLAUDE_CONFIG_DIR` and `CLAUDE_CODE_ACCOUNT_UUID` to pick `"same"` vs `"other"` account, then strips `CLAUDE*` and `OPENCODE_*PASSWORD` (`server.mjs:318-333`). `codexEnv()` strips `CLAUDE*`, `ANTHROPIC_*`, `WORKERS_PROVIDER_*`, `OPENCODE_*PASSWORD` while keeping `OPENAI_API_KEY` and `PATH` (`server.mjs:171-181`). Per-registration flags (`WORKERS_WAIT_SECONDS`, `WORKERS_TASKS`, `WORKERS_ALLOW_ANY`, `WORKERS_CLAUDE`, `WORKERS_CODEX`, `WORKERS_TIMEOUT_MS`, `WORKERS_OPENCODE_*`, `*_EXE`) are read from `process.env` at startup (`server.mjs:30-77, 93, 337-360, 465, 675-682, 3539`). | Shim sends `env: process.env` once in `hello` (~5–15 KB over local pipe). Bridge derives `claudeEnv`, `codexEnv`, `profile.environment`, `waitLimit`, `TASKS_ON`, `ALLOW_ANY`, and timeouts from `session.env` rather than daemon `process.env`. Sessions with a custom `WORKERS_STATE_DIR` or `WORKERS_HOME` connect to a pipe name hashed from those paths so isolated profiles/tests never share a daemon. |
| **Nested-worker refusal** | `workerAbove()` (`server.mjs:1453-1465`) checks `process.env.WORKERS_INSIDE_WORKER`, `WORKERS_ALLOW_NESTED`, and walks `process.ppid` + `ancestors()` (`process-identity.mjs:138-175`) against running jobs' `childPid`. | The daemon's own `ppid` is detached and useless for this check. Shim must send `pid: process.pid` and `ppid: process.ppid` in `hello`; bridge checks `session.env.WORKERS_INSIDE_WORKER` and calls `ancestors(session.pid)` (caching `session.above` per session). |

---

## 3. Lifecycle of a shared bridge

### 3.1 Startup and single-instance election
- **Who starts it:** The first shim that fails to connect (`ENOENT` / `ECONNREFUSED`) spawns the shared bridge daemon detached. On Windows it must use `independentNode()` (`process-identity.mjs:308-322`) via `Win32_Process.Create`, so closing the first Claude tab's job object does not kill the shared bridge.
- **Election:** Serialize cold-start launches with a lock directory in `STATE_DIR` (reusing the Lamport bakery `locked()` pattern in `job-service.mjs:225-254`). Inside the lock, re-probe the pipe; if still absent, spawn the daemon and wait until the pipe accepts connections (bounded retry, e.g., 5 s). On Unix, remove a stale socket file only after confirming the recorded daemon PID+birth is dead via `matches()` (`process-identity.mjs:85-87`).
- **Idle shutdown:** When connected shims == 0 and active/queued jobs == 0 for e.g. 5 minutes, the daemon closes its pipe and exits cleanly (same model as `supervisor.mjs` at `job-service.mjs:414, 446`).

### 3.2 Version mismatch after an upgrade
- Include a `codeHash` (SHA-256 of `server.mjs` and its local helper `.mjs` files, or `VERSION` + install path) in the pipe name: `\\.\pipe\claude-workers-<stateHash>-<codeHash>` (Unix: `<STATE_DIR>/bridge-<codeHash>.sock`).
- **Why versioned pipes work best:** A new shim connects straight to a new-version daemon without killing an old daemon that still owns running jobs. Old shims stay on the old daemon until their tabs close or `/mcp` reconnects; once its last shim disconnects and its jobs finish, the old daemon exits on idle.
- Because `STATE_DIR` coordination already works across bridge processes, old and new daemons safely share slots, job files, cancel files, message relays, `quota.json`, and the OpenCode worker service during the transition.

### 3.3 Crash recovery and running jobs
- **Blast radius:** Today a bridge crash loses only one tab's jobs (`uncaughtException`/`unhandledRejection` are already caught at `server.mjs:3843-3850`). With a shared bridge, an OOM or fatal kill drops **all** tabs' running jobs at once.
- **Recovery:** On unexpected pipe EOF, a shim cannot simply stay silent. Either:
  1. The shim exits so Claude Code marks the MCP server disconnected and the user reconnects, or
  2. The shim reconnects (spawning a fresh daemon), replays the cached `hello` + original `initialize` (or `server/discover`) request so the new daemon restores `client`/`clientReady` state, and fails any in-flight MCP requests with a JSON-RPC error.
- **Orphaned jobs:** Jobs owned by the dead daemon are detected as `lost` by `sharedState()` (`server.mjs:3263-3297`) via `ownerGone()` (`server.mjs:1558-1567`). Their child process trees can still be stopped via `cancel` using saved `childPid` + `childBirth` (`server.mjs:1570-1578, 3466-3470`), and OpenCode leases are cleaned up by `readers()` (`job-service.mjs:272-311`).

### 3.4 Interaction with existing `STATE_DIR` coordination
- **Becomes faster (in-memory fast path):** For sessions on the same shared bridge, `result`, `list`, `cancel`, and `message` hit the in-memory `jobs` map directly instead of polling `.json` / `.cancel` / `.message` files (`server.mjs:1612-1628, 3162-3240`).
- **Still required (cannot be removed):**
  - `STATE_DIR` job `.json`/`.jsonl` files: persistence for `result`/`list` across restarts, lost-job recovery, and retention (`pruneFiles`, `server.mjs:390-421`).
  - `slots/` and `instances/<pid>`: still needed while rolling upgrades run two bridge versions side-by-side, and for CLI invocations like `testWorker()` (`server.mjs:3631-3649`).
  - `quota.json` and `job-service.mjs` leases/locks: shared with `bridge-auth.mjs`, `workers.mjs`, and the Claude Workers desktop app.

---

## 4. Security

- **No network exposure:** Use a Windows named pipe (`\\.\pipe\claude-workers-<hash>`) or a Unix domain socket (`<STATE_DIR>/bridge-<hash>.sock`). Never bind TCP.
- **OS-level access control:**
  - **Unix:** Place the socket inside `STATE_DIR` (created `0o700`, `server.mjs:369, 378`) and `chmodSync(sockPath, 0o600)`.
  - **Windows:** Node's `net.createServer().listen("\\\\.\\pipe\\...")` uses the process's default DACL (current user, SYSTEM, Administrators), not Everyone. Whether Node v26's libuv sets `PIPE_REJECT_REMOTE_CLIENTS` by default is **unverified**; Node's `net` API does not expose custom `SECURITY_ATTRIBUTES` without a native addon.
- **Per-daemon token authentication (defense-in-depth in pure Node):**
  - On startup, the daemon writes a 32-byte random hex token to `<STATE_DIR>/bridge-<hash>.token` (mode `0o600`; on Windows, `%TEMP%\claude-workers` inherits the user's private profile ACL).
  - The shim reads the token and sends it in `hello`. The daemon verifies it with `crypto.timingSafeEqual` (same pattern as `offerEnvironment` in `process-identity.mjs:276-296`) and closes the socket immediately on mismatch or timeout.
  - Because `hello` carries `process.env` (which may contain API keys), token verification must happen before accepting any MCP traffic, and the token file must be unlinked on clean exit.

---

## 5. Alternatives and comparison

| Option | Private RAM (7 tabs) | Estimated saving | Risk / complexity | Rough footprint (files/functions) |
|---|---:|---:|---|---|
| **A. Shared Node bridge + Node stdio shim** | ~220 MB | ~279 MB (56%) | **High:** major refactor of `server.mjs` globals, pipe framing, reconnect replay, single point of failure | 5–6 files: `server.mjs` (30+ functions), new `shim.mjs`, `install.mjs`, `migrate.mjs`, `process-identity.mjs`, tests |
| **B. Shared Node bridge + native Rust/C shim** | ~94 MB | ~405 MB (81%) | **Very High:** everything in A, plus cross-platform binary build/signing/packaging | Everything in A + Rust crate in `desktop/` or `tools/` + `setup.ps1`/`setup.sh`/Inno changes |
| **C. Lighter per-session Node bridges (`--max-old-space-size` + idle trim)** | ~245–280 MB (**unverified** long-run) | ~220–255 MB (45–50%) | **Low:** preserves full tab isolation, zero protocol/upgrade/crash-blast-radius changes | 3 files: `install.mjs` & `migrate.mjs` (add Node flag to MCP args), `server.mjs` (lazy timers/catalog) |
| **D. Keep bridges as-is + `BUN_OPTIONS=--smol` on Bun workers** | Bridge unchanged; targets 411 MiB OpenCode service + ~125 MB/job + `claude` workers | **Unverified** until A/B | **Very Low:** env var A/B only | 1–2 lines in `job-service.mjs` (`environment()`) and `server.mjs` (`claudeEnv()`) if A/B wins |

### Why Option C + D is recommended over Option A

1. **Similar savings, fraction of the risk:** Option A saves ~279 MB private at 7 tabs because each Node shim still pays ~20 MB private. Option C targets the ~40 MB of post-startup V8 heap growth per bridge and can recover ~220–255 MB private without touching the MCP transport or creating a shared failure domain.
2. **Bigger memory consumer is the workers:** One idle OpenCode worker service uses ~411 MiB (`docs/bridge.md:155`), and both `opencode` and `claude` are Bun binaries. Testing `BUN_OPTIONS=--smol` (Option D) is cheap and addresses active-work memory directly.
3. **Clear upgrade trigger:** If Option C is measured after a full workday and idle bridges still exceed ~45 MB private, or if typical tab counts exceed ~12, Option B (shared bridge + tiny Rust shim, leveraging the existing Rust toolchain in `desktop/`) is the right shared-bridge design—not Node shims.

---

## 6. Implementation plan (Recommended: Option C + Option D A/B)

### Step 1: Run the `BUN_OPTIONS=--smol` A/B measurement (Option D)
1. Follow the A/B procedure in §1.4 for `opencode` (worker service + `opencode run`) and `claude` (`claude -p`), recording `WorkingSet64`, `PrivateMemorySize64`, and wall-clock time.
2. Only if private RAM drops meaningfully with negligible latency impact, set `BUN_OPTIONS` (appending `--smol` if not already set) in `job-service.mjs` `environment()` (`job-service.mjs:178-192`) and `server.mjs` `claudeEnv()` (`server.mjs:318-333`), behind an opt-out env var (e.g., `WORKERS_BUN_SMOL=0`).

### Step 2: Cap V8 old-space on per-session bridges (Option C, part 1)
1. In `migrate.mjs` (`migrateRegistration`, around `migrate.mjs:235+`) and `install.mjs` (`install.mjs:138`), register the `workers` MCP server with `--max-old-space-size=64` before `server.mjs` (e.g., `args: ["--max-old-space-size=64", server]`).
2. Benchmark a live bridge under a multi-job workload (including large `result` replies and `list` calls) to confirm 64 MB (and test 48 MB) never OOMs.
   - Note: `ocCli` uses `maxBuffer: 64 * 1024 * 1024` (`server.mjs:779`) and `process-identity.mjs` uses `maxBuffer: 64 * 1024 * 1024` (`process-identity.mjs:206, 245`). Keep `--max-old-space-size` at `64` or `96` if large `model.list` or `netstat` buffers spike heap; test explicitly.

### Step 3: Trim idle allocations and eager startup work in `server.mjs` (Option C, part 2)
1. **Lazy `sweepLost` / `pruneMessageRequests`:** Currently runs every 60 s in every idle bridge (`server.mjs:3857`), reading `STATE_DIR` and parsing JSON files in all 7 bridges simultaneously. Gate periodic sweeps so only bridges with active jobs—or at most one bridge per 5 minutes (using a stamp file in `STATE_DIR`)—run the sweep.
2. **Avoid redundant `beatInstance` writes when idle:** `beatInstance()` writes `<STATE_DIR>/instances/<pid>` every 5 s (`server.mjs:1544-1551, 1580`) even when the bridge owns zero jobs. Only start the 5 s heartbeat when `jobs.size > 0` (and write once on first job start), stopping it when `jobs.size === 0`—verify `ownerAlive()` (`server.mjs:1552-1555`) still holds for all pending jobs.
3. **Coalesce `watchFile` polling:** `server.mjs:3859-3862` attaches 3 `fs.watchFile` stat-pollers (every 3 s) at startup. Increase interval (e.g., 5–10 s) or switch to `fs.watch` with fallback.
4. **Verify after a full workday:** Re-run the §1.1 PowerShell measurement across 7+ live tabs and compare total `PrivateMemorySize64` against the 498.90 MB baseline.

### Step 4: Tests needed
1. **Registration tests (`test/migrate.mjs`):** Verify `migrateRegistration` and `install.mjs` emit `--max-old-space-size=64` in `mcpServers.workers.args`, preserve existing env vars, and remain idempotent on re-run.
2. **Heap-cap stress test (new test in `test/test.mjs`):** Spawn `server.mjs` with `--max-old-space-size=64`, run a burst of mock jobs with max-size replies (`MAX_REPLY`), `list`, `message`, and `cancel`, and assert zero OOM / clean exit and `PrivateMemorySize64` stays bounded.
3. **Heartbeat / lost-job tests (`test/coordination.mjs`):** Verify that if `beatInstance()` is gated on `jobs.size > 0`, a job's `ownerAlive()` returns `true` immediately after `startJob()`, stays `true` while queued/running, and returns `false` after the owner exits.
4. **Sweep gating test (`test/coordination.mjs`):** Verify lost jobs are still reconciled on `list` / `result` / `cancel` (`sharedState()`, `server.mjs:3263`) even when background sweeps are throttled.
5. **If `BUN_OPTIONS=--smol` is enabled:** Unit test in `test/test.mjs` checking `environment()` and `claudeEnv()` set/preserve `BUN_OPTIONS` and respect `WORKERS_BUN_SMOL=0`.
