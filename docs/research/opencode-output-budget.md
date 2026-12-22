# OpenCode output limits after context reduction

2026-12-18 · Investigation and proposed upstream fix · Tested on OpenCode 2.5.1

**Fix the default output budget in OpenCode's primary request builder.** It
currently fits the reply to the history *before* session hooks rewrite it.
Re-fit the host-owned default to the prompt that will actually be sent. Keep
explicit overrides intact. A separate continuation guard should stop repeated
cutoffs even when the model calls tools between attempts.

## What happened

The Tree reviewer was an OpenCode subagent using `home-gateway/gemini-4-neon`.
OpenCode managed the conversation; the Gateway translated Chat Completions to
Antigravity CLI calls. There was no Workers MCP job in this path.

The initial 200-message sample contained five `length` finishes. Paging the
session message API to exhaustion and deduplicating by message ID gave **1,951
records across 11 pages, including 67 `length` finishes and 1,806 `tool-calls`
finishes**. All 67 reported 1,024 output and zero input tokens. These are
reported counts, not independent tokenizer measurements or proof of 67
identical reports. The completed review was not recovered.

OpenCode's model API showed a 200,000-token context window and a 32,000-token
output limit. Native auto-compaction was disabled with Magic Context in use.
The session usage API showed zero native compactions and zero measured input.
Two reads estimated 4,199,930 and 4,295,996 tokens. These are estimates of
stored context, **not** the size of a request Neon received. No original HTTP
capture was available. The following test isolates the mechanism.

## Reproduction without a subscription, Gateway or Magic Context

Run `python reproduce-output-budget.py /path/to/opencode` from this directory
using the actual CLI executable. The script uses temporary settings, a private
standalone database and a loopback Chat Completions stub. It never sends a real
model request. The test plugin replaces the user content with `PING` but does
not set any generation options. Native auto-compaction is off.

With an 8,192-token window and a 4,096-token output cap:

| Original user characters | Final user text | Captured `max_tokens` on 2.5.1 and 2.6.4 |
| ---: | --- | ---: |
| 16 | PING | 4,096 |
| 19,000 | PING | 2,203 |
| 26,000 | PING | 1,024 |

The probe exits 1 on the affected build. The middle value depends on the
harness prompt. The regression criterion is
that all three short final prompts get the full 4,096, not a particular
intermediate value. The small window makes this reproducible without a long
agent session. A hook that *expands* a prompt presents the opposite risk:
the original budget can be too large.

## Evidence and ownership

1. [OpenCode runner](https://github.com/anomalyco/opencode/blob/v2.5.1/packages/core/src/session/runner/llm.ts#L298-L328)
   estimates the loaded history and passes it to request preparation.
   [The estimator](https://github.com/anomalyco/opencode/blob/v2.5.1/packages/core/src/session/compaction.ts#L1189-L1260)
   uses a positive reported prompt count as an anchor. Without one it estimates
   the transcript. In [Gateway `run.rs`](../../gateway/src/run.rs#L1824),
   Antigravity and Codex tool-call replies report no usage because the CLI
   gives the turn total at the end. This makes long tool loops particularly
   exposed. Fabricating input counts would corrupt usage accounting.
2. [OpenCode `outputLimit`](https://github.com/anomalyco/opencode/blob/v2.5.1/packages/core/src/session/model-request.ts#L60-L110)
   computes `room = floor(context × 0.99) − measured − ceil(estimated × 1.15)`
   for primary turns. It clamps room to at least 1,024, then caps it at the
   requested output. Unknown output defaults to 32,000; **1,024 is the floor,
   not the default**. A larger catalog window only postpones the problem.
3. [Request preparation](https://github.com/anomalyco/opencode/blob/v2.5.1/packages/core/src/session/model-request.ts#L464-L535)
   puts this number into `options.maxTokens` before `session.context` runs.
   [Magic Context's hook](https://github.com/cortexkit/magic-context/blob/5a5e986c13ab1b67baf43cc3fa502646bc53daed/packages/plugin/src/v2/hooks/context.ts#L5252-L5310)
   rewrites context and checks input fit on applicable paths. It does not
   restore the host's output budget for ordinary managed turns. OpenCode
   builds the request with the old option. This also happens with the tiny
   replacement hook above.
4. [Gateway `run.rs`](../../gateway/src/run.rs#L1078) enforces a client limit
   below the configured threshold (32,000 here) at approximately
   [four visible characters per token](../../gateway/src/run.rs#L1247).
   When full it [returns `length`](../../gateway/src/run.rs#L1692-L1704)
   and estimates output if final CLI usage is unavailable. This explains the
   reported 1,024 without implying a native Neon limit.
5. [OpenCode's retry guard](https://github.com/anomalyco/opencode/blob/v2.5.1/packages/core/src/session/runner/llm.ts#L435-L458)
   checks the last three user/assistant records. An intervening assistant
   tool-call record breaks the streak. A synthetic continuation does not
   guarantee that the model will resume instead of starting over.

Source checks: the same pre-hook calculation is present in
[2.6.4](https://github.com/anomalyco/opencode/blob/a448ad5c1c124f63b3395a2099a9f19269282247/packages/core/src/session/model-request.ts)
and [dev at 6a94c298](https://github.com/anomalyco/opencode/blob/6a94c298731ae9125fb0ff2956d69690b20d5cd8/packages/core/src/session/model-request.ts).
The SHA-256-verified Windows 2.6.4 release reproduced all three values;
dev was inspected only. Installed Magic Context was
0.49.150; the linked source is the separately inspected master snapshot.

## Proposed fix in OpenCode

* Keep the provisional default visible to existing [session hooks](https://opencode.ai/docs/build/plugins/server).
  Track whether a hook **wrote or deleted** `maxTokens`, including assigning
  the same value or replacing the options object. Preserve that choice.
  Comparing only the numbers cannot distinguish an intentional 1,024 cap.
  If the hook boundary serializes drafts, carry an explicit override marker
  across it rather than relying on object identity.
* For primary requests whose prompt was rewritten, materialize the final
  system blocks, resolved tool schemas, converted messages and bounded media
  once. Reuse those exact inputs for estimation and `ai.request`. Extract
  [the existing request estimator](https://github.com/anomalyco/opencode/blob/v2.5.1/packages/core/src/session/compaction.ts#L1298-L1334)
  to a shared module to avoid a circular import. Do not run hooks twice.
* When the default is still host-owned and the rewritten prompt is locally
  measurable, call `outputLimit(limit, { measured: 0, estimated: finalEstimate },
  WINDOW_HEADROOM)` **instead of** taking the minimum with the old budget.
  A measurement for a discarded prefix is invalid. Keep the existing measured
  path for unchanged prompts; do not count opaque provider checkpoints as
  empty history. If size cannot be established, retain conservative behavior.
  Keep genuine overflow handling and separate title, generate and compaction
  policies. Re-fitting must work in both directions.
* Independently, track output-limit retries per real user turn in durable
  runner state. After two automatic continuations, surface a partial-result
  error on the third cutoff. Do not reset on tool calls, synthetic nudges or
  process restart. Reset on completion or a new user instruction. Preserve
  partial text and pending tool state; never replay a tool to reconstruct it.

## Installed local fix and removal

Tracking [OpenCode #73148](https://github.com/anomalyco/opencode/issues/73148).
The local [gateway-budget plugin](../../tools/gateway-budget/budget.js)
replaces the fixed Neon override. Copy `tools/gateway-budget` to the OpenCode
config directory. Register the `before` directory first and the parent
directory last in `plugins` using absolute file URLs, with Magic Context
between them. Remove the old `neon-budget` registration. Order matters:
only writes between capture and fit can be distinguished from the host default.

For `home-gateway` primary turns the hooks compare estimated sizes, using
the live model catalog and OpenCode's margins. They raise budgets only on
shrinkage and lower them only on growth. Unknown limits, opaque content and
media leave the original budget intact. This is an estimate before provider
serialization; it cannot recover prior measured usage or predict HTTP rewrites.

The first hook also recognizes OpenCode's English output-limit continuation
and checks persisted messages for three cutoffs on the same model, allowing
intervening tool calls. A real user turn or a completed reply resets the count.
This guard depends on the continuation wording and available context history.
It cannot stop a pure tool loop or retries without that continuation marker.

Run `node --test tools/gateway-budget/budget.test.js` from the repository root.
Pass `--gateway-budget` after the executable in the Python probe to test both
hooks and a five-step alternating cutoff/tool-call sequence. OpenCode 2.6.3
and 2.6.4 sent 4,096 for all three prompts and stopped before request six.
An isolated live Neon run with Magic Context and a synthetic prompt reduction
finished in one step (`stop`, 2,442 reported output tokens, end marker present).
The original Tree session was not replayed.

**Do not generalize the fixed override or lower the Gateway threshold.**
Neither knows how much room the final prompt leaves. To retire the workaround,
first test the candidate OpenCode executable without the plugin. Require:

- The three cases above pass, plus a growing prompt reduces the budget.
- No-op hooks preserve measured input and cache accounting. Explicit caps,
  equal-value assignments, deletion, smaller model limits and opaque native
  compactions retain their semantics.
- A tool-heavy subagent with zero input usage and a reduced prompt finishes
  a response longer than 4,096 characters in one turn. An intentionally small
  client cap still cuts the response.
- A scripted `length → tool-calls → length → tool-calls → length` sequence
  terminates and preserves partial output. A new user turn gets a fresh budget.

Then remove both `gateway-budget` registrations from the global OpenCode
`plugins` array, reload, and repeat the live check. Restore both in their
original positions if it regresses.
The upstream changes and full acceptance matrix are proposals, not shipped fixes.
