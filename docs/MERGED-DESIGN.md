# Merged desktop design

Design notes from the Model Gateway and Workers Studio merge. They record the original names, paths, and installer decisions. See the [current Windows app guide](windows-app.md) for setup.

## 1. Merge rationale

Keep **Model Gateway** as the Windows app and make **Connect to OpenCode** its defining action. Today the owner can create a gateway key in one window, add a server in another, type model limits by hand, create an agent, offer it to Claude as a worker, and still have to send a request to find out whether the setup works. One app can show the whole route before committing it: `gateway-reviewer → review-sol → home-gateway/gpt-6.2-sol → 192.168.1.3:18090`, using key `opencode`, with a 500,000-token context window. It can then test that same route and identify which step failed. The building blocks already exist in `gateway-desktop/src/panel/mod.rs`, `studio-src/studio/src/pages/{models,agents,workers}.js`, and `studio-src/server.mjs`.

The second gain is operational. When delegation fails, the owner needs to know whether the bridge found the worker, OpenCode loaded the intended model, the key permits the request, the gateway has a free slot, or the server’s Claude login has reached a limit. Put those observations in one window, with their source and time, while keeping the SSH administrator connection, LAN inference endpoint, and local worker service visibly distinct. Build on the gateway’s native window and background job dispatcher, retain the CLI and bridge as independently usable programs, and port Studio’s editing behavior into Rust. Keep the gateway installer’s existing AppId and per-user upgrade path. The relevant seams are `gateway-desktop/desktop/src/{window,work}.rs`, `gateway-desktop/src/panel/{mod,types}.rs`, `gateway-desktop/packaging/inno/{model-gateway.iss,build.ps1}`, and `studio-src/studio/src-tauri/src/{main,worker_auth}.rs`.

## 2. Information architecture

```text
Model Gateway
├── Monitor
│   ├── Overview
│   ├── Activity                  Gateway runs | Worker jobs
│   └── Log                       Gateway log
├── Gateway
│   ├── Keys
│   ├── Usage
│   ├── Limits
│   └── Access                    Public switch | Visitors | Firewall | Access policies
├── OpenCode
│   ├── Models & providers        Gateway catalog and configured providers
│   ├── Agents                    Includes “Offer as worker”
│   └── Configuration             Context | All settings | Raw JSON
├── Claude Workers
│   ├── Workers                   Allowlist, default worker, worker sign-ins
│   └── Bridge                    Installation, registration, runtime checks
└── Application
    └── Settings                  Operator connection, Cloudflare, local paths, recovery
```

- **Merge discovery and setup.** Overview’s model list becomes a link to the gateway catalog in Models & providers. Studio’s Add server and Sync models live there too. A served model, configured provider model, named agent, and offered worker each retain their own identity.
- **Merge monitoring at the navigation level.** Activity has two tabs with different IDs, columns, and cancellation targets. Usage counts gateway traffic. A direct Claude or Codex worker job can appear in Activity without contributing to gateway Usage.
- **Fold Context and Advanced into Configuration.** They edit the same OpenCode document. The worker-service choice also touches `workers.json`, so its save preview names both files. Keep worker sign-ins beside the saved workers that determine which providers appear.
- **Keep Access, Keys, and sign-ins separate.** Access governs public ingress. Keys authorize gateway inference clients. Worker sign-ins authenticate OpenCode providers. The operator’s Cloudflare token belongs in Settings.
- **Drop the second shell and duplicated status explanations.** Retire Studio’s Tauri window, web navigation, and standalone save bar after native parity. Retain the bridge setup helper, worker authentication helper, existing config locations, and CLI. A single native draft bar serves the local configuration pages.

Current navigation and boundaries are in `gateway-desktop/desktop/src/{app,pages}.rs`, `studio-src/studio/src/{main.js,index.html,state.js}`, `studio-src/studio/src/pages/{context,advanced,workerSignIn,bridge}.js`, and `studio-src/README.md` under “Tools” and “Signing in for workers.”

## 3. Interoperability features, ranked

### 1. Connect the home gateway as an OpenCode provider

**Owner action.** Choose **Connect to OpenCode**, select the served models, review the key scope and destination files, then choose **Create key and connect**. If today’s hand-written provider already points to the endpoint, open it as the proposed destination and show a field-by-field comparison. Preserve its ID so existing agent references continue to resolve.

**App behavior.** Use `Gateway::status()` over SSH for the initial candidate list. Use the actual client URL `http://192.168.1.3:18090/v1` for inference discovery. Preflight the OpenCode schema, file revisions, credential destination, and endpoint identity before creating anything. Call `Gateway::create_key(NewKey)` with label `opencode`, the selected model IDs, route `chat`, concurrency `2`, and a proposed 90-day expiry. These are editable setup defaults. The remote gateway writes the hashed named-key record. Use the returned `kweb_…` secret for authenticated `GET /v1/models`, following pagination if present. Reconcile the response with the selection. A listed ID still needs a permitted inference route and a successful test.

Write `providers.<id>` in the resolved `~/.config/opencode/opencode.json` or `.jsonc`. Honor `OPENCODE_GUI_CONFIG`. Use this shape for a new provider. The credential path is illustrative and the file reference must be verified against the installed runtime before enabling this workflow.

```json
{
  "providers": {
    "home-gateway": {
      "name": "Home gateway",
      "package": "@opencode/ai/providers/openai-compatible",
      "settings": {
        "baseURL": "http://192.168.1.3:18090/v1",
        "apiKey": "{file:C:/Users/kaank/AppData/Local/ModelGateway/credentials/4e81aa03.key}"
      },
      "compatibility": { "maxTokensField": "max_tokens" },
      "models": {
        "sonnet": {
          "name": "Sonnet",
          "capabilities": { "tools": true, "input": ["text"], "output": ["text"] },
          "limit": { "context": 1000000, "output": 128000 }
        },
        "gpt-6.2-sol": {
          "name": "GPT-6.2 Sol",
          "capabilities": { "tools": true, "input": ["text"], "output": ["text"] },
          "limit": { "context": 500000 }
        }
      }
    }
  }
}
```

**Model limits written by the importer**

| Served ID | `limit.context` | `limit.output` | Inspector note |
|---|---:|---:|---|
| `default` | 1,000,000 | 128,000 | Currently resolves to Sonnet 5.5 |
| `haiku` | 1,000,000 | 128,000 | Claude alias |
| `sonnet` | 1,000,000 | 128,000 | Claude alias |
| `opus` | 1,000,000 | 128,000 | Claude alias |
| `fable` | 1,000,000 | 128,000 | Claude alias |
| `gpt-6.2-sol` | 500,000 | Omit | Codex, ChatGPT login |
| `gpt-6.1-terra` | 500,000 | Omit | Codex, ChatGPT login |
| `gpt-6.2-astra` | 272,000 | Omit | Codex, ChatGPT login |
| `gpt-6-luna` | 272,000 | Omit | Codex, ChatGPT login |

The numbers are **owner measurements supplied for this installation**. Store their source, login type, and observation date in app metadata. Discovery supplies membership. The gateway’s response includes protocol metadata but supplies no token window. The editable OpenCode model schema permits `context` without `output`. Preserve an existing explicit output value and identify it as operator-supplied. Leave unfamiliar models unselected with **Context unknown**. Preserve existing capability overrides. For new entries use the supported text path, enable tools for validated tool-capable routes, and require evidence before advertising vision or effort variants. The gateway-wide `output-tokens` setting is a request default and must never populate a model’s measured output ceiling. Sources: `gateway-desktop/src/{openai,server,config,limits}.rs`, `studio-src/studio/src/{core.js,schema.json,backend.js}`, and `studio-src/studio/src/pages/models.js`.

**Safety and undo.** Show the exact HTTP origin, including that the LAN hop uses HTTP, before sending the bearer key. Never forward it to a redirected origin or Studio’s alternate-localhost probe. Create the credential file outside the OpenCode tree with a current-user-only Windows ACL established before writing. Show only its reference and key ID. The isolated worker service copies provider configuration, so disclose that the same Windows account’s worker service can use this provider credential. Other provider sign-ins continue to use their own stores. For an existing provider, default to **Keep current credential** when it works. A matching label alone cannot recover a secret or prove ownership. Existing implementations and precedents: `gateway-desktop/src/{keys.rs,panel/mod.rs}`, `gateway-desktop/desktop/src/conf.rs`, `studio-src/studio/src/backend.js`, and `studio-src/job-service.mjs` (`providerSecrets`, `snapshot`, `configSignIn`).

**Commit and recovery.** Journal the intended operations without secrets. Prevalidate both drafts, patch JSONC, back up changed originals with restricted permissions, and check revisions again before replacement. Commit the provider before any worker that refers to it. If a later step fails, show exactly which steps succeeded. Retry the unfinished step using the recorded key ID and protected credential. If creation timed out ambiguously, reconcile with the server before issuing another key. **Undo connection** previews removal of owned, still-matching fields and revocation of the specific new key. If the server is offline, retain a visible **Revocation pending** item. A later external edit or an ambiguous key identity requires review. The current Studio writer already guards individual files by revision and replaces them separately. The multi-resource recovery behavior is new. Sources: `studio-src/studio/src/{state.js,core.js}`, `studio-src/studio/src-tauri/src/main.rs`, `gateway-desktop/desktop/src/work.rs`.

### 2. Turn a gateway model into a named subagent or Claude worker

**Owner action.** Select `home-gateway/gpt-6.2-sol`, choose **Create agent**, name it `review-sol`, and select **Offer as worker** to expose `gateway-reviewer` through Claude Workers. Provider-only setup ends without creating either entry.

**App behavior.** Stage `agents.review-sol.model = "home-gateway/gpt-6.2-sol"`, `mode = "subagent"` for named OpenCode delegation, description, and explicit permissions. For a reviewer, default to blocked edit, shell, and further delegation. Show the resolved model and permissions in the target service. If the installed bridge requires an agent invocable as a top-level runner, show the required **Both** mode in the review before offering it. Stage `workers.gateway-reviewer = {"runs":"opencode","agent":"review-sol","readOnly":true}` in `~/.config/claude-workers/workers.json`, respecting `WORKERS_HOME` and `WORKERS_FILE`. Preserve the default worker and all unrelated top-level keys. Use the existing provider credential. Create no additional key. The bridge reads worker-list changes and notifies Claude clients. Sources: `studio-src/studio/src/pages/{agents,workers}.js`, `studio-src/studio/src/{core.js,state.js}`, `studio-src/studio/src-tauri/src/main.rs`, and `studio-src/server.mjs` (`workerSet`, `guardedAgent`, `runAgent`).

**Safety and undo.** Show who can invoke the agent, whether edits are possible, and whose login pays. A worker using gateway Sonnet consumes the **server’s Claude login** even though the worker runs OpenCode. Direct Claude and direct Codex workers keep their local execution and sign-in paths. Validate duplicate names, disabled targets, effective edit **and** shell rules, and project overrides. Undo removes only the entries introduced by this operation after checking for new dependants.

### 3. Test the selected route end to end

**Owner action.** Choose **Test** on a model, agent, or worker. The dialog defaults to that object’s real execution path and shows the fixed prompt, expected result, target account, and possible usage before **Run test**.

**App behavior.** Offer three distinct tests:

| Path | What actually runs | Success criterion |
|---|---|---|
| Gateway API | Authenticated `GET /v1/models`, then one bounded `POST /v1/chat/completions` with the selected model and “Reply with exactly OK.” | Selected ID present, successful inference response, content `OK` |
| OpenCode subagent | A controlled parent session invokes OpenCode’s `subagent` tool with the named agent in an empty test workspace | Observe the named child and its resolved `provider/model`, then its `OK` result |
| Claude worker | Connect to the registered `workers` MCP server, call `list`, then `run` with the named worker, empty test workspace, `allow_edits:false`, no files, and a timeout. Follow `result` by returned job ID | The named worker completes with `OK` on the expected effective route |

A test records safe stage metadata, elapsed time, key label where known, and returned identifiers. It creates no key and changes no configuration. Actual calls can consume quota and create normal gateway usage, bridge job records, and OpenCode session history. **Cancel test** cancels the owned job or session where supported and reports whether cancellation was acknowledged. Never silently retry inference or substitute another model. A successful listing earns **Discovered**. Only the selected inference path can earn **Test passed**. Sources: `gateway-desktop/src/{server,openai,run}.rs`, `studio-src/server.mjs`, `studio-src/README.md` under “Tools,” and `studio-src/studio/src-tauri/src/main.rs`. Named cross-model OpenCode delegation is an owner-verified deployment fact.

### 4. Explain a failed delegation where the owner can act

**Owner action.** Open a failed test or the Overview warning, then choose **View key**, **View runs**, or **View provider**.

**App behavior.** Distinguish SSH unreachable, client endpoint unreachable, invalid credential, disallowed model or route, per-key or gateway concurrency, and upstream login exhaustion. Preserve the observed error source. The gateway has a distinct Claude-login rate/usage error, but the current panel status has no weekly quota meter. Show **Claude login reached a usage limit · observed 14:32** for that error. Show **Weekly limit** or a reset time only with explicit upstream evidence. An unclassified 429 reads **Rate limited · cause unknown**. Attach shared key/model activity as related traffic. Claim exact job-to-run attribution only when an identifier proves the join. Sources: `gateway-desktop/src/{run,openai}.rs`, `gateway-desktop/src/panel/types.rs`, and `studio-src/server.mjs`.

**Safety and undo.** Inspection reads panel data and recorded test metadata. It writes no files, creates no key, sends no prompt, and needs no confirmation. Any remedial change opens its own scoped action.

### 5. Keep hand-edited providers and managed keys in sync

**Owner action.** Choose **Sync models** or open a managed key and choose **Rotate**.

**App behavior.** Sync presents added IDs, changed measurements, missing IDs, local overrides, and dependent agents/workers. Write only approved fields. Unlisted models default to *keep*. For rotation, resolve the record by ID, call `rotate_key_planned`, put the new secret in protected storage, update its local binding, and retest on request. Show all known consumers of that credential, including the worker profile. Sources: `studio-src/studio/src/{core.js,state.js}`, `studio-src/studio/src/pages/models.js`, `gateway-desktop/src/panel/mod.rs`, and `gateway-desktop/desktop/src/work.rs`.

**Safety and undo.** Sync is draftable and reversible. Rotation revokes the old credential immediately. Its confirmation must say so. Reserve and verify the new storage destination first, retain the one-time result for recovery if the local write fails, and clearly report **Old key revoked · new credential still needs saving**. Restoring a config backup cannot reactivate the old key.

## 4. Feature additions and quality-of-life improvements

| Rank | Addition | Why |
|---:|---|---|
| 1 | Route and account summary on every model, agent, worker, and test | The owner can tell which machine runs the request and whose quota it spends. |
| 2 | Separate status and last-observed time for SSH, inference, bridge, and local config | A healthy admin connection can coexist with a broken client URL or worker credential. |
| 3 | One reviewed save with per-file results, conflict detection, and scoped undo | A provider and its dependent worker can be recovered after a partial save. |
| 4 | Upstream-limit notice with source, observation time, and reset when supplied | The owner can distinguish Claude quota exhaustion from a full gateway. |
| 5 | Cross-page search and keyboard commands | `Ctrl+K` finds `opencode`, `deepseek-harness`, model IDs, workers, and actions without hunting through pages. |
| 6 | Dependency-aware rename and delete | Renaming a provider/model repairs affected references and preserves variants and server model IDs. |
| 7 | Side-by-side change review with selectable fields | The owner can adopt today’s hand-written provider without overwriting tuning. **New reusable toolkit behavior** for an accessible, synchronized comparison. |
| 8 | Redacted import/export of selected providers, agents, and workers | A setup can move to another PC with explicit credential rebinding. |
| 9 | On-demand health checks with a bounded real test | A check can prove inference while idle navigation stays quiet and incurs no model usage. |
| 10 | Keyboard focus, screen-reader names, and responsive inspectors | The same controls remain usable at 880×560, at high DPI, and without a pointer. |

The existing toolkit supplies command palette, keyboard routing, tables, editable combos, focus, accessibility nodes, and text controls. Most additions are app behavior. Relevant implementations are `toolkit/crates/mdshared-ui/src/{palette,commands,table,combo,focus,a11y,textarea}.rs` and `toolkit/docs/CATALOGUE.md`.

## 5. Page-by-page mockup specification

### Shared frame and interaction rules

```text
┌─ mark  Model Gateway   [Connected] [public OFF] [runs 2 of 8]       ─ □ × ┐
│ Monitor          │ Page title                                            │
│ ▌Overview        │ Short subtitle or resolved target                     │
│  Activity        │ [status or recovery notice, only when relevant]       │
│  Log             │ toolbar                                               │
│ Gateway          │                                                       │
│  …               │ cards / table                                         │
│                  │ selected detail or expanded settings                  │
│  Find…   Ctrl+K  │                                                       │
│ ● Connected      │ [2 local files changed       Discard   Review & save] │
│ 192.168.1.3      │ [toast]                                               │
└──────────────────┴───────────────────────────────────────────────────────┘
```

**Painter contract.** Keep the current 1180×780 initial size and 880×560 minimum. Use the existing 1240×820 headless screenshot size for reference frames. Title bar 40 logical px, rail 212, nav pitch 38, selected rail row inset 8 with 6 px corners, 3×16 accent marker, and 16 px icon. Page starts 22 px below the title bar, with 32 px horizontal padding and content capped at 1120 px. Use 24 px semibold page titles, 13 px subtitles/body, 14.5 px section headings, 8 px card corners, 22 px section gaps. Tiles are 96 px high with 12 px gaps, four across above 760 px content width and two below. Table headers are 32 px, rows 38 px, cell inset 12 px, row buttons 28 px, numeric columns right-aligned. Use monospace for IDs, paths, endpoint, and log lines. Sources: `gateway-desktop/desktop/src/{main,paint,pages,ui}.rs`, `gateway-desktop/desktop/examples/shots.rs`, `toolkit/crates/mdshared-ui/src/chrome.rs`.

**Color and fit.** Use `pal.page` for the page, `pal.field` for light cards, `pal.bar` for dark cards, and `pal.line` for borders. Good ink is `#0E7A0D` light / `#6CCB5F` dark, warning `#9A5B00` light / `pal.warn` dark, danger `#C42B1C` light / `#FF99A4` dark. Pair every color with words. Preserve the drag strip and caption hit targets as chips drop for lack of room. Scroll the grouped rail independently. At narrow widths wrap toolbars, move lower-priority table columns into the selected detail, and keep the row action reachable. Draw dialogs against the existing backdrop with a scrollable body and pinned footer. Sources: `gateway-desktop/desktop/src/{paint,ui,window}.rs`.

**Control notation.** `[Label]` is a button, `‹value›` a selector or editable combo, `☑` a checkbox, `On/Off` a switch, `“…”` an input, and `—` an unset value. Tables and status text are read-only except for controls explicitly named. Controls are enabled in the shown sample unless a condition follows. `D` means disabled. Repeated rows follow the stated row contract. All sample counts, IDs, timestamps, and status results below are illustrative.

**Shared controls and states.**

- Rail items are navigation buttons named exactly as in the tree. **Find…** opens the command palette. **Minimize**, **Maximize/Restore**, and **Close** remain native-caption actions. Close with a dirty draft opens the unsaved-changes dialog. Toasts have **Dismiss**.
- **Refresh** reads the current page source, disables while pending, and shows **Reading…**. A failed refresh keeps the last good data with **Last read 14:32 · refresh failed**. Initial failure shows an error card instead of zeroes.
- Local edits share **Discard** and **Review & save** across Models, Agents, Configuration, and Workers. Both appear for dirty drafts. Invalid drafts retain **Discard** and disable final **Save** with a field-level reason. Gateway mutations use their own panel confirmations. Settings has its own save target.
- `Tab`/`Shift+Tab` visit enabled controls in reading order. Arrow keys move in lists and segments, `Enter` opens a selected row, `Space` toggles, `Esc` dismisses the top overlay, `Ctrl+S` reviews the current draft. Dialog focus returns to its opener. Dangerous confirmations initially focus **Cancel**.
- Shared table-filter empty text is **No matches for “{query}”.** A **Clear filter** button appears only for a nonempty filter. Secret contents are excluded from search, toasts, accessibility values, and exports.

### Monitor

**Overview**

```text
Overview                              [Refresh]
[Gateway] [Runs in use] [Waiting for tools] [Public access]
[Requests] [Keys]       [Worker bridge]     [OpenCode]
[Claude login reached a usage limit · observed 14:32]
Route on this PC        gateway-reviewer → review-sol → home-gateway/gpt-6.2-sol
[Connect to OpenCode] [Test route] [View activity]
Gateway details ▸       Runtime, transport, errors, limits
```

- Tiles show `Up · 2d`, `2 of 8`, `1`, `Off`, `1,284`, `3 live`, `Registered · last checked 14:29`, and `Configuration loaded`. **Refresh** reads gateway status and local configuration state. Worker sign-in and inference checks require explicit actions.
- **Connect to OpenCode** opens setup. **Test route** requires a saved, resolved route. **View activity** opens Gateway runs. **Gateway details** is an expander with endpoint, version, PID, CLI/login description, Codex model assignments, trusted proxies, CORS, state and keys paths, locked-out addresses, error counts, and live-limit summary. **Change limits** opens Limits.
- **Drain** changes to **Stop draining** while draining. **End all waiting runs** is D at zero. Both require a current gateway observation and follow the core’s plan response.
- **Empty:** “Choose the gateway this PC operates.” **Open Settings**. **Error:** “SSH could not reach 192.168.1.3. Last gateway status at 14:32.” Local navigation remains available. Existing data and actions: `gateway-desktop/desktop/src/pages.rs`, `gateway-desktop/src/panel/types.rs`.

**Activity**

```text
Activity      ‹Gateway runs | Worker jobs›
Filter “opencode”                [Refresh] [End all waiting runs]
Run / Job     Age   State       Origin / Worker    Key / Model      Action
8a21ce04      12s   Waiting     Direct             opencode        [End] [Cancel]
▸ Selected row details
```

- **Source** segmented selector defaults to `Gateway runs`. **Filter** text matches ID, key, model, protocol, route, or origin. Gateway columns are Run, Age, State, Origin, Key, Model, Route, Request, Actions. Detail shows `gpt-6.2-sol · chat · streaming · 4 messages · 2 tools · 0 images`. **End** appears for a parked run. **Cancel** targets this run. **End all waiting runs** is D when none wait.
- `Worker jobs` uses **Read jobs** to invoke MCP `list`; later **Refresh** repeats it. Columns are Job, Worker, State, Age, Model, Owner, Actions. Example `job_k3x_2-review · gateway-reviewer · running · 12s`. **Details** shows queue position, pool, service mode and safe progress. **Cancel job** targets the bridge job ID. Hide output excerpts from the overview table. The detail shows a related gateway run only with confirmed correlation.
- **Empty:** “No gateway runs in progress.” / “No queued or running worker jobs.” **Error:** “The bridge did not answer. Gateway runs are still available.” **Open Bridge**. Sources: `gateway-desktop/desktop/src/pages.rs`, `gateway-desktop/src/panel/types.rs`, `studio-src/{server.mjs,README.md}`.

**Log**

```text
Log       Gateway · newest lines at the end
Filter “429”       ☑ Follow new lines       [Refresh]
14:32:07  … sanitized gateway line …
```

- **Filter** text, **Follow new lines** checkbox on, **Refresh** button, selectable monospaced log viewport with 18 px lines. Scrolling upward clears follow. Resume from the last line cursor on refresh.
- **Empty:** “No gateway log lines yet.” **Error:** “Could not read the gateway log. Showing lines through 14:32.” Source: `gateway-desktop/desktop/src/{pages,paint,app}.rs`.

### Gateway

**Keys**

```text
Keys        [New key] [Remove revoked] [Refresh]     Filter “”
ID        Label             State   Created    Limits                  Actions
4e81aa03  opencode          Live    04 Dec     2 runs · chat · 9 models  […]
c6c731ab  deepseek-harness  Live    01 Dec     1 run · chat · sonnet    […]
Selected key    Consumers / expiry / model and route lists
```

- **New key** opens the key form. D when the remote service cannot manage named keys. **Remove revoked** is D when none qualify. **Filter** accepts ID or label. Select a row to inspect full restrictions, expiry, and known consumers.
- Row menu **Edit limits**, **Rotate**, **Revoke** uses the record ID. Disable operations the core refuses for the row state. **View usage** opens Usage grouped by key and highlights the label. **Open provider** requires a recorded binding.
- **Empty:** “No named keys. Create a key for the first client.” **Error:** “This remote gateway has no named keys file configured.” Source: `gateway-desktop/desktop/src/{pages,paint,app}.rs`, `gateway-desktop/src/panel/mod.rs`.

**Usage**

```text
Usage       Gateway · UTC
Period ‹7 days›     Group ‹By key›     Filter rows “ ”     [Refresh]
Group | Requests | Runs | Errors | Input | Output | Cache read | Cache made | Time
Total       1284   1018       12      …       …          …            …       …
opencode     413    391        2      …       …          …            …       …
```

- **Period** selector offers Today, 7, 14, 30, 90, 400 days. **Group** offers By key, By model, By route, By day, By hour. **Filter rows** filters the displayed groups. Label the overall Total independently of the filter. **Refresh** reads that period. Show **Live gateway** or **Usage file** from the reply.
- **Empty:** “No gateway usage in this period.” **Error:** “Could not read usage for the last 7 days.” Never interpret local-only workers as zero-cost gateway clients. Sources: `gateway-desktop/desktop/src/{app,pages}.rs`, `gateway-desktop/src/{usage.rs,panel/mod.rs}`.

**Limits**

```text
Limits     Gateway-wide
Config /etc/model-gateway.conf    ☑ Save each change to config
[Save all live limits] [Refresh]
max-runs   [live]         Current 8 runs       New “8”          [Apply D]
max-body   [at restart]   Current 25165824 B   Changes at restart
```

- **Save each change to config** and **Save all live limits** require a reported config file. Display a command-line override beside the affected row. Each live row has a labelled editor and **Apply**, D until valid and changed. Confirm the affected scope. In-progress runs retain their captured limits.
- Numeric live rows in the sample are `max-runs 8`, `max-messages 2048`, `max-tools 128`, `max-schema 65536 B`, `max-system 1048576 B`, `max-calls 64`, `max-rounds 1000`, `max-images 20`, `output-tokens 128000`, `ignore-max-tokens-from 32000`, `followup-timeout 1800 s`, `run-timeout 10800 s`, `heartbeat 15 s`. **client-note** is an On switch. **thinking** is `‹request | always›`, selected `request`.
- Read-only restart rows are `max-body 25165824 B`, `max-image-bytes 5242880 B`, `auth-failures 5`, `lockout 300 s`. Render actual reported descriptors, units, bounds, and live flags, including unfamiliar future rows.
- **Empty:** “No limits reported by this gateway version.” **Error:** “max-runs is outside the allowed range. Enter {min}–{max}.” Sources: `gateway-desktop/src/{admin,config,limits}.rs`, `gateway-desktop/desktop/src/pages.rs`.

**Access**

```text
Access      ‹Public switch | Visitors | Firewall | Access policies›
Public switch        Public access Off       ☐ Cancel existing public runs
Visitors             Address | Requests | Refused | Last | Key | State | Actions
Firewall             Block list              Allow list
Access policies      Application / domains   Ordered reusable policies
```

- **Public switch:** **Public access** switch Off, **Cancel existing public runs when switching off** checkbox initially off. Show trusted proxies, current public runs, refusals since switch. Switch D without a trusted proxy. **Empty:** “No trusted proxy configured. Nothing is public.”
- **Visitors:** **Refresh**, address rows such as `203.0.113.24 · 14 requests · 2 refused · opencode`; **Block** and **Allow** require usable Cloudflare configuration and an editable rule. **Empty:** “No recent public requests.”
- **Firewall:** **Block an address** text `203.0.113.24`, **Block**; **Allow an address** text `198.51.100.0/24`, **Allow**; row **Unblock** or **Remove from allow list**; **Read Cloudflare again**. D for invalid address/CIDR or an in-flight change. Empty lists read “Nothing is blocked.” and “No allow list. All addresses proceed to the remaining checks.” For a hand-edited rule show its expression and reason. Preserve the existing explicit **Replace block rule** action with a fresh preview. An allow-list change explains who loses access.
- **Access policies:** Application selector `Home gateway`, read-only ID/type/domains/current policies, reusable-policy checkboxes `☑ Family`, `☐ Contractors`, selected-row **Up**/**Down** D at order boundaries, **Save policies**/**Undo changes** D while clean. Show replacement of application-local policies, other covered domains, and backup destination before confirming.
- **Error:** “Cloudflare rules could not be read. Check the zone and token.” **Open Settings**. Failure of one section leaves successful sections usable. Sources: `gateway-desktop/desktop/src/pages.rs`, `gateway-desktop/src/{cloudflare,access,public}.rs`, `gateway-desktop/src/panel/mod.rs`.

### OpenCode

**Models & providers**

```text
Models & providers     [Connect to OpenCode] [Add provider]
Default model ‹Let OpenCode choose›           Filter “”
Gateway catalog ▾    ID | Backend | Measured context | Output | Configured
Home gateway ▾       192.168.1.3:18090/v1 · opencode          [Sync models] […]
Model                Context       Output      Enabled       Actions
gpt-6.2-sol          500,000       Unset       On            [Edit] [Test]
```

- **Default model** is a grouped searchable model picker with optional supported effort. Include live and draft entries, and display missing current references. **Filter** matches provider, model ID, and display name. **Gateway catalog** expander shows the nine rows in §3, measured source, last discovery, and configured state. **Connect to OpenCode** can adopt the selected row’s existing provider.
- Each configured provider header shows ID, URL, reachability and last observation. **Sync models**, **Edit provider**, **Delete provider**, **Add model**. Delete reviews dependencies. **Sync models** is D without a valid origin. Generic providers retain LM Studio native discovery and compatible `/models` discovery as appropriate.
- Each model row has **Enabled** switch, **Use as default** radio D when disabled, **Edit**, **Test** D until saved and usable, **Create agent** D when disabled. Show tools, vision, and reasoning in detail at narrow widths. Inspector includes **Rename ID**, **Duplicate**, **All fields**, **Delete model**.
- **Empty:** “No providers configured. Connect your home gateway or add a model server.” **Error:** “OpenCode’s live catalog is unavailable. Showing models from this file.” Gateway-catalog discovery failures get their own notice. Sources: `studio-src/studio/src/{backend.js,pickers.js,core.js}`, `studio-src/studio/src/pages/models.js`, `gateway-desktop/src/openai.rs`.

**Agents**

```text
Agents         [New agent] [Import from OpenCode]
Default agent ‹OpenCode default (build)›       Filter “review”
Agent        Model                    Mode       Edits       Offered as
review-sol   home-gateway/gpt-6.2-sol  Subagent   Blocked     gateway-reviewer
[Edit] [Test subagent] [Open worker]
```

- **New agent**, **Import from OpenCode**, **Default agent** picker, **Filter** text. Include `build`, `plan`, `general`, and `explore` as built-in choices and mark explicit overrides.
- Each row has **Enabled** switch, **Edit**, **Delete**, **Test subagent** D for a disabled or primary-only agent. **Offer as worker** opens the worker draft with the agent selected. For an offered agent show **Open worker**; if several refer to it, show a chooser. Detail shows description, hidden state, model/effort, permission summary, and worker references.
- **Empty:** “No custom agents. Create an agent or override a built-in.” **Error:** “review-sol refers to a missing model. Choose a model or restore the provider.” Sources: `studio-src/studio/src/pages/agents.js`, `studio-src/studio/src/{pickers,core}.js`.

**Configuration**

```text
Configuration        ‹Context | All settings | Raw JSON›
Context              ‹Native compaction | Magic Context›
Worker service       ‹Separate worker service | Personal OpenCode›
All settings         field tree ▸      value / type / validation
Raw JSON             document editor   schema source · line / column
[Reload OpenCode] [Restart OpenCode]                 local draft bar
```

- **Context management** segmented selector, sample `Native compaction`. Show plugin spec and native compaction state. Choosing Magic preserves its installed version, sets `compaction.auto=false` and `prune=false`; choosing Native removes the plugin, enables auto compaction, and removes its retired prune override. If disk has both or neither, leave the selection unresolved with “Choose one context manager.”
- **Worker service** selector, sample `Separate worker service`. `Personal OpenCode` writes `magicContextInJobs:true`; Separate removes that override. Show the affected `workers.json` and explain that existing sessions belong to their original profile. Keep this setting reachable even when Magic Context is currently off.
- **All settings** uses the schema editor specified below. **Raw JSON** is an editable multiline view of the logical OpenCode document with protected secret placeholders, **Find** text, **Next match**, **Previous match**, and **Validate**. Known secret placeholders round-trip as references to original values. Preserve unaffected JSONC comments on save. Schema source label is `Live`, `Cached`, or `Bundled`.
- **Reload OpenCode** requires saved config. **Restart OpenCode** requires saved config and opens an interruption preview. Show “Restart required to load the plugin” after the relevant change.
- **Empty:** “No OpenCode configuration yet. Saving creates {path}.” **Error:** “Invalid JSON at line 18, column 7. Your draft is still open.” Sources: `studio-src/studio/src/pages/{context,advanced}.js`, `studio-src/studio/src/{state.js,schemaEditor.js,core.js,schema.json,model-schema.json}`, `studio-src/studio/src-tauri/src/main.rs`.

### Claude Workers

**Workers**

```text
Workers       [New worker] [Add starter set]           Filter “”
Default worker ‹First OpenCode worker›
Worker            Runs             Effective target         Account       Enabled
gateway-reviewer  OpenCode agent   home-gateway/gpt-6.2-sol  Server Codex  On
cc-reviewer       Claude Code      opus                     Local Claude  On
Worker sign-ins ▾        Separate worker service           [Check sign-ins]
```

- **New worker**, **Add starter set** D when all three starter names exist, **Filter**, **Default worker** picker with fallback and enabled names. A migrated preview offers **Save this list**. Show “Run bridge setup to migrate the old settings folder” when the existing pre-v4 guard applies.
- Row **Enabled** switch, **Edit**, **Rename**, **Delete**, **Test worker** D when disabled, unsaved, or unresolved. An OpenCode row has **Open agent**. Detail shows actual account source, edit policy, description, and effective effort. Direct Codex can show its image capability without implying the gateway exposes image generation.
- **Worker sign-ins** expander initially says “Check sign-ins for saved workers.” **Check sign-ins** is explicit and D while pending. Rows show provider and reported status. **Sign in** opens the helper terminal when applicable; **Enter API key** appears for a supported key method; **Sign out** appears for a stored credential. Personal mode displays “Jobs use personal OpenCode. These sign-ins belong to separate worker mode.” For a managed gateway key show **View key** and distinguish “Configured” from an actual test result.
- **Empty:** “No workers offered. Add the starter set or offer an OpenCode agent.” Sign-in empty: “No saved OpenCode workers.” **Error:** “Could not read worker sign-ins. Check the bridge installation.” **Open Bridge**. Sources: `studio-src/studio/src/pages/{workers,workerSignIn}.js`, `studio-src/studio/src-tauri/src/worker_auth.rs`, `studio-src/studio/test/worker-signin.test.mjs`, `studio-src/job-service.mjs`.

**Bridge**

```text
Bridge        Installed · workers                      [Check again]
Installation      Installed version / latest / folder
Registration      Claude Code ✓              Claude Desktop ✓
Dependencies      Node.js ✓    Claude CLI ✓    OpenCode ✓    Codex CLI ✓
Setup             installed script source / effect     [Run setup again]
```

- **Check again** reads installation, registrations, versions, and executable availability. Display each result separately. Latest-version lookup failure reads **Latest version unknown**.
- The setup button reads **Install bridge**, **Update to {version}**, **Run setup again**, or **Migrate earlier installation**, according to state. It opens a preview identifying the setup source, terminal interaction, installation directory, registrations, and session restart required. After launch show **Setup started** until a check confirms the result.
- **Empty:** “Bridge is not installed on this PC.” **Error:** “Earlier bridge settings were found. Finish migration before saving the worker list.” Migration also reports old jobs that must finish. Sources: `studio-src/studio/src/pages/bridge.js`, `studio-src/studio/src-tauri/src/main.rs`, `studio-src/README.md` under “Renamed in 4.0.0.”

### Application

**Settings**

```text
Settings       ‹Connection | Files & recovery›
Gateway        Server / SSH key file / Remote command / Inference URL
Cloudflare     Account / Zone / Hostname / API token
Tests          SSH status / Cloudflare rules / Cloudflare Access
Files          Resolved paths / backups / pending changes / version
[Undo edits] [Save settings]
```

- **Server** text `operator@192.168.1.3` (empty means local), **SSH key file** path `~/.ssh/id_ed25519` with **Browse**, **Remote command** text `model-gateway`, **Inference URL** text `http://192.168.1.3:18090/v1`. Store the added client URL in app preferences keyed by target. Keep the CLI’s `operator.conf` syntax intact.
- **Account ID**, **Zone ID** text fields, **Public hostname** text `gateway.example.org`. **API token** shows `Saved`; **Replace** opens an empty masked input, **Keep saved token** cancels replacement. **Test SSH**, **Test rules**, **Test Access** use entered settings; D while their own test runs or required inputs are invalid.
- **Undo edits**, **Save settings** D while clean. Save preserves unmanaged `operator.conf` lines and the protected `cf-token` convention. **Files & recovery** lists resolved operator/OpenCode/workers paths, local app version, schema source, backups, pending repair, and journal status. **Review recovery** D without a pending operation; **Restore backup** D without a selected backup; **Import setup**, **Export setup** open the transfer dialog.
- **Empty:** “No operator settings saved. Enter a server or use a local gateway.” **Error:** “operator.conf line {n}: {reason}. Correct the file or undo your edits.” Sources: `gateway-desktop/desktop/src/{settings,conf}.rs`, `studio-src/studio/src-tauri/src/main.rs`.

### Main dialogs

The layouts below run from title to body to pinned footer. A field labelled *required* disables the affirmative button while empty. Background controls are inert while a modal is open. Close, Cancel, or Back during an uncommitted step preserves the owning page’s draft. After a committed external action, the dialog reports the result or opens recovery.

| Dialog and layout | Controls, sample values, and states | Empty or error text |
|---|---|---|
| **Connect to OpenCode** `Target → Models → Access → Review` | **Gateway** read-only SSH target; **Client URL** text; **Destination** picker `Home gateway (existing)` or `New provider`; **Provider ID** text `home-gateway`; **Display name** text `Home gateway`. Model table has per-ID checkboxes, context, output, source, **Select all verified**, **Clear**. Access has **Credential** `‹Keep current / Create key›`, required **Key label** `opencode`, **Runs at once** `2`, **Expires in days** `90`, read-only proposed route `chat` and selected model list. Optional **Create named agent**, **Offer as worker** reveal name, model, permissions and mode; worker requires agent. **Back**, **Next**, **Cancel**; final **Create key and connect** or **Connect using current key**. Review names every path, consumer, effective grant, and protected credential destination. | “Select at least one model.” “A provider with this ID points to another host.” “Secure key references could not be verified for this OpenCode version.” |
| **Review & save / recovery** `Targets → field changes → steps → footer` | Per-file expander `opencode.json`, `workers.json`; columns **Field**, **On disk**, **Proposed**; optional changes get checkboxes, required dependencies are locked and explained. **Back to edit**, **Save** D on conflict. On conflict, **Compare latest**, **Keep disk value**, **Use draft value** per field, then review again. Partial result shows **Retry unfinished step**, **Undo completed changes**, **Close**. Restore and undo use the same preview with actual inverse operations. | “Nothing to save.” “workers.json changed outside the app.” “Provider saved. Worker list still needs saving.” |
| **Test route** `Execution path → request → observed stages → result` | **Path** `‹Gateway API / OpenCode subagent / Claude worker›`, **Target** picker, **Expected model** read-only, **Prompt** read-only `Reply with exactly OK.`, **Test directory** read-only empty app test workspace, **Timeout** number `60 s`. **Run test** D while running or unresolved, **Cancel test** enabled only in flight, **Close**. Stages show their own states and timestamps; **View job**, **View run**, **View key** require a known ID. | “Save this worker before testing.” “The API answered, but OpenCode resolved a different model.” “Claude login reached a usage limit. Reset time unavailable.” |
| **New key / Edit key limits** `Identity → scope → expiry → footer` | **Label** text `deepseek-harness`, read-only on edit; **Runs at once** number `1`; **Models** token field `sonnet`; **Routes** boxes Chat, Responses, Completions, Messages; **Expiry** `‹Keep / Never / In days›`, **Days** `90` only for In days; Keep only on edit. **Cancel**, **Create key** or **Save limits**. Generic empty model/route scopes display “All models” / “All routes” explicitly. Remote labels exclude spaces. | “Enter a key label.” “Runs at once must be 1–1024.” “Expiry must be 1–3650 days.” |
| **One-time key** `Label + ID → masked secret → acknowledgement` | Used for manual creation/rotation. **Reveal once** button, protected selectable value rendered as `kweb_4e81aa03_••••`, **Copy**, **I have stored it, close**. Managed provisioning writes directly to the protected destination. Copy is explicit; clear the clipboard later only if the app still owns the same contents. | “Copy failed. Reveal and select the key to copy it.” |
| **Confirm gateway change** `Target → consequence → core warnings → footer` | Show exact run, record ID, address, policy order, or limit; **Cancel** plus a specific verb: **Cancel run**, **End waiting runs**, **Drain**, **Rotate key**, **Revoke key**, **Remove revoked keys**, **Switch public access off/on**, **Change list**, **Replace block rule**, **Save policies**, **Apply limit**, or **Save live limits**. Rotation includes optional **New expiry in days**. Submit the core’s plan token and disable the affirmative button in flight. | “The target changed since you reviewed it. Review the updated change.” |
| **Add / Edit provider** `Preset → identity → endpoint → authentication` | **Preset** `‹LM Studio / Ollama / llama.cpp / vLLM / Other compatible›`; **ID** `lmstudio`; **Name** `LM Studio`; **Server URL** `http://127.0.0.1:1234/v1`; **Credential** `‹Keep / None / Reference / Replace›`; **Key or reference** masked unless a nonsecret reference; **All fields**; **Cancel**, **Add to draft** or **Apply to draft**. Generic local endpoint suggestions require explicit selection before use of a credential. | “Enter a valid server URL.” “That provider ID is already in use.” |
| **Edit model** `Identity → limits → capabilities → advanced` | **Model ID** `gpt-6.2-sol`; **Display name** `GPT-6.2 Sol`; **Server model ID** optional; **Context** `500,000`, **Max output** empty, **Max input** empty, **Temperature** empty; **Tools** On, **Vision** Off, **Reasoning** `‹Auto / Off / On›`; On reveals supported **Effort levels** checkboxes and **Default effort**. **Enabled**, **Use as default** D when disabled, **All fields**, **Cancel**, **Apply to draft**. Add and duplicate use the same form with a new ID. | “This model ID already exists.” “Enter a positive whole token count or leave it unset.” |
| **Sync models / import agents** `Source → grouped candidates → selected changes` | Sync groups **New**, **Changed**, **Missing**, with old/new values, source, dependency count, per-row checkbox, **Select all new**, **Clear**, **Cancel**, **Apply to draft** D with no selection. Missing removals and overwriting operator limits default off. Import groups candidates by provider; editable **Agent name**, **Mode for all** `Both`, **Edits & shell for all** `Ask first`, **Select all**, **Select none**, **Import to draft**. Preserve Studio’s candidate filtering for free and older model lines. | “Everything already matches.” “No eligible models.” “Two selected agents have the same name.” |
| **New / Edit agent** `Identity → model and permissions → instructions` | **Name** `review-sol`, **Model** grouped combo, **Effort** when supported, **Mode** `‹Subagent / Primary / Both›`, **Description** text, **Edits & shell** `‹Ask first / Blocked / Allowed›`, **Hidden** Off, **Enabled** On, **Instructions** multiline, **Permissions & all fields**, **Offer as worker** checkbox off for ordinary creation, **Cancel**, **Apply to draft**. Preserve custom ordered permission rules. | “Choose a unique agent name.” “Effective shell permissions allow unattended commands. This agent cannot serve read-only jobs.” |
| **New / Edit worker** `Identity → runner-dependent fields → policy` | **Name** `gateway-reviewer`; **Runs** `‹OpenCode agent / Claude Code / Codex CLI›`. OpenCode shows **Agent** `review-sol`, **Model override** `Agent’s own`, **Effort override** `Default`. Claude shows **Model** `‹haiku / sonnet / opus / fable›` and supported **Effort**. Codex shows editable **Model** `gpt-6.2-sol` or empty for CLI default, and Codex **Effort**. Direct runners show **Instructions** multiline. All have **File edits** `‹When Claude allows / Never›`, **Description**, **Enabled**, **Cancel**, **Apply to draft**. Changing runner clears incompatible fields in the draft. | “Choose an OpenCode agent.” “That worker name already exists.” |
| **Rename / remove configuration item** `Object → references → proposed edits` | **New ID/name** text for rename; preserve worker order, default references, model variants, and server ID. Show affected agents/workers/defaults. Removal offers a **Replacement** picker for each required reference or explicit inclusion of dependent removal. **Cancel**, **Rename in draft** or **Remove from draft** D until references resolve. Built-in agent override removal says “Restore built-in settings.” | “This provider still supplies review-sol. Choose a replacement or include that change.” |
| **Schema fields** `Field path → typed editor → validation` | Generate the label from the actual property key. String → text; credential → masked field; integer/number → numeric field; enum/union → **Value**/**Value type** selector; boolean → switch; object → expander, **Field to add**, **Add field**, **Custom field** where allowed, **Remove field**; array → indexed rows, **Add item**, **Move up/down**, **Remove item**. Unconstrained value → multiline JSON. Example `permissions[0].effect ‹deny›`. Unknown existing fields survive. **Cancel**, **Apply to draft**. Boundary reorder buttons D. | “No fields set. Add a field to override the default.” “permissions[0].effect is invalid.” |
| **Worker sign-in / key entry** `Provider + profile → masked field or terminal → result` | **Provider** read-only `deepseek`, **Profile** read-only `Separate worker service`; **API key** masked empty, **Cancel**, **Save worker key** D while empty. Clear the field before waiting for the backend. Send key bytes through the trusted helper’s stdin. Browser/device flow uses **Open sign-in terminal**; sign-out uses **Sign out of this profile**. On return show **Check sign-ins**. | “Enter an API key.” “The helper could not save this worker key.” |
| **Restart / setup** `Target → active sessions or registrations → footer` | Restart shows **Active sessions** `2` or `Unknown`, **Cancel**, **Restart OpenCode**. Setup shows script source, target directory, dependencies, Claude registrations, migration effects, **Cancel**, **Open setup terminal**. **Check again** after terminal work. | “The service did not answer. The number of interrupted sessions is unknown.” “Migration is waiting for earlier jobs to finish.” |
| **Import / export setup** `Direction → file → contents → redacted preview` | **File** path plus **Browse**, selectable **Providers**, **Agents**, **Workers**, dependency preview. Import shows **Resolve name collision** and **Bind credential** per affected provider. **Cancel**, **Export redacted setup** or **Import to draft**. Export allowlists known portable fields; custom headers, instructions, arbitrary JSON and paths require explicit review or omission. Never export raw configs wholesale. | “Select at least one item.” “This provider needs a credential on this PC.” |
| **Find / unsaved changes** `Query → results` or `Changed files → decision` | Palette **Find a page, model, worker, key or action** text `sol`, result list with type/path, Enter to open, Esc to close. Unsaved close has **Keep editing**, **Discard draft**, **Review & save**. A discard-only confirmation names the affected files and provides **Keep editing**, **Discard**. | “No matches for ‘sol’.” Validation on close returns focus to the invalid field. |

Dialog behavior is based on `gateway-desktop/desktop/src/{paint,work}.rs`, `studio-src/studio/src/pages/{models,agents,workers,workerSignIn}.js`, `studio-src/studio/src/{schemaEditor,pickers,main}.js`, and `studio-src/studio/test/{core,forms,worker-signin}.test.mjs`. The proposed first acceptance journey is **adopt the hand-written provider → add Sol with 500,000 context and unset output → offer `gateway-reviewer` → receive `OK` through MCP → inspect the scoped key**. Render that journey at the reference and minimum sizes, in light and dark, plus external-edit conflict, failed credential save, and upstream-429 states. The existing screenshot harness paints the actual `App::paint` into a bitmap using isolated fixtures. Source: `gateway-desktop/desktop/examples/shots.rs`.

## 6. Toolkit gaps

Advance `mdshared-ui`, `mdshared-app`, and `mdshared-text` together from `0ac71897ed1158e97754e056751fb8fb99146150` to a tested, fixed revision of the supplied main. The owner reports a 50-commit gap. Capture the gateway frames across that pin change before porting Studio pages. Main already has tables with selection/check columns, `ComboBox`, `TokenField`, `TextArea` with find/undo, `PropGrid`, scroll areas, dialog overlays, settings rows, command palette, and optional AccessKit support. Its property grid displays selectable values; schema editing requires composition and domain logic. Sources: `gateway-desktop/desktop/Cargo.toml`, `toolkit/{AGENTS.md,README.md,docs/CATALOGUE.md}`, and `toolkit/crates/mdshared-ui/src/{table,combo,tokenfield,textarea,propgrid,overlay/mod,a11y}.rs`.

| Missing behavior | Build in | Size | Deliverable |
|---|---|:---:|---|
| Accessible synchronized change comparison | Toolkit | M | Paired before/after rows with shared scroll, stable field identity, keyboard hunk navigation, and compact stacked layout. The app supplies already-redacted values. |
| Native JSONC patching, schema validation, recursive binding | Shared config crate | L | Port Studio’s tested semantics, preserve comments and unknown fields, report errors at paths, and validate the rendered document before replacement. Compose existing toolkit fields and expanders. |
| Multi-file plus remote-key commit and recovery | App/domain crate | L | Revision-checked steps, protected backups, secret-free journal, exact partial results, conditional inverse edits, and reconciliation after an ambiguous remote response. |
| Managed OpenCode credential reference | Shared Windows credential/file helper | M | ACL-before-write, stable secret reference, guarded replacement, redaction, and cleanup. Reuse the gateway’s existing private-file primitive where applicable. |
| Measured model catalog and dependency resolution | App/domain crate | M | Join served IDs to measured limits, aliases, provider IDs, overrides, agent permissions, workers, and known key bindings. |
| Route test runner and source-aware diagnostics | App plus bridge adapter | M | Execute actual API, delegated-agent, and MCP-worker paths; report stage, account, correlation evidence, and cancellation outcome. |
| Upstream-limit observation for all clients | Gateway server/panel types | M | Expose a sanitized backend, reason class, last occurrence, and optional upstream-supplied reset. Older gateways show observations from this app’s own tests only. |
| Native worker sign-in and runtime adapters | App | M | Lift Studio’s Rust command bodies out of Tauri, preserve trusted helper selection/stdin handling, and invoke the bridge through its supported interface. |
| Grouped rail, draft footer, setup steps, and inspector routing | App | S | Compose the existing painter, focus, sections, settings, and overlay primitives. These layouts need no new toolkit widget. |

## 7. Risks and open questions for the owner

1. **Credential scope.** Is one `opencode` credential shared by this PC’s personal and isolated worker OpenCode acceptable, or does worker traffic need separately revocable keys?
2. **LAN transport.** The specified inference URL sends a bearer credential over LAN HTTP; confirm that trust boundary for the default connection.
3. **Codex output limits.** Four context windows are measured; keep output unset until the server login supplies verified output ceilings.
4. **Alias drift.** `default` currently means Sonnet 5.5; show the measurement date and require review when an alias or login changes.
5. **Delegation compatibility.** Verify named subagent invocation, bridge runner mode, file-key expansion, and project overrides on the installed OpenCode version.
6. **Quota evidence.** A Claude usage-limit 429 alone cannot identify the weekly bucket or its reset time.
7. **Recovery boundary.** SSH failure after key creation or rotation can leave ambiguous remote state; recovery must reconcile by identity before retrying.
8. **Release verification.** This was a read-only source review. No files were changed, builds or screenshot harnesses run, or live services contacted. Native rendering, installer upgrade, and the end-to-end acceptance journey remain implementation checks.
## 8. Owner decisions and changes after the mockups (2026-12-04)

- **One key.** One gateway key, `opencode`, serves both the owner's OpenCode and Claude Workers' worker service. No separate worker key.
- **LAN HTTP is accepted** for `http://192.168.1.3:18090/v1`. The connect flow shows the endpoint in its review; no extra warning step.
- **The merged app replaces Workers Studio** in Claude Workers' setup (setup.ps1/setup.sh install the merged app; the Tauri Studio is retired after parity).
- **GPT model limits are known values, not "Unset".** Context is the ChatGPT-login cap the gateway runs under: gpt-6.2-sol and gpt-6.1-terra 500,000; gpt-6.2-astra and gpt-6-luna 272,000. Output is 128,000 for all four (OpenAI's own entries in OpenCode's bundled model data: context 1,050,000, input 922,000, output 128,000; the 1,050,000 context applies to the paid API, not a ChatGPT login). Claude aliases: context 1,000,000, output 128,000 (measured).
- **Set up the gateway** (new page; Application group, also the Overview empty state and linked from Settings): step-by-step installation of model-gateway on a Linux server, following the [gateway guide](../gateway/docs/gateway.md):
  1. Requirements on the server: Linux x86_64, the user the gateway runs as, the Claude CLI logged in (`claude` path), optionally the Codex CLI (`codex login`).
  2. Get the binary: `cargo build --release --locked --manifest-path gateway/Cargo.toml --bin model-gateway`, or the static musl build, then `scp model-gateway <user>@<host>:~/.local/bin/`.
  3. Named keys: `model-gateway keys new opencode` (secret shown once).
  4. Service: `model-gateway systemd-unit --limits-in ~/.config/model-gateway/gateway.conf --host <lan address> --port 18090 --keys ~/.config/model-gateway/keys.json --claude ~/.local/bin/claude [--codex ~/.local/bin/codex --codex-model ...] > ~/.config/systemd/user/model-gateway.service`, `systemctl --user daemon-reload && systemctl --user enable --now model-gateway`, `loginctl enable-linger "$USER"`.
  5. Connect this app: Settings → Server and SSH key file, **Test SSH**.
  6. Optional: the web panel (`model-gateway web password`, `web systemd-unit`), the Cloudflare tunnel and Access.
  Every command has **Copy**; steps 2–5 have **Check** buttons that verify over SSH (binary and version, keys file, service active, `/health` 204) and show the result inline. Commands are filled in from Settings (host, user, port).
- **Reviews** use a gpt-6.2-astra (high) worker, not an Opus-high agent.
