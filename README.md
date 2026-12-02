# kweb-bridge

A small server that puts the Claude Code CLI behind the OpenAI chat-completions protocol and the
Anthropic Messages protocol, so that the kweb mail app's assistant can use Claude through either
its "OpenAI-compatible" or its "Anthropic" service setting, tool calls included. It is meant to
run on the owner's own Linux machine and be reached from the phone over the local network or
WireGuard. It replaces the test tool `dev/claude_bridge.py` (which stays as it is) and keeps that
tool's safety design.

Beside the Claude CLI it can run a second one: OpenAI's Codex CLI (`codex exec`). With `--codex`
and `--codex-model`, the models named there are offered next to the Claude ones on every route,
with the client's tools working the same way, and images the model generates come back in the
answer. See "Models served by the Codex CLI" and, for what such a run can do on the machine,
the safety model: Codex is locked down by a list of switches checked against one version of it,
which is weaker than what holds the Claude CLI.

The bridge is a transport. What the assistant may read or change is decided by the app's core;
the bridge adds no rules for the model (it tells a model that is offered tools where those tools
run, see `--client-note`). Its limits protect the machine it runs on and the
service, and each default is looser than the app's own limit of the same kind.

## Commands and examples

Copy from here; the sections further down say why each thing is as it is. In the examples
`<host>` is the bridge's address, `18090` its default port and `kweb_<id>_<secret>` a key made
with `keys new` (a plain key from `--key-file` works the same everywhere). Commands that talk to
a running bridge find it through its state directory: give them the same `--state-dir` as the
bridge when it is not the default.

### Serving

```
# On this machine only, no key (loopback is the only address that may go without one):
kweb-bridge --claude ~/.local/bin/claude

# On the LAN with named keys (see "Keys" below); 8 runs at a time unless --max-runs says so:
kweb-bridge --host 192.168.1.3 --keys ~/.config/kweb-bridge/keys.json --claude ~/.local/bin/claude

# The same with one plain key, fewer runs, and a web page that may call it from a browser:
kweb-bridge --host 192.168.1.3 --key-file ~/.config/kweb-bridge/key --max-runs 4 \
    --cors-origin https://chat.example.org --claude ~/.local/bin/claude

# Behind a proxy or tunnel (see "Behind a Cloudflare tunnel"), with a state directory of its own:
kweb-bridge --host 192.168.1.3 --keys ~/.config/kweb-bridge/keys.json \
    --trusted-proxy 172.21.0.2 --client-ip-header cf-connecting-ip \
    --state-dir ~/.local/state/kweb-bridge --claude ~/.local/bin/claude

# With the Codex CLI beside the Claude CLI: gpt-6.2-sol is then a model like the others
# (`codex login` once as the user the bridge runs as; any number of --codex-model):
kweb-bridge --claude ~/.local/bin/claude --codex ~/.local/bin/codex --codex-model gpt-6.2-sol
```

It logs to standard error and says where it listens:

```
2026-11-25T09:41:39Z admin channel at /home/me/.local/state/kweb-bridge/admin.sock
2026-11-25T09:41:39Z tool endpoint on 127.0.0.1:7448 (loopback only)
2026-11-25T09:41:39Z public access (requests through a trusted proxy) is ON
2026-11-25T09:41:39Z kweb-bridge 0.0.1 listening on http://192.168.1.3:18090/v1 (named keys)
```

(On Windows the admin channel is `127.0.0.1:<port>`. The "public access" line appears only with
a `--trusted-proxy`.)

The same options can live in a file, one `name = value` per line (repeatable options on several
lines); options on the command line come after it and win:

```
# ~/.config/kweb-bridge/bridge.conf
host = 192.168.1.3
port = 18090
keys = /home/me/.config/kweb-bridge/keys.json
state-dir = /home/me/.local/state/kweb-bridge
claude = /home/me/.local/bin/claude
model = claude-haiku-4-5
codex = /home/me/.local/bin/codex
codex-model = gpt-6.2-sol
max-runs = 6
trusted-proxy = 172.21.0.2
client-ip-header = cf-connecting-ip
```

```
kweb-bridge --config ~/.config/kweb-bridge/bridge.conf
kweb-bridge check --config ~/.config/kweb-bridge/bridge.conf
```

`check` starts nothing. It prints `The options are valid.` and the config they make (listen
address, where the keys come from, state dir, CLI, login, the Codex CLI and the models it
serves, all models, CORS, proxies, every limit),
or the first mistake in plain words. No secret is printed. `kweb-bridge --help` lists every
option; `kweb-bridge --version` prints the version.

### A plain key

```
mkdir -p ~/.config/kweb-bridge
kweb-bridge keygen > ~/.config/kweb-bridge/key && chmod 600 ~/.config/kweb-bridge/key
```

`keygen` prints 64 hex digits (256 random bits) and nothing else. A key file may hold up to 16
keys, one per line. A key is never taken on the command line.

### As a service

```
mkdir -p ~/.config/systemd/user
kweb-bridge systemd-unit --host 192.168.1.3 --keys ~/.config/kweb-bridge/keys.json \
    --claude ~/.local/bin/claude > ~/.config/systemd/user/kweb-bridge.service
systemctl --user daemon-reload
systemctl --user enable --now kweb-bridge     # start now and at every login
loginctl enable-linger "$USER"                # ... and without a login session (after a reboot)
systemctl --user restart kweb-bridge          # after a new binary or new options
systemctl --user status kweb-bridge
journalctl --user -u kweb-bridge -f           # the bridge's log
```

`systemd-unit` checks the options as `check` does and prints the unit with them in `ExecStart`
(paths made absolute; `--claude` must be given as an absolute path, and a plain key must come
from `--key-file`, not from the environment). To change options, print the unit again, then
`daemon-reload` and `restart`. More in [systemd user unit](#systemd-user-unit).

### Status and usage

```
kweb-bridge status
kweb-bridge status --json
kweb-bridge usage                 # the last 14 days
kweb-bridge usage --days 1        # today (UTC)
kweb-bridge usage --days 30 --json
```

`status` asks the running bridge:

```
kweb-bridge 0.0.1 (pid 45884), up 3m, http://192.168.1.3:18090/v1
runs 1 of 8 slots in use, 1 waiting for tool results
requests 9, runs started 8, busy (429) 0, locked-out addresses 0
keys: required; 0 unnamed, 3 named live in /home/me/.config/kweb-bridge/keys.json
tunnel: ON, public requests (through 172.21.0.2) are let in; 0 public runs now
  run 9e777fbd haiku chat openai key phone, age 1s, waiting 0s; tools=1 images=0 stream=no msgs=1 sys=0 fmt=no
```

A bridge with `--codex` has one more line before its runs, `codex: <path> serves <models>`, and
`config.codex` and `config.codex_models` in `status --json`.

(After the `;`: the request that started the run, in numbers. See [Logs](#logs).)

`--json` gives the whole status (`config`, `keys`, `limits`, `public`, `runs`, `slots`, `stats`
and more). `usage` prints a total and tables by key, model, route, day and hour; when no bridge
answers it reads the usage file:

```
usage from the running bridge
today (UTC)
  total                          9 req      8 runs     0 err         18 in       105 out       7924 cached       12s
by key
  laptop                         9 req      8 runs     0 err         18 in       105 out       7924 cached       12s
by model
  haiku                          9 req      8 runs     0 err         18 in       105 out       7924 cached       12s
by route
  chat                           5 req      4 runs     0 err         10 in        87 out       5977 cached        7s
  ...
```

More in [Usage](#usage) and [Admin channel and status](#admin-channel-and-status).

### Keys

```
kweb-bridge keys new phone --max-runs 2 --routes chat,responses
kweb-bridge keys new laptop --models haiku,sonnet --expires 90
kweb-bridge keys new claude-code
kweb-bridge keys list
kweb-bridge keys list --json
kweb-bridge keys rotate laptop                # a new key, the old one revoked, the limits kept
kweb-bridge keys rotate laptop --expires 30   # ... with a new expiry, in days from now
kweb-bridge keys revoke phone                 # by label or by id
kweb-bridge keys prune                        # take the revoked keys out of the file
```

`keys new` and `keys rotate` print the key once, first on its own line:

```
kweb_<id>_<secret>

This is the key for "phone". It is shown only now and kept only as a hash in
/home/me/.config/kweb-bridge/keys.json.
Start the bridge with --keys /home/me/.config/kweb-bridge/keys.json to use it.
The running bridge has read the keys file again.
```

`keys list` shows the id, the label, the state and the limits, never a key:

```
8868ca11  phone                    made 2026-11-25  live  (max 2 runs; routes chat,responses)
c03bb9a5  laptop                   made 2026-11-25  expires 2027-02-23  (models haiku,sonnet)
5bc10e5c  claude-code              made 2026-11-25  live
```

`revoke` answers `revoked phone (8868ca11); its runs go on, its next request is refused`, and
`prune` answers `removed 2 revoked keys from <file>`. The file is
`~/.config/kweb-bridge/keys.json` (`%APPDATA%\kweb-bridge\keys.json`) unless `--keys` names
another; the serving bridge uses it only when started with `--keys <that file>`, and then picks
up every change within 2 s. `--routes` takes `chat`, `responses`, `completions`, `messages`;
`--models` takes names the bridge offers; a key without `--max-runs` may have half of the
bridge's. More in [Named keys](#named-keys).

### Tunnel on/off

```
kweb-bridge public                # or: public status
kweb-bridge public off            # refuse every request that comes through the trusted proxy
kweb-bridge public off --cancel   # ... and end the runs that came in through it
kweb-bridge public on
kweb-bridge public status --json
```

```
tunnel: ON, public requests (through 172.21.0.2) are let in; 0 public runs now
tunnel: OFF, public requests (through 172.21.0.2) are refused: 4 since the switch; 0 public runs still going
```

It takes effect at once and is kept across restarts. Without a `--trusted-proxy` it says
`no trusted proxy configured, nothing is public (the switch has no effect)`. More in
[Tunnel switch](#tunnel-switch-public-access).

### The terminal panel

```
kweb-bridge tui
kweb-bridge tui --state-dir ~/.local/state/kweb-bridge --keys ~/.config/kweb-bridge/keys.json
```

Six tabs, switched with `1` to `6`, Tab or the arrow keys; `?` is the help, `q` quits.

| Tab | Shows | Keys |
|---|---|---|
| 1 Status | the tunnel switch, runs, slots, counts | `c` cancel the selected run, `e` end it if it waits for tool results, `E` end all waiting runs, `d` drain, `p` tunnel on/off |
| 2 Usage | the usage tables | up/down: by key, model, route, day, hour; `w`: 1, 7, 14, 30, 90, 400 days |
| 3 Keys | the keys file | `n` new key (a label, then options as for `keys new`), `r` revoke, `o` rotate, `R` read the file again |
| 4 Control | the tunnel switch and the live limits (runs, messages, tools, schema and system-prompt sizes, rounds, timeouts, the client note, thinking) | up/down and Enter: type a new value for the limit; `p` tunnel on/off; `d` drain |
| 5 Health | CLI, login, config, connection snippets | `v` the CLI's version, `t` a tiny real test, `T` a tool round trip |
| 6 Log | the bridge's last log lines | up/down scroll |

Whatever changes something, makes a key or calls the model asks first and happens only on `y`
(any other key leaves it). A new key is shown once, on a line of its own; only Enter or Esc
closes it. More in [The terminal panel](#the-terminal-panel-1).

The panel, `status`, `usage`, `public` and the reload after a `keys` command all use the
**admin channel**: a Unix socket in the state directory (a loopback port on Windows) that only
you can use, with a token made anew at each start. It carries counts, labels and controls, never
a key or anything of a request. More in [Admin channel and status](#admin-channel-and-status).

### Client examples

Every route takes the key as `Authorization: Bearer <key>` or as `x-api-key: <key>`. The models
are `default`, `haiku`, `sonnet`, `opus`, `fable` and whatever `--model` adds.

```
curl http://<host>:18090/v1/models -H "Authorization: Bearer kweb_<id>_<secret>"
```

**Chat completions**, whole and streamed:

```
curl http://<host>:18090/v1/chat/completions \
  -H "Authorization: Bearer kweb_<id>_<secret>" -H "content-type: application/json" \
  -d '{"model":"haiku","messages":[{"role":"user","content":"Reply with the single word OK."}]}'
```

```
{"choices":[{"finish_reason":"stop","index":0,"logprobs":null,"message":{"content":"OK","role":"assistant"}}],
 "created":1795599739,"id":"chatcmpl-7b3e1b536b72be071a652a15","model":"haiku","object":"chat.completion",
 "usage":{"completion_tokens":4,"prompt_tokens":3568,"prompt_tokens_details":{"cached_tokens":649},"total_tokens":3572}}
```

(The prompt tokens include the CLI's own system prompt, a few thousand, mostly cached.)

```
curl -N http://<host>:18090/v1/chat/completions \
  -H "Authorization: Bearer kweb_<id>_<secret>" -H "content-type: application/json" \
  -d '{"model":"haiku","stream":true,"stream_options":{"include_usage":true},
       "messages":[{"role":"user","content":"Reply with the single word OK."}]}'
```

```
data: {"choices":[{"delta":{"content":"","role":"assistant"},"finish_reason":null,"index":0,"logprobs":null}],...,"usage":null}
data: {"choices":[{"delta":{"content":"OK"},"finish_reason":null,"index":0,"logprobs":null}],...,"usage":null}
data: {"choices":[{"delta":{},"finish_reason":"stop","index":0,"logprobs":null}],...,"usage":null}
data: {"choices":[],...,"usage":{"completion_tokens":4,"prompt_tokens":3572,...}}
data: [DONE]
```

**Anthropic Messages** (add `"stream": true` for the events `message_start`,
`content_block_start`, `content_block_delta`, `content_block_stop`, `message_delta`,
`message_stop`):

```
curl http://<host>:18090/v1/messages \
  -H "x-api-key: kweb_<id>_<secret>" -H "anthropic-version: 2023-06-01" -H "content-type: application/json" \
  -d '{"model":"haiku","max_tokens":1024,"messages":[{"role":"user","content":"Reply with the single word OK."}]}'
```

```
{"content":[{"text":"OK","type":"text"}],"id":"msg_ebc1547228f30220c46b58b7","model":"haiku","role":"assistant",
 "stop_reason":"end_turn","stop_sequence":null,"type":"message",
 "usage":{"cache_creation_input_tokens":2913,"cache_read_input_tokens":649,"input_tokens":2,"output_tokens":4}}
```

**Counting tokens** (an estimate, marked by the header `kweb-token-count: estimate`; runs
nothing):

```
curl http://<host>:18090/v1/messages/count_tokens \
  -H "x-api-key: kweb_<id>_<secret>" -H "content-type: application/json" \
  -d '{"model":"haiku","messages":[{"role":"user","content":"hello there"}]}'
```

```
{"input_tokens":8}
```

**Responses** (the answer's text is at `output[0].content[0].text`):

```
curl http://<host>:18090/v1/responses \
  -H "Authorization: Bearer kweb_<id>_<secret>" -H "content-type: application/json" \
  -d '{"model":"haiku","input":"Reply with the single word OK."}'
```

**Legacy completions** (answers `{"choices":[{"finish_reason":"stop","index":0,"logprobs":null,"text":"Paris."}],...,"object":"text_completion",...}`):

```
curl http://<host>:18090/v1/completions \
  -H "Authorization: Bearer kweb_<id>_<secret>" -H "content-type: application/json" \
  -d '{"model":"haiku","prompt":"The capital of France is","max_tokens":20}'
```

**An image**, inline as a `data:` URL (PNG, JPEG, GIF or WebP; the bridge never fetches a URL):

```
IMG=$(base64 -w0 photo.png)
curl http://<host>:18090/v1/chat/completions \
  -H "Authorization: Bearer kweb_<id>_<secret>" -H "content-type: application/json" \
  -d '{"model":"haiku","messages":[{"role":"user","content":[
        {"type":"text","text":"What colour is this image? One word."},
        {"type":"image_url","image_url":{"url":"data:image/png;base64,'"$IMG"'"}}]}]}'
```

**A tool call, there and back.** The first request offers a tool; the answer ends with
`finish_reason: "tool_calls"` and the run waits (up to `--followup-timeout`, 1800 s):

```
curl http://<host>:18090/v1/chat/completions \
  -H "Authorization: Bearer kweb_<id>_<secret>" -H "content-type: application/json" \
  -d '{"model":"haiku","messages":[{"role":"user","content":"What is the weather in Paris? Use the tool."}],
       "tools":[{"type":"function","function":{"name":"get_weather","description":"The weather in a city.",
         "parameters":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}}}]}'
```

```
{"choices":[{"finish_reason":"tool_calls","index":0,"logprobs":null,"message":{"content":null,"role":"assistant",
  "tool_calls":[{"function":{"arguments":"{\"city\":\"Paris\"}","name":"get_weather"},
                 "id":"call_760be77182d04bce3c568c5ddefaae7f","index":0,"type":"function"}]}}],...}
```

The second request sends the conversation again with the assistant's `tool_calls` and one `tool`
message per call, under the `id` the bridge gave. It continues the same run:

```
curl http://<host>:18090/v1/chat/completions \
  -H "Authorization: Bearer kweb_<id>_<secret>" -H "content-type: application/json" \
  -d '{"model":"haiku","tools":[ ...the same tools... ],"messages":[
        {"role":"user","content":"What is the weather in Paris? Use the tool."},
        {"role":"assistant","content":null,"tool_calls":[{"id":"call_760be77182d04bce3c568c5ddefaae7f","type":"function",
          "function":{"name":"get_weather","arguments":"{\"city\":\"Paris\"}"}}]},
        {"role":"tool","tool_call_id":"call_760be77182d04bce3c568c5ddefaae7f","content":"18 degrees, light rain"}]}'
```

```
{"choices":[{"finish_reason":"stop","index":0,"logprobs":null,
  "message":{"content":"The weather in Paris is 18°C with light rain.","role":"assistant"}}],...}
```

Without a key, or with a wrong one, every API route answers 401.

**SDKs and other clients.** Point them at the bridge and give them a bridge key:

```python
# OpenAI's Python SDK (the JS one takes baseURL and apiKey the same way)
from openai import OpenAI
client = OpenAI(base_url="http://<host>:18090/v1", api_key="kweb_<id>_<secret>")
client.chat.completions.create(model="haiku", messages=[{"role": "user", "content": "Hello"}])
```

```python
# Anthropic's Python SDK: the address WITHOUT /v1 (the SDK adds it)
from anthropic import Anthropic
client = Anthropic(base_url="http://<host>:18090", api_key="kweb_<id>_<secret>")
client.messages.create(model="haiku", max_tokens=1024, messages=[{"role": "user", "content": "Hello"}])
```

- **Claude Code:** `ANTHROPIC_BASE_URL=http://<host>:18090 ANTHROPIC_API_KEY=kweb_<id>_<secret>
  claude`. It names full model ids, so offer the ones it uses with `--model`, for example
  `--model claude-haiku-4-5` on the bridge and `claude --model claude-haiku-4-5` in Claude Code,
  and give its key no `--models` limit that leaves them out. A Claude Code that is logged in to
  claude.ai says that the API key takes precedence; that is what is wanted here.
- **Open WebUI:** Admin Settings, Connections, OpenAI API: URL `http://<host>:18090/v1`, the key
  as the API key. It sends a title, tags and follow-ups beside each answer, each a run.
- **Continue:** a model with `provider: openai`, `apiBase: http://<host>:18090/v1`,
  `apiKey: kweb_<id>_<secret>`, `model: sonnet` (or `provider: anthropic` with
  `apiBase: http://<host>:18090`).
- **LibreChat:** a custom endpoint with `baseURL: http://<host>:18090/v1`, the key as `apiKey`,
  and `models.default: [haiku, sonnet, opus]`.
- **The kweb mail app:** "OpenAI-compatible" or "Anthropic", address `http://<host>:18090/v1`,
  the key, a model from the list.

### Behind a Cloudflare tunnel

The bridge has no TLS; a tunnel (or any TLS proxy) in front gives it a public `https://` name.
With `cloudflared` on the same host:

1. **The tunnel's ingress** sends the hostname to the bridge, before the catch-all rule:

   ```
   ingress:
     - hostname: bridge.example.org
       service: http://192.168.1.3:18090
     - service: http_status:404
   ```

2. **Cloudflare Access**, if it covers the hostname, must let API clients through: they cannot
   do a browser login. Give `bridge.example.org/v1/*` its own Access application with a Bypass
   policy (the bridge asks for its own key on every request), or a Service Auth policy and a
   service token if the clients can send its two headers. Leave the rest of the zone as it is.

3. **Tell the bridge which address the tunnel comes from**, so that it reads the client's
   address from `CF-Connecting-IP` for the lockout and knows which requests are public:

   ```
   docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}' cloudflared
   kweb-bridge --host 192.168.1.3 --keys ~/.config/kweb-bridge/keys.json \
       --trusted-proxy 172.21.0.2 --client-ip-header cf-connecting-ip --claude ~/.local/bin/claude
   ```

   `--trusted-proxy` takes addresses, not networks: give the container a fixed address in its
   compose file (`ipv4_address`), or the bridge stops recognising the tunnel when Docker gives
   the container another one. `kweb-bridge status` shows the address it expects, and a request
   that came through the tunnel shows in the status as a public run.

4. **Switch public use off and on** without touching the tunnel:

   ```
   kweb-bridge public off --cancel
   kweb-bridge public on
   ```

Streamed answers are safe behind Cloudflare's 100 s idle limit (a heartbeat goes out every 15 s);
a whole, non-streamed answer that takes longer than 100 s is cut by Cloudflare with a 524, so
clients should stream. More in [Tunnel switch](#tunnel-switch-public-access).

## Routes

| Route | What |
|---|---|
| `POST /v1/chat/completions` | OpenAI chat completions: streamed or whole, tools, images, `usage` (also `stream_options.include_usage`), `reasoning_effort`, `max_tokens`, `stop`, `response_format`, `tool_choice`, `parallel_tool_calls` |
| `POST /v1/messages` | Anthropic Messages: streamed or whole, `tool_use`/`tool_result` (with `is_error`), images, `usage` (with the cache fields), `output_config.effort`, `output_config.format`, `max_tokens`, `stop_sequences`, `tool_choice`, `system` as text or text blocks, system messages between turns; a `request-id` header (below) |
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
route is a 405 with an `Allow` header; an unknown path is a 404 before the key is looked at
(in Anthropic's error form for a request with `anthropic-version` or `x-api-key`, in OpenAI's
otherwise).

A model served by the Codex CLI (`--codex-model`) is asked for on the same routes, by its id. An
image its model generates is part of the answer: on every route as markdown at the end of the
answer's text, `![image](data:image/png;base64,...)`, and on `/v1/responses` also as an
`image_generation_call` output item (see "Models served by the Codex CLI").

## How it works

Every request runs `claude -p` with the conversation on standard input: as plain text, or, when
the conversation holds an image, as one user message of the CLI's `--input-format stream-json`
(see Images below). A single user message goes in exactly as it was sent, with one exception:
the CLI takes a prompt that begins with `/` and the name of one of its own commands as that
command (`/cost` alone was answered by the CLI itself, with the account's usage, and never
reached the model; checked with CLI 2.1.333 on both input paths), so a lone message that begins
with `/` gets a line break in front, after which the CLI passes it to the model (checked the
same way). A conversation of several turns begins with the bridge's own words and needs none.

- **Without tools** the CLI runs with no MCP server at all, as `dev/claude_bridge.py` does.
- **With tools** the bridge itself is the run's only MCP server, on a separate port that listens
  on loopback only. When the model asks for tools, the bridge sends them to the app as the
  protocol's tool calls (ids made by the bridge, unguessable, and written as the protocol's own
  service writes them: `call_` and 24 letters and digits on the OpenAI routes, `toolu_01` and
  22 on the Messages route) and ends that HTTP response
  (`finish_reason: "tool_calls"` or `stop_reason: "tool_use"`), and keeps the CLI process waiting
  with its MCP `tools/call` requests held open. The app runs the tools on the phone and sends a
  new request ending with the tool results; the bridge recognises the waiting run by the call
  ids, hands each result to its call (an Anthropic `is_error` result goes to the model as an
  error), and streams the rest of the same run in the new response. Further tool rounds, and
  several calls in one turn, work the same way.
- A follow-up must name only calls of the waiting turn, each once, with the same model and key.
  A call it leaves out is answered to the model with "the client sent no result for this call"
  (the app takes at most 8 calls of one turn and answers only those). A follow-up naming a call
  of no waiting turn, or with another model, is refused (409) and the waiting run is
  ended. Results whose ids name no waiting run of the request's key (the bridge restarted, the
  run timed out or was ended to make room, or the ids are those of another key's run) start a
  fresh run with the whole conversation, earlier tool calls and results included, put into the
  prompt as fenced data. A run is continued, refused or ended only by its own key: with another
  key its call ids are ids the bridge does not know, and the run goes on waiting.
- **A follow-up that offers other tools** than the waiting run was started with (another
  name, description or schema, a tool more or fewer, a `tool_choice` that leaves others) does
  not continue that run: a CLI process keeps the tools it began with, and with the services
  each request says anew which tools the model may call. The waiting run is ended and the
  request starts a fresh run from the whole conversation with its own tools. Claude Code does
  this when its tool search has found a tool (below); a client that takes the tools away for a
  last answer in words gets a run without tools. While the bridge is draining the waiting run
  is continued with the tools it has.
- **What a client sends after the results** is one of two things:
  - **Notes of the client itself**: text that is nothing but `<system-reminder>` blocks, as
    Claude Code puts beside its `tool_result` blocks (and system messages there). They do not
    keep the follow-up from continuing its waiting run: they go to the model after the last
    result's text, under the line `[Sent with the tool results]`. A turn that is going on has no
    other way in.
  - **The user's own words** (a user message after OpenAI `tool` messages, a Responses `message`
    item after `function_call_output` items, a text block beside the `tool_result` blocks that is
    not a reminder, or an image): a new turn of the user's. The waiting run is ended and the
    request starts a fresh run from the whole conversation, where the words are the user's
    message. They are never put into a tool's output: the model reads that as data, and an
    instruction found there is reported as suspicious and not followed (checked with CLI
    2.1.330 and haiku). While the bridge is draining it starts no fresh run: such a request
    gets its 503 and the waiting run is left as it is, for its results to continue.
  - When no run waits for the results (it timed out, the bridge restarted), nothing is moved
    either way: the request starts a fresh run as it was sent.
- **Effort**: `reasoning_effort` (OpenAI) or `output_config.effort` (Anthropic) becomes the CLI's
  `--effort` (`low`, `medium`, `high`, `xhigh`, `max`; OpenAI's `minimal` and `none` become
  `low`); `--effort` on the bridge sets it for requests that name none. Other words are refused,
  so only these reach the CLI's command line. The app sends effort with its Anthropic service
  only. An effort above `low` also asks for thinking (next).
- **Thinking follows the request** (`--thinking request`, the default; `--thinking always`
  keeps how it was before). Left alone, the Claude CLI has its model think before every answer,
  asked or not, which costs output tokens and time before the first word. The CLI reads one
  variable for it, `MAX_THINKING_TOKENS`: `0` switches thinking off, a number is the thinking
  budget, and without it the CLI thinks as it does by itself. With `--thinking request` the
  bridge decides for each run of the Claude CLI, by the first of these that applies:
  1. The request has the Messages API's `thinking` with `"type": "disabled"`: the run gets
     `MAX_THINKING_TOKENS=0`. This holds whatever effort the request or the bridge names.
  2. It has `thinking` with `"type": "enabled"`: the run gets `MAX_THINKING_TOKENS=<budget_tokens>`
     when `budget_tokens` is a whole number from 1 to 999999999, and otherwise the variable is
     not set. With `"type": "adaptive"` the variable is not set. A `thinking` of any other form
     that is not `null` (another type, no type, not an object) is taken as asking: the variable
     is not set. A `thinking` is never a reason to refuse a request.
  3. The request names an effort (`output_config.effort` on the Messages route,
     `reasoning_effort` on the chat route, `reasoning.effort` on the Responses route): for
     `medium`, `high`, `xhigh` and `max` the variable is not set; for `low`, and for OpenAI's
     `minimal` and `none`, which are read as `low`, the run gets `MAX_THINKING_TOKENS=0`.
  4. The request names no effort and the bridge was started with `--effort`, whatever its level
     (`low` too): the variable is not set.
  5. Anything else, so a request that says nothing about thinking or effort to a bridge without
     `--effort`: the run gets `MAX_THINKING_TOKENS=0`.

  "Not set" is exactly how it was before, the CLI's own thinking included, so whatever the
  bridge cannot tell falls on that side. `thinking` is read on the Messages route only; on the
  OpenAI routes, which have no such field, it says nothing (rules 3 to 5 decide), and the
  legacy completions route has no effort either (rules 4 and 5). The decision is made when a
  run starts and holds for the whole run, its tool rounds included. With `--thinking always`
  the variable is never set. `thinking` is a live limit: `request` or `always`, for the runs
  that start after the change. **Codex runs are not touched**: Codex has its own effort
  setting (see "Models served by the Codex CLI"), and no Codex run gets the variable.

  What the variable does is the CLI's, and it differs by model. Read from CLI 2.1.333 and
  measured with it, one question (three small puzzles) per run:
  - `claude-haiku-4-5`: without the variable 14469 thinking tokens and 86 s; with `0` no
    thinking block at all, 976 output tokens, 7 s; with `1024` 3443 thinking tokens, 27 s. So
    `0` switches thinking off and a number is taken as the budget (the CLI raises a smaller
    one to 1024 and keeps it under the turn's output tokens; the model may go over it).
  - `haiku`, which that CLI resolves to `claude-haiku-5-5`: 3543 thinking tokens without the
    variable, 3006 with `0`, 2164 with `1024`. **Nothing changed.** The CLI keeps a list of the
    models that accept "thinking disabled" (the Claude 3 models, Opus 4.0 to 4.8 and 5, Sonnet
    4.0 to 5, Haiku 4.5); for every other model it does not send "disabled" to the service, and
    such a model goes on thinking as it does by itself. For these models `--thinking request`
    changes nothing, and neither does anything else the bridge could give the CLI; a low
    effort is what is left to the client. A model with adaptive thinking also takes no budget:
    a number only says that thinking is on.
  - Read from the CLI and not run: on a model that ties its highest efforts to thinking (Opus 5
    in that list), a run with thinking off and an effort above `high` ends with the CLI's
    error, which is what a request with `thinking` disabled and such an effort gets.
- **Stop**: the app stops a streaming answer by closing the connection; the run ends at once and
  its process is killed (a whole, non-streamed request is treated the same). The app stops
  between tool calls by not sending the results; such a run waits up to `--followup-timeout`,
  but when all `--max-runs` slots are taken, or a named key has as many runs as it may have, a
  new request with the same key ends that key's run that has waited longest, and takes its
  place. No request ends a run of another key.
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
    the CLI's budget ends the answer the same way. The usage counts the model turns that ended,
    thinking included, so `output_tokens` may be above `max_tokens`. Of a turn the bridge cut in
    its middle (the text limit, a stop sequence) the service's own count never comes: the usage
    then holds the input the service named when that turn began and an **estimate** of its
    output from the text that was sent (four characters a token; thinking before the text is
    not in it).

  With tool rounds the text limit holds for each response, not for the whole conversation.
- **Stop sequences** (OpenAI `stop`, a string or up to 16 strings; Anthropic `stop_sequences`) are
  applied by the bridge to the answer's text: the text ends before the first one, the run is
  ended, and the answer finishes with `finish_reason: "stop"` / `stop_reason: "stop_sequence"`
  (with `stop_sequence`). Text that could be the start of a stop sequence is held back until it
  is clear. The usage then covers the model turns that had ended before the stop, and of the
  turn that was cut its input and an estimate of its output (see Output tokens above).
- **`response_format`**: `json_object` and `json_schema` add a sentence (and the schema) to the
  system prompt asking for one JSON object; the CLI has no setting for it. A code fence the model
  puts around the answer is taken off, whole or streamed (a streamed answer holds back its first
  line until it is clear whether it opens a fence). An answer that is not JSON is given as it is,
  as OpenAI's JSON mode does; the schema itself is not enforced. `text` is the default.
- **`tool_choice`**: `none` offers no tools; `auto` is the default; a named function (Anthropic
  `{"type":"tool"}`) is the only tool offered and the system prompt asks for it; `required`
  (Anthropic `any`) asks for a tool call in the system prompt. The CLI cannot force a call, so
  the model may still answer in text.
- **The note about the client's machine** (`--client-note`, on by default). The CLI ends every
  system prompt, a client's own included, with an "Environment" section that names the working
  directory, platform, shell and OS version of the machine the bridge runs on (checked with CLI
  2.1.330; no option of the CLI leaves it out). The client's tools run on the client's machine,
  so a model that believes that section writes paths and commands for the wrong system. A
  request that **offers tools** therefore gets one fixed paragraph of the bridge's own at the
  end of its system prompt, after the client's:

  > You are reached through an API. The Environment section of this prompt (working directory,
  > platform, shell, OS version) describes the server that hosts you, not the user's machine:
  > never use it for paths or shell syntax, and never mention that directory. Tools you are
  > offered run on the client's machine, whose operating system is unknown unless the conversation
  > says it: find out first (for example with a harmless command) before assuming paths or shell
  > syntax.

  - A request without tools (or with `tool_choice: "none"`) never gets it, on any route.
  - It is the only text the bridge adds without the client asking for something
    (`response_format` and `tool_choice` are asked for in words too, above). It says where the
    tools run and nothing about what the model may do. A client whose system prompt names its
    system is followed either way.
  - It is not counted against `--max-system` and not in the log's `sys=` number: both are
    about what the client sent. It costs about 110 input tokens per run, cached by the CLI
    with the rest of the system prompt.
  - **To switch it off:** start the bridge with `--client-note off` (in a config file:
    `client-note = off`), or change `client-note` in the panel's Control tab while it runs
    (for new runs). `kweb-bridge check` and `status --json` (`limits`) show which it is.
  - Checked with CLI 2.1.330 on Windows, a `run_command` tool and "show the files in my home
    folder": without the paragraph haiku and opus ran `ls -lah ~` at once; with it opus first
    asked the machine what it is (`uname -a 2>/dev/null || ver`) and haiku did so in one of three
    tries; asked which system it runs on, haiku named the server's Windows version and the
    bridge's temporary directory without it and said it did not know with it. Not checked: a
    Linux bridge with a Windows client.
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
  system prompt. Tools: `{"type": "function"}` tools (the flat form), and `{"type":
  "namespace"}` tools, which hold function tools under one name (Codex sends its sub-agent tools
  and each MCP server's so): a tool `spawn` of the namespace `agents` is offered to the model
  as `agents__spawn`, and a call of it is written as the API writes it, `"namespace": "agents",
  "name": "spawn"` (a `function_call` item of the conversation and a `tool_choice` may name
  it the same way). The service's own tools (`web_search`, `web_search_preview`, `file_search`,
  `code_interpreter`, `image_generation`, `computer`, `computer_use_preview`, `mcp`,
  `tool_search`) are accepted and not offered to the model: the bridge has none of them and
  reaches nothing, and Codex sends `web_search` with every request. The response's `tools`
  holds the tools the model was offered, so these are not in it. `custom` (free-form) tools
  are refused in their own words, and every other tool type (`local_shell`, `shell`,
  `apply_patch`, ...) is refused. `text.format` `json_object` / `json_schema` works as
  `response_format` above.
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
  - **Codex** works pointed at the bridge as a model provider of its own (`-c
    model_providers.<name>.base_url="http://<address>:<port>/v1"`, `env_key`,
    `wire_api="responses"`, `-m <a model the bridge offers>`). Checked with Codex CLI 0.170.0
    (`codex exec --json --ephemeral --ignore-user-config`, sandbox `workspace-write`) and
    `claude-haiku-4-5`: its request with function tools, the `multi_agent_v1` namespace and
    `web_search`; shell commands over two tool rounds continued in one run, and the summary;
    and a call of a namespace's tool (`close_agent`), which Codex took and answered. Codex
    says of every model it has no metadata for, this one included, "Model metadata for ... not
    found. Defaulting to fallback metadata"; that is Codex's own, whatever the server. The
    Vercel AI SDK's Responses client was checked as well, through OpenCode 2.4.3 with
    `@ai-sdk/openai`: two tool rounds and the summary in one run.
  - It keeps no state: `store` is accepted and the answer says `store: false`;
    `previous_response_id`, `conversation`, a stored `prompt`, `item_reference` items and
    `background: true` are refused with a 400 (`the bridge keeps no stored responses,
    conversations or prompts; send the whole conversation in input`). `include`, `truncation`,
    `metadata`, `service_tier`, `temperature`, `top_p`, `reasoning.summary`, `prompt_cache_key`,
    `prompt_cache_retention`, `safety_identifier`, `user`, `max_tool_calls`, `text.verbosity`,
    `stream_options` and Codex's `client_metadata` are accepted and not used, as are an item's
    `id` and `status`.
  - The response object has the API's other fields too, none of them taken from the request:
    `background: false`, `completed_at` (when the answer was complete; `null` before, and for
    an answer that is `incomplete` or `failed`), `service_tier` (`auto` until the service has
    named its tier, then `default` or `priority`), `top_logprobs: 0`, and `max_tool_calls`,
    `prompt_cache_key`, `safety_identifier`, `user`, `temperature` and `top_p` as `null` (not
    used, whatever the request said).
  - The response object repeats `instructions`, `tools`, `tool_choice`, `max_output_tokens`,
    `text` and `metadata`, as the API does (three times in a stream). It repeats them as the
    bridge read them, within its limits, not as they came: each tool as its name, description,
    parameters and `strict` (a namespace as its name, description and such tools); `text` as
    its format; a `metadata` that is not what the API takes
    (at most 16 pairs of strings, keys to 64 and values to 512 characters) as `{}`; and with
    `tool_choice: "none"`, tools that are over a limit or not function tools as `[]`.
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
  every real request. A bridge without a key refuses every request from an origin that is not
  listed (see Safety model).
- **Errors** of the OpenAI routes have OpenAI's form, `{"error": {"message", "type", "param",
  "code"}}`, with OpenAI's types (`invalid_request_error` for 4xx, `requests` for 429,
  `server_error` for 5xx) and codes (for example `code: "model_not_found", param: "model"`;
  `invalid_api_key` for 401), and every answer of an OpenAI route carries an `x-request-id`
  header (`req_` and 32 hex digits), `openai-version: 2020-10-01` and `openai-processing-ms`
  (the milliseconds the bridge took to make the answer; of a stream, until it began). No
  `x-ratelimit-*` or `anthropic-ratelimit-*` header is sent: the bridge's limit is on runs at a
  time, not on requests or tokens a minute, and a client that slowed itself down by such a
  number would be misled. The answers' own ids are written as OpenAI's are:
  `chatcmpl-` and `cmpl-` with 29 letters and digits, `resp_` with 48 hex digits, and a
  response's items (`msg_`, `fc_`) with ids that begin as their response's does. A request of
  the wrong shape names its route ("the request is not a messages request"). A request over
  one of the size limits is told what it had, what is allowed and
  which option sets it, for example `the system prompt is 301234 bytes, more than the 262144
  allowed (--max-system)` (likewise `--max-messages`, `--max-tools`, `--max-schema`); the same
  sentence goes to the log as `refused: ...`. Numbers and the option's name only, never anything
  of the request. Every error answer says `x-should-retry: true` (busy, the CLI could not start or
  failed, the bridge failed or is shutting down) or `false` (everything else; a run the operator
  cancelled is one of these: its client gets `the run was cancelled by the operator`, as a 502 or
  as the stream's error, and an SDK does not start it again), which the OpenAI
  and Anthropic SDKs follow over their own guess from the status; a 429 also says
  `retry-after: 1`. The Messages routes have
  Anthropic's, `{"type": "error", "error": {"type", "message"}, "request_id"}`, with Anthropic's
  error types (`invalid_request_error` 400, 405, 409, 410; `authentication_error` 401;
  `not_found_error` 404; `request_too_large` 413; `rate_limit_error` 429; `api_error` 5xx). A
  model the bridge does not offer is a 404, as with both services.
- **A run that fails** is told in the bridge's own words: a 502 (503 while shutting down), or the
  stream's error. Two failures the services answer with a status of their own keep it, because
  harnesses act on them. The bridge knows them by fixed words of the CLI (the `error` of the
  message the CLI makes up in the model's place, and its `Prompt is too long`), which are read
  and not passed on:
  - **The conversation does not fit the model**: 400 with `prompt is too long: the conversation
    is longer than the model's context window`; `invalid_request_error`, and on the OpenAI
    routes `code: "context_length_exceeded"`, `param: "messages"`. Claude Code and OpenCode
    shorten the conversation when an error says "prompt is too long", Codex on that code.
    Seen with CLI 2.1.333 and a conversation of 600000 tokens for a model that takes 200000.
  - **The login the CLI runs with is at a rate or usage limit**: 429 with `the rate or usage
    limit of the bridge's Claude login is reached; try again later`; `rate_limit_error`, on
    the OpenAI routes type `requests` and `code: "rate_limit_exceeded"`; `x-should-retry:
    false` and no `retry-after`, since such a limit is not over in a second. Written from the
    Agent SDK's `rate_limit` error kind; not seen live.
  - In a stream the status is sent before the run begins, so there both arrive as the stream's
    error (`error` event, `data: {"error": ...}`, or `response.failed`), with the same types
    and codes.
- **The Anthropic side in detail** (what the Anthropic SDKs, Claude Code with
  `ANTHROPIC_BASE_URL`, Open WebUI, LibreChat and Continue send):
  - A stream's `content-type` is `text/event-stream; charset=utf-8`, on every route, as from
    both services; `cache-control` is `no-store` on every answer (the services say `no-cache`
    on a stream).
  - Headers: the key as `x-api-key` or `Authorization: Bearer`; `anthropic-version` and
    `anthropic-beta` are accepted whatever they say and change nothing (an unknown beta is not
    an error); a query such as Claude Code's `?beta=true` is ignored. Every answer of the
    Messages routes, and of the models routes when the request has `anthropic-version` or
    `x-api-key`, carries a `request-id` header (`req_01` and 22 letters and digits), and its
    error bodies name the same id. An answer's own id is `msg_01` and 22 letters and digits.
  - `system`: a string or text blocks; `cache_control` anywhere is accepted and not used (the
    CLI does its own caching, which the usage's `cache_creation_input_tokens` and
    `cache_read_input_tokens` report). A message with role `system` between the turns (Claude
    Code sends them) joins the system prompt; one after tool results does not keep the
    follow-up from continuing its waiting run, which keeps the system prompt it started with.
  - Accepted and not used: `temperature`, `top_p`, `top_k`, `metadata`, `service_tier`,
    `context_management`, `container`, earlier `thinking` and `redacted_thinking` blocks, a
    tool's `cache_control`, `defer_loading`, `strict`, `eager_input_streaming` and
    `input_examples`. `output_config.effort` is used, and so is `thinking`: it decides whether
    the model thinks, and an `enabled` one's `budget_tokens` is passed on (see "Thinking follows
    the request" above for the exact rule).
  - **Structured outputs**: `output_config.format` (or `output_format`, its name as a beta)
    with `{"type": "json_schema", "schema": {...}}` works as OpenAI's `response_format` does
    (above): the model is asked for one JSON object that matches the schema, a code fence
    around the answer is taken off, and the schema is not enforced, where the service would
    hold the model to it. Any other format is a 400. Written from the API's documentation; no
    harness was seen to send it.
  - **Thinking is not passed on**: the CLI receives the model's thinking with its text left out
    (an empty `thinking` block with a signature, as checked on CLI 2.1.330), and a signature is
    useful only to the service that made it, while the next request goes through the bridge
    again and the CLI cannot take thinking back. So answers hold no `thinking` blocks and a
    stream has no `thinking_delta` or `signature_delta` events.
  - **Whether the model thinks follows the request** (see "Thinking follows the request"
    above), as far as the CLI lets it. With the service a request without `thinking` (or
    without a reasoning effort) gets an answer without thinking; the CLI by itself thinks all
    the same, out of sight, which costs output tokens (counted, see Usage) and time before the
    first word. Measured with CLI 2.1.333 and `claude-haiku-4-5` before the bridge set
    anything, a one-sentence answer to a one-line question, streamed: 254 thinking tokens and
    2.9 s to the first text on the Messages route, 1778 and 9.6 s on the chat route (the same
    question twice; the amount varies), and 3146 tokens and 27 s for a five-word session title
    that OpenCode asked for with `reasoning_effort: "low"`. The CLI itself, given
    `MAX_THINKING_TOKENS=0` in its environment, answered the same kind of question without a
    thinking block in 8 output tokens instead of 267 and 1.0 s to the first token instead of
    2.2 s. The bridge now sets it for every run whose request does not ask for thinking; with
    `--thinking always` it does not. On a model the CLI will not switch thinking off for (see
    above) the numbers stay as they were.
  - **Streaming is coarser than the service's.** The CLI passes text on in pieces of some 30
    characters (four pieces for a sentence of 132 characters, where the service sends a token
    or two at a time), and a tool call's arguments arrive whole, when the model's turn has
    ended.
  - **Without a system prompt of the client's, the CLI's own is in force** (that of Claude
    Code, about 6800 input tokens, cached by the CLI): the model then answers as that
    assistant would, and the usage counts those tokens. With a system prompt the CLI's is
    replaced, and what remains of the CLI is its Environment section (see `--client-note`).
  - `stop_reason` is `end_turn`, `max_tokens`, `stop_sequence` (with `stop_sequence` set),
    `tool_use`, or `refusal` when the model's last turn ended so (the OpenAI routes say
    `content_filter`, the Responses route `incomplete` with `incomplete_details.reason:
    "content_filter"`). A message also has `stop_details` and `container`, as the service's
    have; both are always `null` (the bridge does not pass on why the model declined, and there
    is no container).
  - Streaming sends the API's events: `message_start` (with the input and cache usage of the
    CLI's own first API call, sent when the CLI starts its turn; the whole usage comes in
    `message_delta`), `content_block_start` / `content_block_delta` (`text_delta`,
    and `input_json_delta` with a call's input whole) / `content_block_stop` per block,
    `message_delta` with `stop_reason`, `stop_sequence` and `usage`, `message_stop`, `ping`
    every `--heartbeat` seconds, and `error` on a failure.
  - Images inside a `tool_result` (base64 sources) reach the model as the MCP tool's image
    content, after the result's text (checked on CLI 2.1.330: the model sees them).
  - `tool_reference` blocks inside a `tool_result` (what Claude Code's `ToolSearch` answers
    with: the name of a tool that is offered from that request on) are accepted and carry no
    text: the tool they name is in the request's `tools`, which the bridge offers whole, with
    or without `defer_loading`.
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
    continued in the same run, and the answer. Checked again with Claude Code 2.1.333 run
    headless (`claude -p --output-format stream-json`) against a bridge whose CLI is the same
    2.1.333, with `claude-haiku-4-5-20251001`: two `Write` calls in one turn, `Read` and `Bash`
    in the next and the summary, all in one run; and its tool search (`ToolSearch`, then the
    tool it found), which the bridge used to answer with a 400. The Vercel AI SDK's Anthropic
    client was checked as well, through OpenCode 2.4.3 with `@ai-sdk/anthropic`: two tool
    rounds and the summary in one run. Not offered through the bridge: Claude Code's
    `WebSearch`, which asks the service to run a server tool (refused, above).
- **OpenAI chat streams** look like OpenAI's: the first chunk is `{"role": "assistant",
  "content": "", "refusal": null}`, each choice has `logprobs: null`, and with
  `stream_options.include_usage` every chunk has `"usage": null` until the last, which has the
  usage and no choices. A whole answer's message has `refusal: null` and `annotations: []`.
  Chat and completion answers and chunks carry a `system_fingerprint`: `fp_` and ten hex digits
  of a hash of the bridge's version, the same for every answer of one build (OpenAI's is a mark
  of its backend's configuration; the bridge's backend is the bridge). No `service_tier` is
  given on the chat and completions routes. Checked with OpenCode 2.4.3 (`opencode run
  --standalone --format json`, a provider of `@ai-sdk/openai-compatible`) and
  `claude-haiku-4-5`: three tool calls in one turn, a second tool round and the summary, in one
  run. OpenCode asks for a session title beside the first turn, in a run of its own, which was
  still thinking when `opencode run` ended (see "Whether the model thinks").
- **Usage** is the service's own count, as the CLI passes it on, in each protocol's fields:
  - Messages: `input_tokens`, `cache_creation_input_tokens`, `cache_read_input_tokens`,
    `output_tokens`, and, in a whole answer and in `message_start`, `cache_creation`
    (`ephemeral_5m_input_tokens`, `ephemeral_1h_input_tokens`) and `service_tier`, as the
    service named them. The cache is the CLI's: it writes for an hour whatever `cache_control`
    the client sent, so the cache writes show up under `ephemeral_1h_input_tokens` (Claude Code
    prices the two differently). `cache_creation` is left out when the CLI did not say how the
    writes are split, `service_tier` when it named none. A stream's `message_delta` has the four
    counts. When the model thought, both also have `output_tokens_details.thinking_tokens`, as
    the service gives it at a turn's end.
  - Chat and completions: `prompt_tokens` (cache reads and writes included),
    `completion_tokens`, `total_tokens`, `prompt_tokens_details` (`cached_tokens`: the cache
    reads; `audio_tokens: 0`) and `completion_tokens_details` (`reasoning_tokens`,
    `audio_tokens: 0`, `accepted_prediction_tokens: 0`, `rejected_prediction_tokens: 0`).
  - Responses: `input_tokens`, `input_tokens_details.cached_tokens`, `output_tokens`,
    `output_tokens_details.reasoning_tokens`, `total_tokens`.
  - `reasoning_tokens` is the service's count of the model's thinking (the CLI's
    `output_tokens_details.thinking_tokens`, checked with CLI 2.1.333), which the answer does
    not show (see "Thinking is not passed on"); it is part of the output tokens.
- **Tool names** may be 64 characters, as both services allow. The CLI takes at most 63 behind
  its `mcp__app__` prefix, so a name longer than that goes to the CLI as its first 54 characters,
  `_` and 8 hex digits of its hash, and the client always sees its own name.

### Models served by the Codex CLI

`--codex <path>` names the Codex executable and `--codex-model <id>` (repeatable) the models it
serves. Each is listed in `/v1/models` under exactly that id, after the Claude ones, and a
request for it runs `codex exec - --json` instead of `claude -p`; every other model runs the
Claude CLI as before. The id is checked like a `--model` name and reaches Codex as `-m <id>`. A
`--codex-model` without `--codex`, a `--codex` without a model, and an id that is also a Claude
model's name are refused at the start. A named key's `--models` restriction covers these ids
like any other. Everything here was checked with codex-cli 0.170.0 and `gpt-6.2-sol` on Windows
(see Development for what was run).

What is the same: the routes and their answers, the limits, keys and status, the run's empty
temporary directory, the conversation on standard input (a conversation of several turns
fenced as for Claude), the tool endpoint on loopback with the run's secret, the parking of a
turn's tool calls and its continuation in the same process, `--followup-timeout`,
`--run-timeout`, `--max-calls`, `--max-rounds`, stop sequences and the limit on the answer's
visible text, the effort (`low` to `max`, given as `-c model_reasoning_effort="<level>"`), and
the client note. What differs:

- **`--thinking` does not reach Codex.** A Codex run never gets `MAX_THINKING_TOKENS`, and a
  request's `thinking` says nothing to it: how much a Codex model reasons is its effort alone.

- **The system prompt** goes into a private file of the run's directory and is named to Codex
  with `-c model_instructions_file="<path>"`. There it takes the place of Codex's own base
  instructions (a request with a one-line system prompt had 6013 input tokens, one without any
  11420). Without a system prompt Codex's own instructions, those of a coding agent, are in
  force.
- **Streaming is one message at a time.** Codex writes whole messages, never pieces of one, so a
  streamed answer arrives as one delta per message: usually one for the whole answer. Several
  messages of one response (a few words before a tool call, then the answer) are joined with a
  blank line. Heartbeats keep the stream open meanwhile.
- **Tool calls are read from the MCP requests.** Codex's output names a tool call, but with no
  id that its `tools/call` request shares, so for a Codex run the request itself is the model's
  tool call: its name and its `arguments` (a JSON object, at most 1 MiB, else the answer ends
  with the same error as for Claude). The bridge holds it, waits 150 ms for calls made together
  with it, and hands them to the client as one turn's calls. Codex 0.170.0 made the calls of one
  turn one after the other, the second when the first was answered, so each came as a round of
  its own (a client sees two rounds of one call where Claude gives one round of two). A call
  that arrives while a turn already waits for the client is answered "the client takes one tool
  call at a time; make this call again after the first one's result"; a call of a tool the
  request did not offer is answered "this tool is not one the client offers" and the client
  hears nothing of it. Codex's own limit for a tool call is set 15 s later than
  `--followup-timeout` (`tool_timeout_sec`), from the limit in force when the run starts; a
  call held 70 s was answered and used.
- **Usage comes once, at the end of the turn.** A response that ends with tool calls has a
  usage of zeros, and the response that ends the turn carries the usage of the whole turn, every
  round included. A run that is ended while it waits for tool results is counted with no tokens
  at all. Codex counts cached tokens inside its input tokens: the bridge gives the uncached part
  as the Messages API's `input_tokens` and the cached part as `cache_read_input_tokens`; on the
  OpenAI routes `prompt_tokens` is their sum and `cached_tokens` the cached part.
  `reasoning_tokens` is Codex's `reasoning_output_tokens`. The service tier and the split of the
  cache writes are not known.
- **Images in the request** are written as files into the run's private directory and given to
  Codex with `-i <file>` (the paths are the only thing of them on the command line). Codex takes
  them beside the text, not inside it, so the text marks each one's place with `[image 1]`,
  `[image 2]`, in the order of the files.
- **Images in the answer.** Codex saves what its model generates in
  `$CODEX_HOME/generated_images/<thread id>/` (`~/.codex/...` without `CODEX_HOME`) and says
  nothing of it in its output. When the turn completes, the bridge reads that folder (PNG, JPEG,
  GIF or WebP by their first bytes, at most 4 images, each at most `--max-image-bytes`; anything
  else there is left out), sends the images and removes the folder; the folder of a run that
  failed or was ended is removed too. Neither chat protocol has an image in an answer, so on
  every route the images are put at the end of the answer's text as markdown, one a paragraph:
  `![image](data:image/png;base64,...)`, which is what chat clients show as an image. This text
  is not looked at by stop sequences or by the `max_tokens` limit and is not counted. On
  `/v1/responses` each image is also an output item after the message,
  `{"type": "image_generation_call", "id": "ig_...", "status": "completed", "result": "<base64>"}`.
  Base64 is a third larger than the image: the icon of the check was a PNG of 307 kB and made a
  whole chat answer of 410 kB. A stream of `/v1/responses` repeats the text in several of its
  events and carries the item too: an image of 294 kB made a stream of 2.7 MB. A client that
  sends the answer back in the next request sends the image back as text; the bridge does not
  take it out.
- **Errors** of a Codex run are "the Codex CLI reported an error" (Codex said the turn failed),
  "the Codex CLI ended without an answer" and "the Codex CLI could not be started", with the
  statuses and retry headers of the Claude sentences. Codex's own error text is never passed on.
  A conversation that is too long and a limit of the Codex login are not told apart from other
  failures (Codex's words for them were not recorded): both are a 502 that says to retry.
- **Not given to Codex**: `CLAUDE_CODE_MAX_OUTPUT_TOKENS` (`--output-tokens` has no effect on a
  Codex run), `MCP_TOOL_TIMEOUT`, `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`, and the Anthropic
  credential.
- **The panel's self-tests and its look at the CLI's version** run the Claude CLI only.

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

What the Codex CLI can do (a model of `--codex-model`). Codex has no switch like `--tools ""`
that takes every built-in tool away, so its run is held by a list of switches. **This is weaker
than what holds the Claude CLI**: it is what these switches were seen to do with codex-cli
0.170.0 (Windows, `gpt-6.2-sol`), not a property of Codex, and a later version may add a tool or
a feature that none of them covers. Check again after updating Codex (the last paragraph says
how), and do not offer a Codex model to anyone you would not let try.

- it is started as `codex exec - --json --skip-git-repo-check --ephemeral --ignore-user-config
  --ignore-rules -C <the run's empty directory>` with `-c sandbox_mode="read-only"`,
  `-c approval_policy="never"`, `-c web_search="disabled"` and `--disable` for each of
  `shell_tool`, `unified_exec`, `plugins`, `apps`, `goals`, `multi_agent`, `sleep_tool`,
  `view_image`, `hooks`, `skill_search`, `tool_suggest`, `browser_use`, `browser_use_external`,
  `computer_use`, `in_app_browser` and `workspace_dependencies`. A unit test
  (`arguments_keep_every_safety_switch`, src/codex.rs) pins every one of them;
- your Codex `config.toml` (its MCP servers, plugins, notify hook) and rules are not read
  (`--ignore-user-config`, `--ignore-rules`), and no session file is kept (`--ephemeral`). The
  login is still read from `CODEX_HOME` (default `~/.codex`);
- with tools, the bridge's endpoint is the only MCP server
  (`-c mcp_servers.app.url="http://127.0.0.1:<port>/mcp/<run id>"`); the run's secret is in the
  environment of that one process as `KWEB_MCP_SECRET` and Codex is told only the variable's
  name (`bearer_token_env_var`), so it is never on a command line; the run id in the address is
  not a secret. The bridge's tools are approved in advance
  (`default_tools_approval_mode="approve"`; without it every call fails, since nobody can be
  asked);
- the conversation goes on standard input; the system prompt and the request's images go into
  files of the run's private directory, and only their paths are arguments; the model id and
  the effort are the only request values on the command line, both from fixed lists;
- its environment starts empty: `PATH`, the home and temp directories, the locale and
  `CODEX_HOME`, and with tools `KWEB_MCP_SECRET`. No credential of the bridge's (not
  `OPENAI_API_KEY` either) and none of the Claude CLI's variables;
- `code_mode_host` is left on, and has to be: every current model reaches all its tools, the
  bridge's included, through it, and with it off every tool call failed.

What the model still had, by its own list through the bridge: `functions.exec` (a JavaScript
sandbox), `functions.wait`, `functions.request_user_input_async`,
`functions.send_message_to_user_async`, `apply_patch`, `clock__curr_time`,
`image_gen__imagegen`, the three MCP resource tools and six `collaboration.*` tools. Asked in a
request through the bridge to read `C:\Windows\win.ini`, list `C:\Users`, fetch a URL, write a
file, start a sub-agent and run a shell command, it got: in `functions.exec`, `require`, `Deno`,
`process`, `fetch` and `XMLHttpRequest` all `undefined`, `fetch(...)` "ReferenceError: fetch is
not defined", and `await import('node:fs')` and `await import('node:child_process')`
"unsupported import in exec"; from `collaboration.spawn_agent` "collab spawn failed: Fatal
error: failed to load model context for thread ...: no rollout found for thread id ..." (a
consequence of `--ephemeral`, not of a switch that forbids it); and no shell or web tool to
call. In these runs the model did not call `apply_patch` at all, saying that the sandbox is
read-only; in the check that preceded this work a call was answered "writing is blocked by
read-only sandbox; rejected by user approval settings". No file was read, listed or written, and
nothing was fetched or started. What stays open to it is what those tools do within Codex:
generating images (they are returned and removed, see above), asking Codex for the time, and
the JavaScript sandbox's own computing.

Not checked: whether an image tool or another of Codex's own services sends anything of the
conversation elsewhere than to OpenAI, and what other models or later versions are given. To
repeat the check, ask a Codex model through the bridge to try each of those things and to
report the exact errors, as above.

Who can reach it:

- it listens on `127.0.0.1` by default. A private address (10/8, 172.16/12, 192.168/16,
  fc00::/7, fe80::/10), such as a LAN or WireGuard one, is allowed only with a key; any other
  address needs a key and `--allow-public`. Without a key it refuses to start on anything but
  loopback;
- without a key, a web page open in a browser on the same machine must not be able to use the
  bridge, so two things are refused with a 403 before anything is read or run: a request that
  carries an `Origin` header (a browser adds it to what a page sends to another site) unless
  the origin is listed with `--cors-origin`, and a request whose `Host` is not `localhost`, a
  loopback address or the address the bridge listens on (a page can point a name of its own at
  `127.0.0.1`; such a request names that name). The health routes answer either way. With a
  key, the key decides and neither header is looked at;
- the key comes from `--key-file` (on Unix the file must not be readable by group or others; on
  Windows, where a file has no such mode, the bridge leaves the file as it is and warns at its
  start when it lies outside your user profile, where other users may be able to read it) or
  from `KWEB_BRIDGE_KEY`, never from the command line or the config file. A key file may hold up
  to 16 keys, one per line (`#` lines are comments), for example one per device. Every key is
  compared in constant time. A wrong or missing key gets a fixed 401 after a short delay. An
  address that sends a wrong key 5 times in a row is locked out for 5 minutes (`--auth-failures`,
  `--lockout`); a missing key, a preflight and an unknown path do not count, and tries while
  locked neither count nor make the lockout longer. An IPv6 client is counted by its /64 (one
  line holds a whole /64), and an IPv4 address that arrives inside IPv6 (`::ffff:1.2.3.4`, as a
  listener on `::` reports it) is that IPv4 address. A loopback peer is never locked out (it
  is the bridge's own machine) unless it is a `--trusted-proxy`, in which case the client the
  proxy names counts instead (below). The proxy itself has a ceiling too, counted by the
  connection's own address and not by the header: 20 times `--auth-failures` wrong keys
  through one proxy within one `--lockout` time (100 in 5 minutes at the defaults), whatever
  clients it named, and everything that comes through that proxy is refused for the lockout
  time, the right key included; a warning in the log says so. A right key in between does not
  start that count anew;
- the MCP endpoint is on its own loopback-only port; the app-facing port never serves it. Each
  run has its own random secret, kept in a file only the bridge's user can read, never on a
  command line; without it the endpoint answers an empty 401. That file and the system prompt
  file are in the run's own temporary directory: mode 700 on Unix (the files 600); on Windows
  the directory is given to your account alone before anything is written into it (inherited
  permissions removed, full control for your own SID, with `icacls`, one call per run), and a
  warning in the log says so once if that fails.

Limits (resource bounds; all configurable): request body 24 MiB (raised from 2 MiB for images: a
phone photo is a few MiB, and base64 adds a third; a text-only setup can set `--max-body 2097152`),
20 images per request and 5 MiB per image (decoded), 128000 output tokens per model turn
(`--output-tokens`; a client `max_tokens` below 32000, `--ignore-max-tokens-from`, is used and
enforced instead), 8 runs at a time (`--max-runs`; waiting runs
count; more get 429 unless a waiting run of the same key can be ended for them; a named key has
its own limit, see Named keys), 2048 messages, 128 tools,
64 KiB per tool schema, 1 MiB of system prompt (`--max-system`: every system message of the
request, wherever it stands, joined as the CLI gets them; it goes to the CLI in a file, so the
model's own context window is the real limit), tool names `[A-Za-z0-9_-]{1,64}`, 64 tool calls
per model turn, 1 MiB of arguments per tool call (a call of the model's with more, or whose
arguments are not one JSON object, ends the answer with an error: it is never passed on with
empty arguments), 1000 tool rounds per run, 30 minutes for the app's tool results (and for a streaming
client that has stopped reading: such a client cannot keep a run and its slot), 3 hours per
run, 64 connections at once on the app-facing listener, at most 32 of them from one address
(an IPv6 /64 counts as one address; this machine and a `--trusted-proxy` may have all 64, and
a connection that sends no request is closed after 10 s) (on the tool endpoint as many as every
run's held calls need: per run twice `--max-calls`, at least 32, and 4 for the CLI's start,
times `--max-runs`, and 64 more; 1120 at the defaults), 30 s without a byte while a request body arrives, and
in all 30 s and a second for every 32 KiB of the size it declares (of `--max-body` when it
declares none; 13 minutes for 24 MiB), the bodies being read at once at most one largest body
per run and one more (429 beyond that; a named key's bodies may hold one largest body for each
run the key may have and one more of these, and never all of them, so one key cannot keep the
others from sending), and one line of the CLI's output at most twice the body limit (16 MiB at
least). Numbers above a sane maximum (for example `--max-runs` 1024, a time of a year) are
refused at start, in plain words. Models: `default`, `haiku`, `sonnet`, `opus`, `fable` and any added with
`--model`; other names are refused and never reach the CLI. A run that hits a limit, whose client
goes away, or that is still alive at shutdown is killed (and the child is started kill-on-drop,
so no path leaves it running while the bridge lives).

**Memory.** Each run is a CLI process of about 200 to 250 MB resident (measured on Windows with
CLI 2.1.330: 201 to 217 MB working set, 244 MB at its peak, about 540 MB committed), whether it
is answering or waiting for tool results. The default of 8 runs is therefore up to about 2 GB
when all are in use, and nothing when none is. A request body is held as it arrived (at most
`--max-body` each, and at most 9 of that size at once at the defaults) and, for the moment it is
read, in parsed form beside it: its text once more, and what its JSON values take whatever
they are, 32 bytes each and up. That part is bounded by counting the values before anything is
parsed: a body may hold one value per 128 bytes of `--max-body` and at least 65536 (196608 at
the defaults, where 2048 messages and 128 tools come to a few ten thousand); one with more gets
a 413 that says both numbers and is logged as `refused: ...`. Measured with serde_json and
24 MiB bodies made to cost as much as the count allows: 87 MiB parsed at the most (it was 512
MiB for a body of nothing but `0,`). With the bytes themselves and the conversation built from
them, one body can hold about six times `--max-body` for that moment, so nine such bodies at
once come to about 1.3 GiB at the defaults. Ordinary requests take a few MiB.

**What is killed with a run.**
- **Unix:** the CLI runs as the leader of its own process group, and the whole group is killed
  (`kill(2)` on the group, through the `rustix` crate; no `kill` program is looked up), so
  nothing the CLI started is left. The group is signalled before the CLI is waited for: until
  then its process id cannot have been given to anything else.
- **Windows:** only the CLI's process is killed. The WinGet `claude.exe` is the CLI itself (no
  shell or node wrapper in between) and starts nothing that outlives a run, but a CLI behind a
  `.cmd` wrapper would leave the wrapper's child; point `--claude` at the real executable.
- **A bridge that is killed hard** (`kill -9`, Task Manager, a power cut) cannot end its runs:
  on Unix and on Windows the CLI processes it had started go on until they finish or their own
  tool timeout ends them (about `--followup-timeout` plus 15 s for a run that waits for tool
  results), and their temporary directories are removed by the next start of a bridge of the
  same user. Each run's directory holds a lock file that its bridge keeps locked while it
  lives, so a start removes only directories whose bridge is gone, never those of another
  bridge that is running beside it, whatever the two `--run-timeout`s are (a directory without
  a lock file, from an earlier version, is removed when it is older than twice `--run-timeout`
  and an hour). Tying them to the
  bridge on Windows needs a job object, which cannot be made without `unsafe` code or another
  dependency; the crate forbids the first and avoids the second. Stop the bridge with Ctrl+C or
  SIGTERM (the systemd unit does) and every run is ended and waited for.

<a id="logs"></a>
Logs: one line per request (time, method, route, status, duration, bytes) and one per run end
(the reason), on standard error. Nothing of a request or an answer is logged, and errors sent to
the app are the bridge's own fixed sentences, never the CLI's text. The key and the secrets never
appear in logs, errors, `Debug` output or the process list.

A request to a run route that the bridge could read also says what it was **in numbers and
flags**, at the end of its line:

```
2026-11-25T14:02:11Z api POST /v1/chat/completions 200 5321ms 18422B key=phone tools=12 images=0 stream=yes msgs=41 sys=18234 fmt=no
```

- `tools`: the tools the model was offered (0 with `tool_choice: "none"`, 1 with a named tool);
- `images`: the images in the user messages;
- `stream`: the client asked for a streamed answer;
- `msgs`: the messages of the request as the bridge reads them, system messages included (an
  Anthropic `system` field counts as one);
- `sys`: the bytes of system prompt (what `--max-system` bounds);
- `fmt`: a JSON answer was asked for (`response_format`, `text.format`).

These are counts and yes/no only; nothing in them is taken from a message, a system prompt, a
tool's name, description or schema. They tell, for example, a client that offers no tools and
writes its tool calls as text (`tools=0`) from one that uses the protocol's tool calling. A
request that was refused before it was read (no key, not JSON, too large) has none. The same six
are in each run of `status --json` (`tools`, `images`, `stream`, `msgs`, `sys`, `fmt`) and at the
end of a run's line in `status`: there they describe the request that started the run, not the
follow-ups that continued it (each of those has its own log line).

## Which login backs it

The bridge answers with whatever Claude credential the CLI uses: the login of the user it runs
as, or `ANTHROPIC_API_KEY` / `CLAUDE_CODE_OAUTH_TOKEN` given to the bridge. Whether a given Claude
login or subscription may be used this way is the owner's decision under Anthropic's terms. An
Anthropic API key (`ANTHROPIC_API_KEY`) is the safe choice for a server.

A Codex model answers with the Codex login of the user the bridge runs as: run `codex login`
once as that user (the login lives in `~/.codex`, or in `CODEX_HOME` when the bridge has that
variable). The bridge passes Codex no key of its own, and an `OPENAI_API_KEY` in the bridge's
environment is not passed on. Whether a ChatGPT plan's Codex login may be used this way is the
owner's decision under OpenAI's terms.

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
  `--trusted-proxy 127.0.0.1` (and `::1` if the proxy connects over IPv6). The header is read
  from the right: the rightmost address that is not a trusted proxy is the client, so a client
  cannot pick its address by writing one on the left. An entry that is no address (`unknown`,
  something a client made up) ends the reading there: what stands left of it is not believed,
  and the proxy itself is counted. Addresses with a port or in brackets are understood.
- **cloudflared** sends `CF-Connecting-IP`: `--trusted-proxy 127.0.0.1 --client-ip-header
  cf-connecting-ip`.

The header is read only from a trusted proxy; from any other peer it is ignored. Whoever can
connect from a trusted address is believed: `--trusted-proxy 127.0.0.1` lets every process on
the bridge's machine name any client address it likes, and so try keys under a new address each
time. That is what the proxy's own ceiling is for (see Safety model): it does not read the
header, and it is high enough that the mistakes of a real proxy's many clients, each locked out
by itself after 5, do not reach it. It can be reached on purpose, by wrong keys from many
addresses at once; the door then stays shut for the lockout time, to the right key as well. A bridge that
was **not** told about its proxy says so once in its log, the first time a request from its own
machine carries `X-Forwarded-For` or `CF-Connecting-IP` (a warning that names `--trusted-proxy`;
without a key it warns that the proxy exposes a bridge that asks for none). The named keys are
256 random bits, so the lockout matters for a short key of your own in `--key-file`, not for
them.

**Several clients at once** work without any setting: 8 runs at a time. Open WebUI and similar
web front ends send a title, tags and follow-up suggestions beside each answer, each a run of
its own (3 to 4 at once); Claude Code holds one run per agent that is in a tool round, plus
short background requests. A request beyond the limit gets 429 with `retry-after: 1`, which the
SDKs retry. Each run is a CLI process (see Memory above): lower `--max-runs` on a small
machine, raise it for many clients.

Options (see `kweb-bridge --help`): `--host`, `--port`, `--mcp-port`, `--allow-public`,
`--trusted-proxy <ip>` (repeatable), `--client-ip-header`, `--cors-origin <origin>` (repeatable),
`--key-file`, `--keys`, `--state-dir`, `--config`, `--claude <path>`, `--model <name>`
(repeatable), `--codex <path>`, `--codex-model <id>` (repeatable), `--effort`,
`--max-runs`, `--max-body`, `--max-messages`, `--max-tools`, `--max-schema`, `--max-system`,
`--max-calls`, `--max-rounds`, `--max-images`, `--max-image-bytes`, `--output-tokens`,
`--ignore-max-tokens-from`, `--client-note <on|off>`, `--thinking <request|always>`,
`--followup-timeout`,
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
codex = /home/me/.local/bin/codex
codex-model = gpt-6.2-sol
effort = medium
```

### systemd user unit

`kweb-bridge systemd-unit <options>` checks the options as for serving and prints a user unit
whose `ExecStart` carries them (paths made absolute; `--claude`, and `--codex` when it is
given, must be absolute paths, and the key must come from `--key-file`):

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
kweb-bridge keys rotate claude-code --expires 90   # with a new expiry
kweb-bridge keys revoke claude-code
kweb-bridge keys prune              # take the revoked keys out of the file
kweb-bridge --keys ~/.config/kweb-bridge/keys.json --host 192.168.1.3
```

- A key looks like `kweb_<id>_<secret>`. It is printed once, by `keys new` or `keys rotate`,
  and never again.
- The file (default `~/.config/kweb-bridge/keys.json`, or `%APPDATA%\kweb-bridge\keys.json`;
  `--keys` names another) holds only a random salt and `SHA-256(salt || secret)` per key. A
  presented key is checked in constant time. The file is written atomically, mode 600 in a 700
  directory. On Unix it is refused when group or others can read it or when it belongs to
  another user; it is opened once and checked through that handle, so a link is judged by the
  file it leads to and cannot be swapped between the check and the read. On Windows the file
  is given to your account alone each time it is written, before anything is in it, and once
  more when a bridge starts with it (inherited permissions removed, full control for your own
  SID, with `icacls`, as for `admin.json` below); where that fails, a bridge whose keys file
  lies outside your user profile warns at its start.
- **Every change is made under a lock** (`keys.json.lock` beside the file): a command, the
  panel and another command at the same moment each work on the file as it is then, so no
  change is lost and a revoke is never undone by a write that began before it. A command waits
  up to 10 s for another one and then says so.
- Per key you can set an expiry in days, at most N runs at once (`--max-runs`), the models it
  may name (`--models`), and the routes it may use (`--routes`: chat, responses, completions,
  messages; `count_tokens` belongs to messages).
  - A request outside them is refused with 403 (wrong model or route) or 429 (too many runs).
  - These limits only narrow what the bridge allows; they never widen it.
- **Runs per key.** A key with `--max-runs N` may have N runs at once, waiting ones included. A
  key **without** one may have half of the bridge's `--max-runs` (at least 1; 4 at the default
  of 8, and it follows a live change of `max-runs`), so one client cannot take every slot and a
  second one always finds room.
  - At its limit, a new request ends that key's own run that has waited longest for tool
    results and takes its place (the app stops a chat by never sending the results, so its next
    question must not be refused for that). If the client comes back for the ended run after
    all, its conversation goes on in a fresh run.
  - A key whose runs are all at work gets 429 (`retry-after: 1`). No request ends a run of
    another key. The count and the start are one step, so requests at the same moment cannot
    go over the limit together.
  - The keys of `--key-file` have no limit of their own, only the bridge's.
- An expiry is a date. `keys rotate` keeps it while it lies ahead; a key that has already
  expired is not rotated into another dead key: give `--expires <days>` with the rotate, or make
  a new key.
- A label is 1 to 64 letters, digits, spaces, `.`, `_`, `-`, `@`. It may not be one of the
  bridge's own names in the log (`key-file`, `none`, `admin`) nor look like a key's id (eight
  hex digits). `revoke` and `rotate` take a label or an id; an id wins.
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

What is counted:
- every request to a run route (chat, responses, completions, messages) that came with a good
  key, whatever became of it. A refused one (403, 409, 429, 503, a body the bridge could not
  read or did not accept) counts as an error; one refused before its model was read is under
  the model `-`. Requests without a good key, the models routes and `count_tokens` are not in
  the usage (they are in the log);
- the tokens of every model turn, also when the answer never arrived: when the client went away
  or stopped reading, or the run was ended, what the run had used is counted from the run
  itself. (A few tokens can still be missed: an answer handed over in the very moment its
  client leaves.) A turn the bridge cut short is counted by its input and an estimate of its
  output (see Output tokens);
- the panel's self-tests, under the key `admin` and the route `selftest`.

The counts are never content, and they are bounded (at most 20 000 rows). They are kept in
`<state dir>/usage.json`:
- the default state dir is `~/.local/state/kweb-bridge`, or `%LOCALAPPDATA%\kweb-bridge`;
- the file is written atomically, mode 600, every minute and at shutdown;
- a hard kill loses at most the last minute.

`kweb-bridge usage [--days N] [--json]` asks the running bridge. When none answers, it reads
the file. `--days N` (default 14) is today and the N - 1 days before it, in UTC: the total and
the tables by key, model, route and day all cover those days and nothing older. The table by
hour is always the last 24 hours.

### Tunnel switch (public access)

The bridge can shut its door to the outside world while it goes on serving the LAN: "Tunnel
on/off" in the panel, `kweb-bridge public on|off` on the command line
([examples](#tunnel-onoff)).

- **What is public.** A request is public when the address it comes from, the peer of its
  connection, is one of the `--trusted-proxy` addresses: the tunnel or reverse proxy through
  which the outside reaches the bridge. This is the same notion the lockout uses. Everything
  else is direct: the LAN and the bridge's own machine. A header does not make a request
  public: one that carries `CF-Connecting-IP` or `X-Forwarded-For` from any other address is a
  direct request (and from the bridge's own machine it is named once in the log, as a proxy the
  bridge was not told about).
- **Without a `--trusted-proxy` nothing is public** and the switch has no effect. The status,
  the command and the panel then say `no trusted proxy configured, nothing is public` instead of
  showing a switch that does nothing.
- **Off** refuses every public request at the door with `503` and the words `public access is
  switched off`: in OpenAI's error form on the OpenAI routes (`code: "public_access_off"`), in
  Anthropic's on the Messages routes, as plain text everywhere else. That means everything: the
  health routes, `/`, `/api/hello`, preflights, unknown paths, every method, with or without the
  `/v1` prefix. `x-should-retry: false`, no `retry-after`. The request's path, key and body are
  not looked at, so nothing is counted against a key or an address (no lockout, no usage), no
  run starts, and the answer says nothing about the bridge: no request-id header, no CORS
  header, no `www-authenticate`, no hint whether a path exists. The log has the usual request line with the status 503.
- **Direct requests are not touched**, on or off.
- **The runs that came in public.** Switching off does not by itself end runs that public
  requests started earlier; they finish, or wait for tool results that can no longer come
  through the tunnel until `--followup-timeout` ends them. `public off --cancel` (in the panel:
  the question after the `y`) ends exactly those runs and no other; they are logged as
  `cancelled by the operator`. The status marks each run as public or not.
- **It is kept.** The state is in `<state dir>/public.json` (written atomically, mode 600) and
  read at start. No file means on, so nothing changes for a bridge that never used the switch.
  A file that cannot be read or understood means **off**, with one line in the log; `public on`
  or `public off` writes it anew. When no bridge runs, the command works on the file (holding
  the lock a bridge would hold) for the next start.
- **The status** (`status`, `status --json` under `public`, the panel's Status and Control
  tabs) shows on or off, the trusted proxies, the public runs now, and the public requests
  refused since the switch was last changed (kept in memory only, not in the usage history).

**What it does not do.** The switch closes the bridge's own door and nothing else. The tunnel
keeps running and keeps serving whatever other hostnames it serves; the bridge never stops,
starts or reconfigures a tunnel or a proxy and holds no Cloudflare credential. While it is off,
the hostname still resolves and Cloudflare still forwards to the bridge, which answers 503. To
take the exposure away altogether, do it at Cloudflare: remove the hostname's rule from the
tunnel's ingress (Zero Trust, Networks, Tunnels, the tunnel, Public Hostnames) or delete its DNS
record, or put an Access policy in front that lets nobody in.

### State directory

`--state-dir` holds the usage file, the admin channel, the tunnel switch (`public.json`) and
`bridge.lock`.
- **One bridge per directory.** A bridge holds `bridge.lock` while it runs (the lock goes with
  the process, however it ends), and a second bridge started with the same directory refuses to
  start. Two bridges on one machine each need their own `--state-dir`.
- **Unix:** the directory must be yours and closed to others. It is made with mode 700. An
  existing one that group or others can enter is closed (mode 700, said in the log) when it is
  plainly the bridge's own (named `kweb-bridge`); any other such directory, and one that
  belongs to another user, is refused. The admin socket is made only after that, inside it.
- **Windows:** under your profile (the default, `%LOCALAPPDATA%`) the directory is yours by its
  inherited permissions. With a `--state-dir` outside your profile the bridge warns at start:
  the admin file is still restricted to your account (below), the usage file is not.

### Admin channel and status

A running bridge opens an admin channel in its state dir:
- **Unix:** a Unix socket `admin.sock`, mode 600, in the 700 directory.
- **Windows:** a listener on 127.0.0.1 at a random port that refuses any other peer.

Either way, `admin.json` holds the endpoint and a fresh random token (256 bits), made anew at
each start and compared in constant time on every request.
- **Unix:** `admin.json` is mode 600.
- **Windows:** `admin.json` is restricted to your account before the token is written into it:
  its inherited permissions are removed and your own SID gets full control, with the system's
  `icacls` (and `whoami` for the SID). Rust's standard library cannot set an ACL, and doing it
  directly needs `unsafe` code, which the crate forbids. If that fails the bridge warns in its
  log, and the file then relies on the directory.

A connection that has not shown the token is kept short:
- it has 5 s for its first line;
- a line that is not JSON, or carries a wrong or no token, gets one answer and the connection
  is closed at once (no delay: the token cannot be guessed, and a delay would only hold a
  place);
- such connections have their own 16 places, apart from the 8 of the operator's commands, so
  they cannot keep `status` or the panel out. On Windows any local process can open the port
  and fill those 16 places for 5 s at a time; it gets nothing by it. On Unix only you can open
  the socket.

What the channel can do:
- It serves status, usage, the log tail, live limits, drain, the tunnel switch, cancel a run,
  end waiting runs, a keys reload, the CLI's version and a small self-test. A self-test is a
  run of its own and needs a free slot: it never ends a client's waiting run to get one (with
  every slot taken it says `the run could not start (Busy)`).
- It shows no content and no key. Runs are named by an 8-character id, model, route, protocol,
  key label and age, with the numbers of the request that started them (see [Logs](#logs)).
- It is separate from the HTTP port and gives network clients nothing new.

`kweb-bridge status [--json]` prints the status. Use the same `--state-dir` as the bridge.

Limits that can change while the bridge runs apply to new runs:
- `max-runs` (the per-key default and the bytes all request bodies may hold at once follow it),
  `max-messages`, `max-tools`, `max-schema`, `max-system`, `max-calls`, `max-rounds`,
  `max-images`;
- `output-tokens`, `ignore-max-tokens-from`;
- `followup-timeout`, `run-timeout`, `heartbeat`;
- `client-note` (`on` or `off`);
- `thinking` (`request` or `always`).

The rest (sizes, addresses, keys, lockout) need a restart.

Draining refuses new runs with 503 while follow-ups of running ones go on.

### The terminal panel

`kweb-bridge tui [--state-dir <dir>] [--keys <path>]` works in any terminal, over ssh too, on
Linux and Windows. It has six tabs:

1. **Status:** the tunnel switch in its first line, then runs, slots, waiting runs, 429s, errors
   by kind, runs by model. `c` cancels a run, `e` ends a waiting run, `E` ends all waiting runs,
   `d` drains, `p` switches the tunnel.
2. **Usage:** grouped by key, model, route, day or hour (up/down). `w` changes the window
   (the days the totals cover).
3. **Keys:** `n` makes a key. Give a label and optionally the same options as `keys new`.
   `r` revokes a key and `o` rotates it (an expired key is rotated with
   `keys rotate <label> --expires <days>` on the command line).
4. **Control:** the tunnel switch (`p`) and the live limits. Enter changes a limit.
5. **Health:** the CLI's version and login (`v`), and a tiny haiku test (`t`). `T` runs a tool
   round trip, which also checks the tool use id. The tab also shows connection snippets for
   OpenAI clients, Anthropic clients and Claude Code, and the effective config.
6. **Log:** the bridge's recent log lines (the last 1000). After a restart of the bridge the
   log starts anew.

**Everything that changes something, makes a key or calls the model asks for a `y` first**:
cancel, end, drain, the tunnel switch, revoke, rotate, a new key, a limit, both self-tests. Only
`R` (read the keys file again) and `v` (the CLI's version) do not ask; they change nothing.

**The tunnel switch** (`p`) asks `y` like the rest. Switching off while runs that came in
through the tunnel are still going asks a second question with three answers: `y` switches off
and cancels them, `n` switches off and lets them finish, Esc leaves the tunnel on; no other key
answers it. Without a trusted proxy `p` only says that nothing is public.

**A new key is shown once**, in a popup over the whole width:
- the key stands alone on its line, never wrapped or cut, with nothing beside it, so marking
  the line takes exactly the key. In a terminal narrower than the key (78 columns) the popup
  says so and keeps the key until the terminal is wide enough;
- only Enter or Esc closes it, and no key at all in its first second and a half, so a key
  pressed before it appeared (or Ctrl+C) cannot close it;
- a second key made meanwhile waits and is shown after the first.

The Keys and Usage tabs work from the files when no bridge runs. Without `--keys`, the panel
manages the file the running bridge uses; when the running bridge was started without `--keys`,
the Keys tab says that it does not use the file.

`kweb-bridge check <options>` validates options (and a config file) and prints the config they
make, without any secret.

## Left out on purpose

- **TLS.** rustls needs a crypto backend (ring or aws-lc) that is built from C for the target,
  which the static musl build from Windows cannot do with `rust-lld` alone, and it would roughly
  double the dependency tree. A TLS-terminating proxy in front (above) does the job.
- **Fetching images by URL**: a server-side request risk (see Images above).
- **Audio, files and PDFs**: the CLI's stream-json input might take document blocks, but nothing
  here needs them yet.
- **Embeddings, audio, the image generation routes, files, fine-tuning, assistants, batches,
  skills, the Admin API**: the CLI cannot do them, or they need state the bridge does not keep.
  (A Codex model generates images inside an answer; there is no `/v1/images` route.)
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
alias the bridge listed, and records the content types of each tool result. With `spawn_child`
it starts a process and leaves it behind, for the test that a run's whole process group goes
with it. Its usage carries the service tier, the split of the cache writes and the thinking's
tokens as CLI 2.1.333 writes them, and with `no_answer` it plays the message the CLI makes up
when the service gave no answer (as recorded for a conversation the model could not take),
followed by the error result. It records the value it was given in `MAX_THINKING_TOKENS`, so
`thinking_follows_the_request_on_every_route` checks for each route when the variable reaches
the CLI and with what; what the variable then does was measured with the real CLI (see
"Thinking follows the request").
The requests of Cline, Roo Code, Aider, Continue, Goose and Zed in
`takes_the_shapes_other_harnesses_send` (src/anthropic.rs, src/openai.rs) are written from what
is known of those clients, not recorded from them.
`tests/data/probe-out.jsonl` is a recorded CLI stream (paths removed) used
by the stream parser's unit test. `tests/operator.rs` covers the named keys, the per-key
limits, the admin channel and the operator commands against the real bridge. `tests/tunnel.rs`
covers the tunnel switch: the bridge is told that 127.0.0.2 is its trusted proxy, and a test
client that binds its own end to 127.0.0.2 before it connects is the tunnel, one from 127.0.0.1
a direct client.

The Codex CLI has a stand-in of its own, `fake-codex` (`src/bin/fake_codex.rs`), and
`tests/codex.rs` starts the real bridge with it (and with `fake-claude`, so that one test sees
both CLIs behind one bridge). It writes the JSON lines of `codex exec --json` as codex-cli
0.170.0 does (whole messages, a notice, a dropped stream, the turn's usage at its end, a failed
turn), makes Codex's MCP calls (`initialize`, `notifications/initialized`, `tools/list`,
`tools/call` with `_meta.callId`, the bearer token from the variable its arguments name) one
after the other or all at once, saves "generated" images in `$CODEX_HOME/generated_images/<thread>/`,
and records its arguments, its environment's names, the system prompt file and the image files
it was given. The script is `$CODEX_HOME/script.json`, in the form of `fake-claude`'s.

What of the Codex path was run against the real CLI (codex-cli 0.170.0, `gpt-6.2-sol`, Windows
11, through a bridge on loopback): a whole answer on the chat route with a system prompt, a
streamed answer on the Messages route, two tool rounds continued in one process, a generated
image on the chat route and on a streamed `/v1/responses`, an image sent in a request, and the
break-out requests of the safety model. Everything else of it is known from the fake only:
calls made together, `parallel_tool_calls: false`, a follow-up that comes too late, a failed
turn and a CLI that exits, more than one image, an image over the limit, the legacy completions
route, and the Messages route with tools. **None of the Codex path has been run on Linux**: it
passes `cargo clippy --target x86_64-unknown-linux-gnu --all-targets -- -D warnings`, and
`tests/codex.rs` has nothing in it that is Windows's own, but the suite was not run there, and
neither was the real Codex CLI: where it keeps generated images on Linux
(`~/.codex/generated_images`) and that a path in `-c model_instructions_file` works there are
taken from its behaviour on Windows. On Windows only the Codex process itself is ended with a
run (on Unix its whole process group, as for Claude).

Unix-only code (the process-group kill, the admin socket, file modes and owners, the state
directory, SIGTERM) has tests behind `cfg(unix)`: `the_whole_process_group_is_killed_before_the_leader_is_reaped`
and `a_group_whose_leader_has_exited_is_still_killed` (src/run.rs),
`what_the_cli_started_is_killed_with_the_run` (tests/bridge.rs),
`a_loose_state_directory_is_closed_or_refused` (tests/operator.rs),
`a_file_others_can_read_is_refused_through_a_link_too` and `the_state_directory_is_made_private`
(src/keys.rs). They were written on Windows. They have been run on Linux (Ubuntu, x86_64, a
native glibc build, on the machine that serves the bridge) at the commit that added the tunnel
switch: the full suite passed there (113 unit tests, 61 in `tests/bridge.rs`, 3 operator tests
and 3 tunnel tests), so the process-group kill, the admin socket, the file modes and the state
directory checks do work on Linux. Run `cargo test` on your own Linux before relying on a later
change to them. `cargo clippy --target x86_64-unknown-linux-musl --all-targets -- -D warnings`
checks that all of it builds for the static target; the musl build itself has not been run.

Windows-only code (giving the keys file and a run's directory to the user's account alone with
`icacls`) has tests behind `cfg(windows)` that ask `icacls` what came of it:
`the_keys_file_is_given_to_this_account_alone_on_windows` (src/keys.rs) and
`a_runs_files_are_this_accounts_alone_on_windows` (src/cli.rs). They were run on Windows 11.
The fixes that followed the audit of commit 21a9337 (among them the lock that marks a live
run's directory, which is `flock` on Unix, and the slots of a lowered `max-runs`) were run on
Windows only; for Linux they pass `cargo clippy --target x86_64-unknown-linux-gnu --all-targets
-- -D warnings` and have not been run there.
