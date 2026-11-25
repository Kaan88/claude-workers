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
| `POST /v1/messages` | Anthropic Messages: streamed or whole, `tool_use`/`tool_result` (with `is_error`), images, `usage`, `output_config.effort`, `max_tokens`, `stop_sequences`, `tool_choice`; key as `x-api-key` |
| `POST /v1/responses` | OpenAI Responses: streamed (semantic events) or whole, `input` as a string or items (`message` with `input_text`/`input_image`/`output_text`, `function_call`, `function_call_output`), `instructions`, function tools, `tool_choice`, `parallel_tool_calls`, `max_output_tokens`, `reasoning.effort`, `text.format`, `usage`; keeps no state (below) |
| `POST /v1/completions` | legacy OpenAI completions: one `prompt`, streamed or whole, `max_tokens`, `stop`, `suffix`, `stream_options.include_usage`; no tools (below) |
| `GET /v1/models`, `GET /v1/models/<id>` | the models offered, in a form both kinds of client read (OpenAI's fields plus the Models API's `display_name`, effort capabilities and `has_more`) |
| `GET /health` | `204`, no body, no key needed |
| `GET /healthz` | `200` with the text `ok`, no key needed (for checkers that want a body) |

Either key header works on every route: `Authorization: Bearer <key>` or `x-api-key: <key>`. The
`/v1` routes also answer without the prefix (`/chat/completions`, `/models`, ...), for clients
whose base URL was set without `/v1`. A wrong method on a known route is a 405.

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
- **Output tokens.** Every run gets `CLAUDE_CODE_MAX_OUTPUT_TOKENS`, which limits each model turn
  (thinking included; the CLI lowers it to the model's own cap). Which value, and whether the
  bridge enforces it, depends on the client's `max_tokens` (OpenAI `max_completion_tokens`, or
  the older `max_tokens`; Anthropic `max_tokens`):
  - **none**, or one **at or above `--ignore-max-tokens-from`** (default 32000): the run gets
    `--output-tokens` (default 128000) and nothing is enforced. Clients send such a large value
    to mean "as much as you need" (Anthropic's API requires `max_tokens`, and clients often send
    32000 or more); taken as a hard limit it would cut long answers with thinking short. If a
    turn still reaches the limit, the CLI's own handling goes on (it asks the model to resume).
  - **below it**: the run gets the client's value, and when a turn reaches it the bridge ends the
    answer there with `finish_reason: "length"` / `stop_reason: "max_tokens"` and ends the run
    (the CLI would otherwise ask the model to go on).

  In a run with tool rounds the limit holds for each model turn, not for the whole answer.
- **Stop sequences** (OpenAI `stop`, a string or up to 16 strings; Anthropic `stop_sequences`) are
  applied by the bridge to the answer's text: the text ends before the first one, the run is
  ended, and the answer finishes with `finish_reason: "stop"` / `stop_reason: "stop_sequence"`
  (with `stop_sequence`). Text that could be the start of a stop sequence is held back until it
  is clear. The usage then covers the model turns that had ended before the stop.
- **`response_format`**: `json_object` and `json_schema` add a sentence (and the schema) to the
  system prompt asking for one JSON object; the CLI has no setting for it. A whole answer is
  checked: a code fence around it is taken off, and an answer that is not JSON is a 502 ("the
  model's answer is not valid JSON"). A streamed answer is not checked, and the schema itself is
  not enforced. `text` is the default.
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
  skipped. `instructions` is the system prompt. Only `{"type": "function"}` tools (the flat
  form) are taken; hosted tools (`web_search`, `file_search`, `computer_use`, MCP, ...) are
  refused. `text.format` `json_object` / `json_schema` works as `response_format` above.
  `max_output_tokens` follows the output-token rule above; an answer cut by it has `status:
  "incomplete"` and `incomplete_details.reason: "max_output_tokens"`.
  - Streaming sends OpenAI's semantic events (`event:` plus `data:`, each with `type` and
    `sequence_number`): `response.created`, `response.in_progress`, `response.output_item.added`,
    `response.content_part.added`, `response.output_text.delta`, `response.output_text.done`,
    `response.content_part.done`, `response.output_item.done` (one per message and per function
    call; a call's `arguments` come whole, in one `response.function_call_arguments.delta` and
    its `.done`), and `response.completed` (or
    `response.incomplete`; a failure is an `error` event). There is no `[DONE]` line.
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
  `Access-Control-Allow-Origin` (so a page can read a 401 too); `Vary: Origin` is always set.
  An origin not on the list gets no CORS header at all, never a reflected one. No
  `Allow-Credentials`: the key goes in a header, not a cookie. The key is still required on
  every real request.
- **Errors** of the OpenAI route have OpenAI's form, `{"error": {"message", "type", "param",
  "code"}}` (for example `code: "model_not_found", param: "model"`); the Messages route has
  Anthropic's, `{"type": "error", "error": {"type", "message"}}`. A model the bridge does not
  offer is a 404, as with both services.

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
  compared in constant time. A wrong or missing key gets a fixed 401 after a short delay, and an
  address that fails 5 times in a row is locked out for 5 minutes;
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
per model turn, 100 tool rounds per run, 120 s for the app's tool results, 30 minutes per run,
64 connections per listener. Models: `default`, `haiku`, `sonnet`, `opus`, `fable` and any added with
`--model`; other names are refused and never reach the CLI. A run that hits a limit, whose client
goes away, or that is still alive at shutdown is killed (and the child is started kill-on-drop,
so no path leaves it running).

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

Options (see `kweb-bridge --help`): `--host`, `--port`, `--mcp-port`, `--allow-public`,
`--cors-origin <origin>` (repeatable),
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

## Left out on purpose

- **TLS.** rustls needs a crypto backend (ring or aws-lc) that is built from C for the target,
  which the static musl build from Windows cannot do with `rust-lld` alone, and it would roughly
  double the dependency tree. A TLS-terminating proxy in front (above) does the job.
- **Fetching images by URL**: a server-side request risk (see Images above).
- **Audio, files and PDFs**: the CLI's stream-json input might take document blocks, but nothing
  here needs them yet.
- **Images in tool results**: the result goes to the CLI as the MCP tool's text.
- **Embeddings, audio, image generation, files, fine-tuning, assistants, batches**: the CLI
  cannot do them.
- **Stored state in the Responses API** (`previous_response_id`, conversations, `GET` or
  `DELETE /v1/responses/<id>`, background responses): the bridge keeps nothing of a request or an
  answer once it is sent.
- **The legacy `functions` / `function_call` fields and `function` role**: replaced by tools in
  every current client.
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
`tests/data/probe-out.jsonl` is a recorded CLI stream (paths removed) used
by the stream parser's unit test. The key-file permission and SIGTERM tests run on Unix only;
`cargo clippy -p kweb-bridge --target x86_64-unknown-linux-musl --all-targets` checks that they
build.
