# kweb-bridge

A small server that puts the Claude Code CLI behind the OpenAI chat-completions protocol and the
Anthropic Messages protocol, so that the kweb mail app's assistant can use Claude through either
its "OpenAI-compatible" or its "Anthropic" service setting, tool calls included. It is meant to
run on the owner's own Linux machine and be reached from the phone over the local network or
WireGuard. It replaces the test tool `dev/claude_bridge.py` (which stays as it is) and keeps that
tool's safety design.

The bridge is a transport. What the assistant may read or change is decided by the app's core;
the bridge adds no rules for the model. Its limits protect the machine it runs on and the
service, and each default is looser than the app's own limit of the same kind.

## Routes

| Route | What |
|---|---|
| `POST /v1/chat/completions` | OpenAI chat completions: streamed or whole, tools, images, `usage` (also `stream_options.include_usage`), `reasoning_effort`, `max_tokens`, `stop`, `response_format`, `tool_choice`, `parallel_tool_calls` |
| `POST /v1/messages` | Anthropic Messages: streamed or whole, `tool_use`/`tool_result` (with `is_error`), images, `usage` (with the cache fields), `output_config.effort`, `max_tokens`, `stop_sequences`, `tool_choice`, `system` as text or text blocks, system messages between turns; a `request-id` header (below) |
| `POST /v1/messages/count_tokens` | an **estimate** of the input tokens, `{"input_tokens": n}`, marked by the header `kweb-token-count: estimate`; runs nothing (below) |
| `POST /v1/responses` | OpenAI Responses: streamed (semantic events) or whole, `input` as a string or items (`message` with `input_text`/`input_image`/`output_text`, `function_call`, `function_call_output`), `instructions`, function tools, `tool_choice`, `parallel_tool_calls`, `max_output_tokens`, `reasoning.effort`, `text.format`, `usage`; keeps no state (below) |
| `POST /v1/completions` | legacy OpenAI completions: one `prompt`, streamed or whole, `max_tokens`, `stop`, `suffix`, `stream_options.include_usage`; no tools (below) |
| `GET /v1/models`, `GET /v1/models/<id>` | the models offered, in a form both kinds of client read (OpenAI's fields plus the Models API's `type`, `display_name`, `created_at`, effort capabilities, `has_more`, `first_id`, `last_id`); pages with `limit`, `after_id`, `before_id`; the id in the path is percent-decoded (`sonnet%5B1m%5D` is `sonnet[1m]`) |
| `GET /health` | `204`, no body, no key needed |
| `GET /healthz` | `200` with the text `ok`, no key needed (for checkers that want a body) |
| `GET /`, `/v1`, `/api/hello` | `200` with the text `ok`, no key needed: connectivity checks (Claude Code sends `HEAD /api/hello` first) |

Either key header works on every route: `Authorization: Bearer <key>` or `x-api-key: <key>`; when
a client sends both (one of them a placeholder), the request is let in if either is a key. The
`/v1` routes also answer without the prefix (`/chat/completions`, `/models`, ...), for clients
whose base URL was set without `/v1`. `HEAD` works wherever `GET` does. A wrong method on a known
route is a 405 with an `Allow` header; an unknown path is a 404 before the key is looked at.

## How it works

Every request runs `claude -p` with the conversation on standard input: as plain text, or, when
the conversation holds an image, as one user message of the CLI's `--input-format stream-json`
(see Images below).

- **Without tools** the CLI runs with no MCP server at all, as `dev/claude_bridge.py` does.
- **With tools** the bridge itself is the run's only MCP server, on a separate port that listens
  on loopback only. When the model asks for tools, the bridge sends them to the app as the
  protocol's tool calls (ids made by the bridge, unguessable) and ends that HTTP response
  (`finish_reason: "tool_calls"` or `stop_reason: "tool_use"`), and keeps the CLI process waiting
  with its MCP `tools/call` requests held open. The app runs the tools on the phone and sends a
  new request ending with the tool results; the bridge recognises the waiting run by the call
  ids, hands each result to its call (an Anthropic `is_error` result goes to the model as an
  error), and streams the rest of the same run in the new response. Further tool rounds, and
  several calls in one turn, work the same way.
- A follow-up must name only calls of the waiting turn, each once, with the same model and key.
  A call it leaves out is answered to the model with "the client sent no result for this call"
  (the app takes at most 8 calls of one turn and answers only those). A follow-up naming a call
  of no waiting turn, or with another model or key, is refused (409) and the waiting run is
  ended. Results whose ids name no waiting run (the bridge restarted, the run timed out or was
  ended to make room) start a fresh run with the whole conversation, earlier tool calls and
  results included, put into the prompt as fenced data.
- **Text sent with the results** still continues the waiting run: Claude Code puts
  `<system-reminder>` text blocks beside its `tool_result` blocks, an OpenAI client may send a
  user message right after its `tool` messages, and a Responses client a `message` item after its
  `function_call_output` items. Such text (and system messages there) goes to the model after the
  last result's text, under the line `[Sent with the tool results]`. A message with an image
  after the results cannot go into a tool result, so that conversation starts a fresh run.
- **Effort**: `reasoning_effort` (OpenAI) or `output_config.effort` (Anthropic) becomes the CLI's
  `--effort` (`low`, `medium`, `high`, `xhigh`, `max`; OpenAI's `minimal` and `none` become
  `low`); `--effort` on the bridge sets it for requests that name none. Other words are refused,
  so only these reach the CLI's command line. The app sends effort with its Anthropic service
  only.
- **Stop**: the app stops a streaming answer by closing the connection; the run ends at once and
  its process is killed (a whole, non-streamed request is treated the same). The app stops
  between tool calls by not sending the results; such a run waits up to `--followup-timeout`,
  but when all `--max-runs` slots are taken, a new request with the same key ends the run that
  has waited longest, and takes its slot.
- **Images**: OpenAI `image_url` and `input_image` parts (the URL as a string or as `{"url"}`;
  `detail` is ignored) and Anthropic `image` blocks with a `base64` source, in user messages,
  earlier ones included. Only `data:image/{png,jpeg,gif,webp};base64,...` URLs and base64 sources
  are taken (`image/jpg` is read as JPEG). The base64 must be standard and padded, without line
  breaks, and the data's first bytes must be the declared format's signature. A remote `http(s)`
  URL (or any other scheme) is refused with a 400: the bridge never fetches anything, so a client
  cannot make the bridge's machine reach an address. Images in system, assistant or tool
  messages, Anthropic `url` and `file` sources, and `file_id`s are refused. Image data never
  appears in a log, an error or the command line.
  - How it reaches the CLI: a request with an image runs the CLI with `--input-format
    stream-json` and writes one line to its standard input,
    `{"type":"user","message":{"role":"user","content":[...]}}`, whose content is the same
    conversation as the text prompt (earlier turns fenced as data) with each image as an
    Anthropic image block (`{"type":"image","source":{"type":"base64","media_type":...,"data":...}}`)
    where it stood. One message, because the CLI answers every user line as a turn of its own and
    takes no assistant lines. A text-only request goes in as plain text, exactly as before. Tools,
    MCP and parking work the same either way.
- **Audio and files** are refused with a 400 that says which (`audio input is not supported by
  the bridge`, `file and document input is not supported by the bridge (images are)`), and so is
  audio output (`modalities: ["audio"]`, `audio`).
- **Output tokens.** Every run gets `CLAUDE_CODE_MAX_OUTPUT_TOKENS=--output-tokens` (default
  128000), which limits each model turn, thinking included; the CLI lowers it to the model's own
  cap. The client's `max_tokens` (OpenAI `max_completion_tokens`, or the older `max_tokens`;
  Anthropic `max_tokens`) is never given to the CLI: the CLI cannot keep thinking out of it, so a
  small limit would be spent on thinking and the answer would come back empty or cut after a few
  words. Instead:
  - **none**, or one **at or above `--ignore-max-tokens-from`** (default 32000): nothing is
    enforced. Clients send such a large value to mean "as much as you need" (Anthropic's API
    requires `max_tokens`, and clients often send 32000 or more). If a turn still reaches the
    bridge's budget, the CLI's own handling goes on (it asks the model to resume).
  - **below it**: the bridge limits the answer's **visible text** to about four characters a
    token (`max_tokens: 10` gives at most 40 characters) and ends the answer there with
    `finish_reason: "length"` / `stop_reason: "max_tokens"`, ending the run. A turn that reaches
    the CLI's budget ends the answer the same way. The usage reports what the model really
    produced, thinking included, so `output_tokens` may be above `max_tokens`.

  With tool rounds the text limit holds for each response, not for the whole conversation.
- **Stop sequences** (OpenAI `stop`, a string or up to 16 strings; Anthropic `stop_sequences`) are
  applied by the bridge to the answer's text: the text ends before the first one, the run is
  ended, and the answer finishes with `finish_reason: "stop"` / `stop_reason: "stop_sequence"`
  (with `stop_sequence`). Text that could be the start of a stop sequence is held back until it
  is clear. The usage then covers the model turns that had ended before the stop.
- **`response_format`**: `json_object` and `json_schema` add a sentence (and the schema) to the
  system prompt asking for one JSON object; the CLI has no setting for it. A code fence the model
  puts around the answer is taken off, whole or streamed (a streamed answer holds back its first
  line until it is clear whether it opens a fence). An answer that is not JSON is given as it is,
  as OpenAI's JSON mode does; the schema itself is not enforced. `text` is the default.
- **`tool_choice`**: `none` offers no tools; `auto` is the default; a named function (Anthropic
  `{"type":"tool"}`) is the only tool offered and the system prompt asks for it; `required`
  (Anthropic `any`) asks for a tool call in the system prompt. The CLI cannot force a call, so
  the model may still answer in text.
- **`parallel_tool_calls: false`** (Anthropic `disable_parallel_tool_use`): only the first call of
  a turn goes to the client; the model is told that the others must wait and may make them again.
- Accepted and not used, because the CLI decides them or they have no meaning here:
  `temperature`, `top_p`, `top_k`, `frequency_penalty`, `presence_penalty`, `logit_bias`, `seed`,
  `user`, `metadata`, `store`, `service_tier`, `prediction`, `thinking`, a message's `name`, an
  image's `detail`, `cache_control`, `logprobs: false`. Refused: `n` other than 1, `logprobs:
  true` or `top_logprobs`, audio output.
- **Responses API** (`/v1/responses`) runs on the same machinery as chat completions: the same
  CLI runs, images, tool parking, limits and refusals. `input` is a string or a list of items:
  `message` items (role `user`, `assistant`, `system` or `developer`; content as a string or
  `input_text`, `input_image`, `output_text` parts), `function_call` items (joined to the
  assistant turn before them) and `function_call_output` items, so a follow-up that sends back
  the response's `output` items and the outputs works as with OpenAI; `reasoning` items are
  skipped. A `function_call_output`'s `output` is a string or a list of `input_text` and
  `input_image` parts (the images go to the model as the tool's images). `instructions` is the
  system prompt. Only `{"type": "function"}` tools (the flat form) are taken; `custom`
  (free-form) tools are refused in their own words, and hosted tools (`web_search`,
  `file_search`, `computer_use`, MCP, ...) are refused. `text.format` `json_object` / `json_schema` works as `response_format` above.
  `max_output_tokens` follows the output-token rule above; an answer cut by it has `status:
  "incomplete"` and `incomplete_details.reason: "max_output_tokens"`.
  - Streaming sends OpenAI's semantic events (`event:` plus `data:`, each with `type` and
    `sequence_number`): `response.created`, `response.in_progress`, `response.output_item.added`,
    `response.content_part.added`, `response.output_text.delta`, `response.output_text.done`,
    `response.content_part.done`, `response.output_item.done` (one per message and per function
    call; a call's `arguments` come whole, in one `response.function_call_arguments.delta` and
    its `.done`; as in OpenAI's SDK, `.done` carries no `name`, which is in the item), and
    `response.completed` (or `response.incomplete`). A failure is an `error` event followed by
    `response.failed` with the response as it stood. There is no `[DONE]` line.
  - It keeps no state: `store` is accepted and the answer says `store: false`;
    `previous_response_id`, `conversation`, a stored `prompt`, `item_reference` items and
    `background: true` are refused with a 400 (`the bridge keeps no stored responses,
    conversations or prompts; send the whole conversation in input`). `include`, `truncation`,
    `metadata`, `service_tier`, `temperature` and `top_p` are accepted and not used.
- **Legacy completions** (`/v1/completions`): the `prompt` (a string, or a list of one string)
  becomes the user message, and the system prompt asks the model to continue it exactly where it
  ends (with `suffix`: to fill the gap between the two). One run per request, so several
  prompts, token-id prompts, `n` or `best_of` other than 1, `echo: true` and `logprobs` are
  refused. No tools. The answer and the chunks are `text_completion` objects with `logprobs:
  null`; `max_tokens` and `stop` work as above.
- **CORS** is off by default: no `Access-Control-*` header is sent and an `OPTIONS` preflight is
  an ordinary request (refused without a key). `--cors-origin <origin>` (repeatable;
  `scheme://host[:port]`, or `*` given explicitly) turns it on for those origins only: a
  preflight from a listed origin gets a 204 with `Access-Control-Allow-Origin` (that origin, or
  `*`), `Allow-Methods`, `Allow-Headers` (the requested header names when they are plain
  tokens) and `Max-Age: 600`, without a key; responses to a listed origin carry
  `Access-Control-Allow-Origin` (so a page can read a 401 too) and
  `Access-Control-Expose-Headers: request-id, x-request-id, retry-after, x-should-retry`;
  `Vary: Origin` is always set.
  An origin not on the list gets no CORS header at all, never a reflected one. No
  `Allow-Credentials`: the key goes in a header, not a cookie. The key is still required on
  every real request.
- **Errors** of the OpenAI routes have OpenAI's form, `{"error": {"message", "type", "param",
  "code"}}`, with OpenAI's types (`invalid_request_error` for 4xx, `requests` for 429,
  `server_error` for 5xx) and codes (for example `code: "model_not_found", param: "model"`;
  `invalid_api_key` for 401), and every answer of an OpenAI route carries an `x-request-id`
  header. A request of the wrong shape names its route ("the request is not a messages
  request"). Every error answer says `x-should-retry: true` (busy, the CLI could not start or
  failed, the bridge failed or is shutting down) or `false` (everything else), which the OpenAI
  and Anthropic SDKs follow over their own guess from the status; a 429 also says
  `retry-after: 1`. The Messages routes have
  Anthropic's, `{"type": "error", "error": {"type", "message"}, "request_id"}`, with Anthropic's
  error types (`invalid_request_error` 400, 405, 409, 410; `authentication_error` 401;
  `not_found_error` 404; `request_too_large` 413; `rate_limit_error` 429; `api_error` 5xx). A
  model the bridge does not offer is a 404, as with both services.
- **The Anthropic side in detail** (what the Anthropic SDKs, Claude Code with
  `ANTHROPIC_BASE_URL`, Open WebUI, LibreChat and Continue send):
  - Headers: the key as `x-api-key` or `Authorization: Bearer`; `anthropic-version` and
    `anthropic-beta` are accepted whatever they say and change nothing (an unknown beta is not
    an error); a query such as Claude Code's `?beta=true` is ignored. Every answer of the
    Messages routes, and of the models routes when the request has `anthropic-version` or
    `x-api-key`, carries a `request-id` header (`req_` and 24 hex digits), and its error bodies
    name the same id.
  - `system`: a string or text blocks; `cache_control` anywhere is accepted and not used (the
    CLI does its own caching, which the usage's `cache_creation_input_tokens` and
    `cache_read_input_tokens` report). A message with role `system` between the turns (Claude
    Code sends them) joins the system prompt; one after tool results does not keep the
    follow-up from continuing its waiting run, which keeps the system prompt it started with.
  - Accepted and not used: `temperature`, `top_p`, `top_k`, `metadata`, `service_tier`,
    `thinking` (enabled, adaptive or disabled; the CLI decides), `context_management`,
    `container`, earlier `thinking` and `redacted_thinking` blocks. `output_config.effort` is
    used (above).
  - **Thinking is not passed on**: the CLI receives the model's thinking with its text left out
    (an empty `thinking` block with a signature, as checked on CLI 2.1.330), and a signature is
    useful only to the service that made it, while the next request goes through the bridge
    again and the CLI cannot take thinking back. So answers hold no `thinking` blocks and a
    stream has no `thinking_delta` or `signature_delta` events.
  - `stop_reason` is `end_turn`, `max_tokens`, `stop_sequence` (with `stop_sequence` set),
    `tool_use`, or `refusal` when the model's last turn ended so (the OpenAI routes say
    `content_filter`, the Responses route `incomplete` with `incomplete_details.reason:
    "content_filter"`).
  - Streaming sends the API's events: `message_start` (with the input and cache usage of the
    CLI's own first API call, sent when the CLI starts its turn; the whole usage comes in
    `message_delta`), `content_block_start` / `content_block_delta` (`text_delta`,
    and `input_json_delta` with a call's input whole) / `content_block_stop` per block,
    `message_delta` with `stop_reason`, `stop_sequence` and `usage`, `message_stop`, `ping`
    every `--heartbeat` seconds, and `error` on a failure.
  - Images inside a `tool_result` (base64 sources) reach the model as the MCP tool's image
    content, after the result's text (checked on CLI 2.1.330: the model sees them).
  - Refused with a 400 in plain words: `document` blocks (PDFs and text files), image `url` and
    `file` sources, server tools (`web_search_...`,
    `code_execution_...`, any tool with a `type` other than `custom`) and `mcp_servers`, a
    conversation that ends with an assistant turn (prefill: the CLI cannot continue a given
    answer).
  - **`count_tokens`** reads and checks the request as `/v1/messages` does (the same refusals)
    and starts nothing: the CLI has no way to count tokens without a model call. The answer is
    the bridge's estimate: about four characters a token, a few tokens per message and tool, and
    1600 per image (the figure for the largest image the API takes unscaled, so it errs high).
    It leaves out the CLI's own system prompt (a few thousand tokens, mostly cached), which the
    usage of a real answer includes. The header `kweb-token-count: estimate` says so.
  - **Models**: one form for both kinds of client (OpenAI's `object`, `created`, `owned_by` and
    the Models API's `type: "model"`, `display_name`, `created_at`). `limit` (1 to 1000),
    `after_id` and `before_id` page as the Models API does; a request with `anthropic-version` or
    `x-api-key` gets 20 a page by default (as from Anthropic), any other all of them. An id that
    is not offered gives an empty page; `limit` out of range, or both ids, is a 400.
  - **Claude Code** works pointed at the bridge (`ANTHROPIC_BASE_URL=http://<address>:<port>`,
    `ANTHROPIC_API_KEY=<the bridge's key>`), its own tools included: they reach Claude Code as
    tool calls and it runs them. It names full model ids (for example `claude-haiku-5-5`), so
    offer them with `--model`. Every turn is then a CLI run on the bridge's machine. Checked
    with Claude Code 6.28899.6 and CLI 2.1.330: its connectivity check, a `Read` tool round
    continued in the same run, and the answer.
- **OpenAI chat streams** look like OpenAI's: the first chunk is `{"role": "assistant",
  "content": ""}`, each choice has `logprobs: null`, and with `stream_options.include_usage`
  every chunk has `"usage": null` until the last, which has the usage and no choices.
- **Tool names** may be 64 characters, as both services allow. The CLI takes at most 63 behind
  its `mcp__app__` prefix, so a name longer than that goes to the CLI as its first 54 characters,
  `_` and 8 hex digits of its hash, and the client always sees its own name.

## Safety model

What the CLI can do:

- every built-in tool is off (`--tools ""`), MCP servers come only from the bridge's own config
  (`--strict-mcp-config`), only the bridge's tools are allowed, no settings are read
  (`--setting-sources ""`), no session is kept (`--no-session-persistence`);
- it runs in a new, empty temporary directory, removed after the run;
- the conversation goes on standard input, never on the command line; the system prompt goes
  in a private file (`--system-prompt-file`), never on the command line either; the only
  request values on the command line are the model name and the effort, both from fixed lists;
- its environment starts empty: only `PATH`, the home and temp directories, the locale, the few
  variables the CLI needs to find its login (`HOME`/`USERPROFILE`, `APPDATA`, `XDG_*`,
  `CLAUDE_CONFIG_DIR`, ...), exactly one of `ANTHROPIC_API_KEY` or `CLAUDE_CODE_OAUTH_TOKEN` if the
  bridge has one, `MCP_TOOL_TIMEOUT` and `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`;
- tool results from the app are passed to the CLI unchanged as the tool's text; the bridge adds
  no instructions of its own.

Who can reach it:

- it listens on `127.0.0.1` by default. A private address (10/8, 172.16/12, 192.168/16,
  fc00::/7, fe80::/10), such as a LAN or WireGuard one, is allowed only with a key; any other
  address needs a key and `--allow-public`. Without a key it refuses to start on anything but
  loopback;
- the key comes from `--key-file` (on Unix the file must not be readable by group or others) or
  from `KWEB_BRIDGE_KEY`, never from the command line or the config file. A key file may hold up
  to 16 keys, one per line (`#` lines are comments), for example one per device. Every key is
  compared in constant time. A wrong or missing key gets a fixed 401 after a short delay. An
  address that sends a wrong key 5 times in a row is locked out for 5 minutes (`--auth-failures`,
  `--lockout`); a missing key, a preflight and an unknown path do not count, and tries while
  locked neither count nor make the lockout longer. A loopback peer is never locked out (it is
  the bridge's own machine) unless it is a `--trusted-proxy`, in which case the client the proxy
  names counts instead (below);
- the MCP endpoint is on its own loopback-only port; the app-facing port never serves it. Each
  run has its own random secret, kept in a file only the bridge's user can read, never on a
  command line; without it the endpoint answers an empty 401.

Limits (resource bounds; all configurable): request body 24 MiB (raised from 2 MiB for images: a
phone photo is a few MiB, and base64 adds a third; a text-only setup can set `--max-body 2097152`),
20 images per request and 5 MiB per image (decoded), 128000 output tokens per model turn
(`--output-tokens`; a client `max_tokens` below 32000, `--ignore-max-tokens-from`, is used and
enforced instead), 2 runs at a time (waiting runs
count; more get 429 unless a waiting run can be ended for them), 2048 messages, 128 tools,
64 KiB per tool schema, 256 KiB of system prompt, tool names `[A-Za-z0-9_-]{1,64}`, 64 tool calls
per model turn, 100 tool rounds per run, 120 s for the app's tool results (and for a streaming
client that has stopped reading: such a client cannot keep a run and its slot), 30 minutes per
run, 64 connections per listener, 30 s without a byte while a request body arrives (a slow line
may take longer in all), the bodies being read at once at most one largest body per run and one
more (429 beyond that), and one line of the CLI's output at most twice the body limit (16 MiB at
least). Numbers above a sane maximum (for example `--max-runs` 1024, a time of a year) are
refused at start, in plain words. Models: `default`, `haiku`, `sonnet`, `opus`, `fable` and any added with
`--model`; other names are refused and never reach the CLI. A run that hits a limit, whose client
goes away, or that is still alive at shutdown is killed (and the child is started kill-on-drop,
so no path leaves it running). On Unix the CLI runs in its own process group and the whole group
is killed, so nothing it started is left. On Windows only the CLI's process is killed: the
WinGet `claude.exe` is the CLI itself (no shell or node wrapper in between) and starts nothing
that outlives a run, but a CLI behind a `.cmd` wrapper would leave the wrapper's child; point
`--claude` at the real executable.

Logs: one line per request (time, method, route, status, duration, bytes) and one per run end
(the reason), on standard error. Nothing of a request or an answer is logged, and errors sent to
the app are the bridge's own fixed sentences, never the CLI's text. The key and the secrets never
appear in logs, errors, `Debug` output or the process list.

## Which login backs it

The bridge answers with whatever Claude credential the CLI uses: the login of the user it runs
as, or `ANTHROPIC_API_KEY` / `CLAUDE_CODE_OAUTH_TOKEN` given to the bridge. Whether a given Claude
login or subscription may be used this way is the owner's decision under Anthropic's terms. An
Anthropic API key (`ANTHROPIC_API_KEY`) is the safe choice for a server.

## Use

```
cargo build --release -p kweb-bridge
# or, from any machine, a static Linux binary:
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
    cargo build --release -p kweb-bridge --target x86_64-unknown-linux-musl

mkdir -p ~/.config/kweb-bridge
kweb-bridge keygen > ~/.config/kweb-bridge/key && chmod 600 ~/.config/kweb-bridge/key
kweb-bridge --host 192.168.1.3 --port 18090 --key-file ~/.config/kweb-bridge/key --claude ~/.local/bin/claude
```

In the app choose either "OpenAI-compatible" or "Anthropic", address `http://<address>:<port>/v1`
(for example `http://192.168.1.3:18090/v1`), the key, and a model from the list. The app takes
plain `http://` only for a private address; the traffic is unencrypted, so use it only on a
network you trust or inside WireGuard.

A Tailscale address (100.64/10) is not private by the app's rules and needs `https://`. The
bridge has no TLS of its own (see below); put it behind something that has, for example
`tailscale serve` or Caddy, with the bridge on `127.0.0.1` **and a key** (on loopback the bridge
would otherwise run without one, and the proxy would expose that).

Behind a proxy on the same machine every request comes from `127.0.0.1`, so tell the bridge
which proxy it is, or the lockout cannot tell clients apart (and loopback is never locked out):

- **tailscale serve** and **Caddy** (`reverse_proxy 127.0.0.1:18090`) send `X-Forwarded-For`:
  `--trusted-proxy 127.0.0.1` (and `::1` if the proxy connects over IPv6). The rightmost address
  in `X-Forwarded-For` that is not a trusted proxy is the client, so a client cannot pick its
  address by writing one on the left.
- **cloudflared** sends `CF-Connecting-IP`: `--trusted-proxy 127.0.0.1 --client-ip-header
  cf-connecting-ip`.

The header is read only from a trusted proxy; from any other peer it is ignored.

**Open WebUI** and similar web front ends send a title, tags and follow-up suggestions beside
each answer, each a run of its own; give them a few slots (`--max-runs 4` or more), or their
extra requests get 429 (with `retry-after: 1`) while an answer runs.

Options (see `kweb-bridge --help`): `--host`, `--port`, `--mcp-port`, `--allow-public`,
`--trusted-proxy <ip>` (repeatable), `--client-ip-header`, `--cors-origin <origin>` (repeatable),
`--key-file`, `--config`, `--claude <path>`, `--model <name>` (repeatable), `--effort`,
`--max-runs`, `--max-body`, `--max-messages`, `--max-tools`, `--max-schema`, `--max-system`,
`--max-calls`, `--max-rounds`, `--max-images`, `--max-image-bytes`, `--output-tokens`,
`--ignore-max-tokens-from`, `--followup-timeout`,
`--run-timeout`, `--auth-failures`,
`--lockout`, `--heartbeat`, `--version`.

### Config file

`--config <file>` reads options first, one `name = value` per line, the long option names
without the dashes; `#` starts a comment line; options on the command line come after and win.

```
# ~/.config/kweb-bridge/bridge.conf
host = 192.168.1.3
port = 18090
key-file = /home/me/.config/kweb-bridge/key
claude = /home/me/.local/bin/claude
model = claude-haiku-5-5
effort = medium
```

### systemd user unit

`kweb-bridge systemd-unit <options>` checks the options as for serving and prints a user unit
whose `ExecStart` carries them (paths made absolute; `--claude` must be given as an absolute
path, and the key must come from `--key-file`):

```
mkdir -p ~/.config/systemd/user
kweb-bridge systemd-unit --host 192.168.1.3 --port 18090 \
    --key-file ~/.config/kweb-bridge/key --claude ~/.local/bin/claude \
    > ~/.config/systemd/user/kweb-bridge.service
systemctl --user daemon-reload && systemctl --user enable --now kweb-bridge
loginctl enable-linger "$USER"     # to run without a login session
```

The unit restarts the bridge on failure every 5 s (which also covers a LAN address that is not
up yet at boot), stops it with SIGTERM (every run is ended and its process waited for; the whole
control group is killed after 30 s), and reads an optional `~/.config/kweb-bridge/env`
(chmod 600) for `ANTHROPIC_API_KEY=...`.

## Operating it

### Named keys

`--key-file` with one plain key (or a few, one per line) keeps working. For several clients,
named keys are easier to manage:

```
kweb-bridge keys new phone --max-runs 1 --routes chat,responses
kweb-bridge keys new claude-code --models sonnet,opus --expires 90
kweb-bridge keys list
kweb-bridge keys rotate phone       # a new key for the label; the old one is revoked
kweb-bridge keys revoke claude-code
kweb-bridge --keys ~/.config/kweb-bridge/keys.json --host 192.168.1.3
```

- A key looks like `kweb_<id>_<secret>`. It is printed once, by `keys new` or `keys rotate`,
  and never again.
- The file (default `~/.config/kweb-bridge/keys.json`, or `%APPDATA%\kweb-bridge\keys.json`;
  `--keys` names another) holds only a random salt and `SHA-256(salt || secret)` per key. A
  presented key is checked in constant time. The file is written atomically, mode 600 in a 700
  directory, and refused when group or others can read it.
- Per key you can set an expiry in days, at most N runs at once (`--max-runs`), the models it
  may name (`--models`), and the routes it may use (`--routes`: chat, responses, completions,
  messages).
  - A request outside them is refused with 403 (wrong model or route) or 429 (too many runs).
  - These limits only narrow what the bridge allows; they never widen it.
- The bridge reads the file again within 2 s of a change. It also reads it at once when a
  `keys` command reaches it over the admin channel.
  - No restart is needed and running runs go on. A revoked key's next request is refused.
  - A file that turns invalid is ignored with a log line, and the last good keys stay.
- The serving bridge reads named keys only from `--keys`. It never picks up a default file by
  itself, so a key file lying around cannot change who may connect.
- The request log and the lockout line name the key's label (`key=phone`), never the key. A
  key from `--key-file` shows as `key-file`.

### Usage

The bridge counts, per key label, model, route, day (400 days) and hour (48 hours):
- requests, new runs and errors;
- input, output, cache-read and cache-creation tokens;
- time.

The counts are never content, and they are bounded (at most 20 000 rows). They are kept in
`<state dir>/usage.json`:
- the default state dir is `~/.local/state/kweb-bridge`, or `%LOCALAPPDATA%\kweb-bridge`;
- the file is written atomically, mode 600, every minute and at shutdown;
- a hard kill loses at most the last minute.

`kweb-bridge usage [--days N] [--json]` asks the running bridge. When none answers, it reads
the file.

### Admin channel and status

A running bridge opens an admin channel in its state dir:
- **Unix:** a Unix socket `admin.sock`, mode 600.
- **Windows:** a listener on 127.0.0.1 at a random port that refuses any other peer.

Either way, `admin.json` (mode 600 on Unix; on Windows it relies on the per-user ACL of
`%LOCALAPPDATA%`) holds the endpoint and a fresh random token. The token is compared in
constant time on every request. A wrong token waits and is refused.

What the channel can do:
- It serves status, usage, the log tail, live limits, drain, cancel a run, end waiting runs, a
  keys reload, the CLI's version and a small self-test.
- It shows no content and no key. Runs are named by an 8-character id, model, route, protocol,
  key label and age.
- It is separate from the HTTP port and gives network clients nothing new.

`kweb-bridge status [--json]` prints the status. Use the same `--state-dir` as the bridge.

Limits that can change while the bridge runs apply to new runs:
- `max-runs`, `max-messages`, `max-tools`, `max-calls`, `max-rounds`, `max-images`;
- `output-tokens`, `ignore-max-tokens-from`;
- `followup-timeout`, `run-timeout`, `heartbeat`.

The rest (sizes, addresses, keys, lockout) need a restart.

Draining refuses new runs with 503 while follow-ups of running ones go on.

### The terminal panel

`kweb-bridge tui [--state-dir <dir>] [--keys <path>]` works in any terminal, over ssh too, on
Linux and Windows. It has six tabs:

1. **Status:** runs, slots, waiting runs, 429s, errors by kind, runs by model. `c` cancels a
   run, `e` ends a waiting run, `E` ends all waiting runs, `d` drains.
2. **Usage:** grouped by key, model, route, day or hour (up/down). `w` changes the window.
3. **Keys:** `n` makes a key. Give a label and optionally the same options as `keys new`. The
   key is shown once, in a popup. `r` revokes a key and `o` rotates it.
4. **Control:** the live limits. Enter changes one.
5. **Health:** the CLI's version and login (`v`), and a tiny haiku test (`t`). `T` runs a tool
   round trip, which also checks the tool use id. The tab also shows connection snippets for
   OpenAI clients, Anthropic clients and Claude Code, and the effective config.
6. **Log:** the bridge's recent log lines (the last 1000).

Every action that changes something asks for a `y` first.

The Keys and Usage tabs work from the files when no bridge runs. Without `--keys`, the panel
manages the file the running bridge uses.

`kweb-bridge check <options>` validates options (and a config file) and prints the config they
make, without any secret.

## Left out on purpose

- **TLS.** rustls needs a crypto backend (ring or aws-lc) that is built from C for the target,
  which the static musl build from Windows cannot do with `rust-lld` alone, and it would roughly
  double the dependency tree. A TLS-terminating proxy in front (above) does the job.
- **Fetching images by URL**: a server-side request risk (see Images above).
- **Audio, files and PDFs**: the CLI's stream-json input might take document blocks, but nothing
  here needs them yet.
- **Embeddings, audio, image generation, files, fine-tuning, assistants, batches, skills, the
  Admin API**: the CLI cannot do them, or they need state the bridge does not keep.
- **A real token count**: only a model call can count (above).
- **Stored state in the Responses API** (`previous_response_id`, conversations, `GET` or
  `DELETE /v1/responses/<id>`, background responses): the bridge keeps nothing of a request or an
  answer once it is sent.
- **The legacy `functions` / `function_call` fields and `function` role**: replaced by tools in
  every current client; refused with a 400 that says so (`param: "functions"`).
- **Responses `custom` tools** (free-form input with a grammar): the CLI's tools take JSON
  input only.
- **An `install` subcommand** for the unit: printing it keeps the bridge from writing outside its
  own files; the shell line above installs it.
- **Several answers (`n`), logprobs**: the CLI gives one answer and no token probabilities.
- **The CLI's `--json-schema`**: it takes the schema on the command line, where request content
  must not go; `response_format` is asked for in the system prompt instead (above).

## Development

`cargo test -p kweb-bridge` runs the unit tests and integration tests that start the real bridge
on an ephemeral port with `fake-claude` (a second binary of this crate, `src/bin/fake_claude.rs`)
in place of the CLI. The fake speaks the same stream-json (usage included) and makes the same MCP
calls as CLI 2.1.325, driven by a script in `$CLAUDE_CONFIG_DIR/script.json`, so the tests need no
network and no login. It also reads `--input-format stream-json` and records the lines it got, so
a test checks the exact message an image request sends, and it can play a turn cut at the token
limit followed by the CLI's own "resume" turn. The stream-json input shape, the one-turn-per-line
behaviour and the `CLAUDE_CODE_MAX_OUTPUT_TOKENS` behaviour were checked against CLI 2.1.330.
The fake begins each run with a `message_start` carrying usage, as the CLI does, can write a
flood of text (`big_text`, for the test of a client that stops reading), calls a long tool by the
alias the bridge listed, and records the content types of each tool result.
`tests/data/probe-out.jsonl` is a recorded CLI stream (paths removed) used
by the stream parser's unit test. The key-file permission and SIGTERM tests run on Unix only;
`cargo clippy -p kweb-bridge --target x86_64-unknown-linux-musl --all-targets` checks that they
build.
