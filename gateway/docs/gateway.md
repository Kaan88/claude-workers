# model-gateway guide

For the Linux installer and first run, see the [quick start](../README.md#install-on-linux). Existing deployments can follow the [standalone repository upgrade steps](../README.md#upgrade-from-the-standalone-repository).

A small server that serves the Claude Code CLI and OpenAI's Codex CLI behind the standard APIs:
the Anthropic Messages protocol and the OpenAI chat-completions, Responses and legacy
completions protocols, tool calls included. Any client or harness that speaks one of them can
use it as its "Anthropic" or "OpenAI-compatible" service: the SDKs, Claude Code, Codex,
OpenCode, Open WebUI, Continue, LibreChat, a mail app's assistant (see "Client examples"). It
is meant to run on the owner's own machine, Linux first, and be reached over the local network,
WireGuard or a tunnel.

Every request becomes (or continues) a run of the Claude CLI, `claude -p`, with every built-in
tool off. Beside the Claude CLI the gateway can run a second one: OpenAI's Codex CLI (`codex
exec`). With `--codex` and `--codex-model`, the models named there are offered next to the
Claude ones on every route, with the client's tools working the same way, and images the model
generates come back in the answer. See "Models served by the Codex CLI" and, for what such a
run can do on the machine, the safety model: Codex is locked down by a list of switches checked
against one version of it, which is weaker than what holds the Claude CLI.

The gateway is a transport. What an assistant may read or change is decided by the client that
offers it its tools; the gateway adds no rules for the model (it tells a model that is offered
tools where those tools run, see `--client-note`). Its limits protect the machine it runs on
and the service, and each default is meant to be looser than a client's own limit of the same
kind.

It was called kweb-bridge until version 0.1.0, when it was the companion server of one client,
the kweb mail app; that app is now one client among the others. What was renamed and what was
kept, and how an installed kweb-bridge is moved, is in [Coming from
kweb-bridge](#coming-from-kweb-bridge). Its safety design comes from that app's test tool,
`dev/claude_bridge.py`, which is named here and there below where the design is the same.

## Commands and examples

Copy from here; the sections further down say why each thing is as it is. In the examples
`<host>` is the gateway's address, `18090` its default port and `kweb_<id>_<secret>` a key made
with `keys new` (a plain key from `--key-file` works the same everywhere; the `kweb_` at the
front of a named key is part of the key's form and stays as it is, see [Named
keys](#named-keys)). Commands that talk to
a running gateway find it through its state directory: give them the same `--state-dir` as the
gateway when it is not the default.

### Serving

```
# On this machine only, no key (loopback is the only address that may go without one):
model-gateway --claude ~/.local/bin/claude

# On the LAN with named keys (see "Keys" below); 8 runs at a time unless --max-runs says so:
model-gateway --host 192.168.1.3 --keys ~/.config/model-gateway/keys.json --claude ~/.local/bin/claude

# The same with one plain key, fewer runs, and a web page that may call it from a browser:
model-gateway --host 192.168.1.3 --key-file ~/.config/model-gateway/key --max-runs 4 \
    --cors-origin https://chat.example.org --claude ~/.local/bin/claude

# Behind a proxy or tunnel (see "Behind a Cloudflare tunnel"), with a state directory of its own:
model-gateway --host 192.168.1.3 --keys ~/.config/model-gateway/keys.json \
    --trusted-proxy 172.21.0.2 --client-ip-header cf-connecting-ip \
    --state-dir ~/.local/state/model-gateway --claude ~/.local/bin/claude

# With the Codex CLI beside the Claude CLI: gpt-6.2-sol is then a model like the others
# (`codex login` once as the user the gateway runs as; any number of --codex-model):
model-gateway --claude ~/.local/bin/claude --codex ~/.local/bin/codex --codex-model gpt-6.2-sol

# With the Antigravity CLI (`agy`) beside the others (`agy login` once as that user;
# --agy defaults to `agy` on PATH, or give an absolute path for systemd):
model-gateway --claude ~/.local/bin/claude --agy ~/.local/bin/agy --agy-model gemini-4-neon
```

It logs to standard error and says where it listens:

```
2026-11-25T09:41:39Z admin channel at /home/me/.local/state/model-gateway/admin.sock
2026-11-25T09:41:39Z tool endpoint on 127.0.0.1:7448 (loopback only)
2026-11-25T09:41:39Z public access (requests through a trusted proxy) is ON
2026-11-25T09:41:39Z model-gateway 0.1.0 listening on http://192.168.1.3:18090/v1 (named keys)
```

(On Windows the admin channel is `127.0.0.1:<port>`. The "public access" line appears only with
a `--trusted-proxy`.)

The same options can live in a file, one `name = value` per line (repeatable options on several
lines); options on the command line come after it and win:

```
# ~/.config/model-gateway/gateway.conf
host = 192.168.1.3
port = 18090
keys = /home/me/.config/model-gateway/keys.json
state-dir = /home/me/.local/state/model-gateway
claude = /home/me/.local/bin/claude
model = claude-haiku-4-5
codex = /home/me/.local/bin/codex
codex-model = gpt-6.2-sol
max-runs = 6
trusted-proxy = 172.21.0.2
client-ip-header = cf-connecting-ip
```

```
model-gateway --config ~/.config/model-gateway/gateway.conf
model-gateway check --config ~/.config/model-gateway/gateway.conf
```

`check` starts nothing. It prints `The options are valid.` and the config they make (listen
address, where the keys come from, state dir, CLI, login, the Codex CLI and the models it
serves, all models, CORS, proxies, every limit),
or the first mistake in plain words. No secret is printed. `model-gateway --help` lists every
option; `model-gateway --version` prints the version.

### A plain key

```
mkdir -p ~/.config/model-gateway
model-gateway keygen > ~/.config/model-gateway/key && chmod 600 ~/.config/model-gateway/key
```

`keygen` prints 64 hex digits (256 random bits) and nothing else. A key file may hold up to 16
keys, one per line. A key is never taken on the command line.

### As a service

```
mkdir -p ~/.config/systemd/user
model-gateway systemd-unit --host 192.168.1.3 --keys ~/.config/model-gateway/keys.json \
    --claude ~/.local/bin/claude > ~/.config/systemd/user/model-gateway.service
systemctl --user daemon-reload
systemctl --user enable --now model-gateway     # start now and at every login
loginctl enable-linger "$USER"                # ... and without a login session (after a reboot)
systemctl --user restart model-gateway          # after a new binary or new options
systemctl --user status model-gateway
journalctl --user -u model-gateway -f           # the gateway's log
```

`systemd-unit` checks the options as `check` does and prints the unit with them in `ExecStart`
(paths made absolute; `--claude` must be given as an absolute path, and a plain key must come
from `--key-file`, not from the environment). To change options, print the unit again, then
`daemon-reload` and `restart`. More in [systemd user unit](#systemd-user-unit).

### Status and usage

```
model-gateway status
model-gateway status --json
model-gateway usage                 # the last 14 days
model-gateway usage --days 1        # today (UTC)
model-gateway usage --days 30 --json
```

`status` asks the running gateway:

```
model-gateway 0.1.0 (pid 45884), up 3m, http://192.168.1.3:18090/v1
runs 1 of 8 slots in use, 1 waiting for tool results, 0 idle
requests 9, runs started 8, busy (429) 0, locked-out addresses 0
keys: required; 0 unnamed, 3 named live in /home/me/.config/model-gateway/keys.json
tunnel: ON, public requests (through 172.21.0.2) are let in; 0 public runs now
  run 9e777fbd haiku chat openai key phone, age 1s, waiting 0s; tools=1 images=0 stream=no msgs=1 sys=0 fmt=no
```

A gateway with `--codex` has one more line before its runs, `codex: <path> serves <models>`, and
`config.codex` and `config.codex_models` in `status --json`. A gateway with `--agy-model` has
`agy: <path> serves <models>`, and `config.agy` and `config.agy_models` in `status --json`.

A run is *waiting* while its client owes it tool results, and *idle* when its answer is complete and
its process is only kept for the session's next message. Both hold a slot. When a new
request needs one, idle runs are ended first, whichever key they are of, then waiting ones of the
request's own key. In `status --json` `parked` counts both, `idle` the second kind;
each run has `parked_secs` for either and `idle`.

(After the `;`: the request that started the run, in numbers. See [Logs](#logs).)

In the Windows app, **Gateway → Diagnostics** uses this same status. It shows
current and peak slots, input cache reuse (weighted by tokens), HTTP errors,
run endings and run restart reasons since the gateway started. A restart
here means replacing a conversation run, not restarting the service.
`slots.in_use` can exceed the limit temporarily after you lower it.

The optional `diagnostics` object in `status --json` adds the peak, cache ratio,
restart counts, memory and the latest 32 API errors and failed runs, newest first.
An error can appear in both categories; a stream can also fail after HTTP 200.
These events are in memory only. Gateway RSS (Windows: working set) excludes
children. Linux service memory includes them and is shown only for a dedicated
`model-gateway.service` cgroup. A dash means unavailable, not zero. Older
gateways still show the counts they report.

`--json` gives the whole status (`config`, `keys`, `limits`, `public`, `runs`, `slots`, `stats`
and more). `usage` prints a total and tables by key, model, route, day and hour; when no gateway
answers it reads the usage file:

```
usage from the running gateway
today (UTC)
  total                          9 req      8 runs     0 err         18 in       105 out       7924 cached  99.8% reuse       12s
by key
  laptop                         9 req      8 runs     0 err         18 in       105 out       7924 cached  99.8% reuse       12s
by model
  haiku                          9 req      8 runs     0 err         18 in       105 out       7924 cached  99.8% reuse       12s
by route
  chat                           5 req      4 runs     0 err         10 in        87 out       5977 cached  99.8% reuse        7s
  ...
```

**Reuse** shows the percentage of reported input tokens read from cache. Each row,
including the total, uses `100 × cache_read / (input + cache_read + cache_creation)`.
The CLI, Desktop and WebUI show a dash when no input tokens were reported.
`usage --json` returns `cache_reuse_percent` as a number rounded to one decimal place
or `null`. This measures token reuse; subscription savings depend on the provider.

More in [Usage](#usage) and [Admin channel and status](#admin-channel-and-status).

### Keys

```
model-gateway keys new phone --max-runs 2 --routes chat,responses
model-gateway keys new laptop --models haiku,sonnet --expires 90
model-gateway keys new claude-code
model-gateway keys new ci --claude-mode json
model-gateway keys set ci --claude-mode inherit
model-gateway keys list
model-gateway keys list --json
model-gateway keys rotate laptop                # a new key, the old one revoked, the limits kept
model-gateway keys rotate laptop --expires 30   # ... with a new expiry, in days from now
model-gateway keys revoke phone                 # by label or by id
model-gateway keys prune                        # take the revoked keys out of the file
model-gateway keys set phone --max-runs 4 --models haiku    # change a key's own limits in place
model-gateway keys set phone --max-runs default --routes all --expires never   # ... take them away
```

`keys set` changes only what it is given; the key itself, its label and id stay, so the client
keeps using it. The new limits hold from the key's next request (runs it started keep theirs).
The panels have the same as an Edit button on the Keys page.

`GET /v1/models` lists only models the key allows. Paging applies to that list, which
can be empty. Looking up a model outside the key's list returns the same 404 as an
unknown ID. Requests to run a configured model or count its tokens return 403 if
the key excludes it.

`keys new` and `keys rotate` print the key once, first on its own line:

```
kweb_<id>_<secret>

This is the key for "phone". It is shown only now and kept only as a hash in
/home/me/.config/model-gateway/keys.json.
Start the gateway with --keys /home/me/.config/model-gateway/keys.json to use it.
The running gateway has read the keys file again.
```

`keys list` shows the id, the label, the state and the limits, never a key:

```
8868ca11  phone                    made 2026-11-25  live  (max 2 runs; routes chat,responses)
c03bb9a5  laptop                   made 2026-11-25  expires 2027-02-23  (models haiku,sonnet)
5bc10e5c  claude-code              made 2026-11-25  live
```

`revoke` answers `revoked phone (8868ca11); its runs go on, its next request is refused`, and
`prune` answers `removed 2 revoked keys from <file>`. The file is
`~/.config/model-gateway/keys.json` (`%APPDATA%\model-gateway\keys.json`) unless `--keys` names
another; the serving gateway uses it only when started with `--keys <that file>`, and then picks
up every change within 2 s. `--routes` takes `chat` (including the Images routes), `responses`,
`completions` and `messages` (including legacy Text Completions). `--models` takes names the gateway offers. A key without
`--max-runs` may have half of the gateway's. More in [Named keys](#named-keys).

### Tunnel on/off

```
model-gateway public                # or: public status
model-gateway public off            # refuse every request that comes through the trusted proxy
model-gateway public off --cancel   # ... and end the runs that came in through it
model-gateway public on
model-gateway public status --json
```

```
tunnel: ON, public requests (through 172.21.0.2) are let in; 0 public runs now
tunnel: OFF, public requests (through 172.21.0.2) are refused: 4 since the switch; 0 public runs still going
```

It takes effect at once and is kept across restarts. Requests carrying `CF-Connecting-IP`
or `CF-Ray` from an undeclared proxy are refused even when the switch is on. Configure
the exact peer addresses used by your tunnel. Without a `--trusted-proxy` it says
`no trusted proxy configured, nothing is public (the switch has no effect)`. More in
[Tunnel switch](#tunnel-switch-public-access).

### Who came through the tunnel, and blocking an address at Cloudflare

```
model-gateway recent                       # the client addresses of the last public requests
model-gateway recent --json
model-gateway blocked                      # what is blocked at Cloudflare, read from there
model-gateway blocked --json
model-gateway block 203.0.113.9            # says what will change at Cloudflare and asks
model-gateway block 2001:db8:1:2::/64 --yes   # --yes: do not ask (for scripts)
model-gateway unblock 203.0.113.9 --yes
model-gateway allowed                      # the allow list: when it has addresses, every other one is refused
model-gateway allow 198.51.100.0/24        # says what will change at Cloudflare and asks
model-gateway disallow 198.51.100.0/24 --yes
```

`recent` asks the running gateway:

```
3 addresses of public requests since the gateway started (it remembers the last 256), most recent first
  203.0.113.9                 212 requests,    0 refused, last     3s ago, phone
  2001:db8:1:2::/64             9 requests,    9 refused, last    60s ago, locked out  (LOCKED OUT)
  198.51.100.4                 31 requests,   31 refused, last    16m ago, wrong key
```

`blocked`, `block` and `unblock` talk to Cloudflare from the machine they are typed on, with
your API token; the gateway is not involved and never has the token. They need three options,
on the command line or in [`operator.conf`](#the-operators-config-file):

```
--cloudflare-zone 0123456789abcdef0123456789abcdef    # the zone's id (its Overview page)
--cloudflare-host gateway.example.org                 # the gateway's public hostname
--cloudflare-token-file ~/.config/model-gateway/cf-token   # chmod 600; or the variable MODEL_GATEWAY_CF_TOKEN
```

```
$ model-gateway block 203.0.113.9
Block 203.0.113.9 at Cloudflare? This adds one rule to the custom firewall rules of zone
0123456789abcdef0123456789abcdef: "model-gateway: blocked addresses (managed, do not edit)", action
block, for requests to gateway.example.org from 203.0.113.9. The zone's 1 other custom rule is not
touched.
Type y and Enter to do it; anything else leaves it: y
blocked 203.0.113.9. Cloudflare now holds:
blocked at Cloudflare for gateway.example.org (zone 0123456789abcdef0123456789abcdef, rule "model-gateway: blocked addresses (managed, do not edit)"):
  203.0.113.9
1 address blocked. The zone's 1 other custom rule is not the gateway's and is never touched.
```

The question goes to standard error and the answer to standard output. An address is an IPv4
or IPv6 address or a CIDR (at widest /16 for IPv4, /32 for IPv6). `allow` keeps a second rule of
the gateway's own, an allow list: once it holds an address, every address that is not on it is
refused at Cloudflare for the hostname, whatever Cloudflare Access would say. More in [Blocking
addresses at Cloudflare](#blocking-addresses-at-cloudflare) and [Allowing only some addresses at
Cloudflare](#allowing-only-some-addresses-at-cloudflare).

### Cloudflare Access

```
model-gateway access                                  # the Access applications of the hostname, their policies,
                                                      # and the account's reusable policies
model-gateway access --json
model-gateway access policies ips                     # give the application exactly these reusable policies
model-gateway access policies ips office --app "kweb-bridge api" --yes
```

Who may come through the tunnel at all is decided by Cloudflare Access, before the gateway asks
for a key. `access` shows it; `access policies` changes one thing only, the list of policies of
the Access application of the gateway's hostname, after saying what will change and saving the
application to a backup file beside operator.conf. It needs `--cloudflare-account <account id>`
(or `cloudflare-account` in operator.conf) and a token with Account > Access: Apps and Policies >
Read (Edit to change). More in [Cloudflare Access](#cloudflare-access-1).

### The web panel

```
model-gateway web password                                    # once: the panel's password (asked, never on the command line)
model-gateway web --listen 192.168.1.3:18091                  # on the server, as the operator
model-gateway web systemd-unit --listen 192.168.1.3:18091 \
    > ~/.config/systemd/user/model-gateway-web.service       # as a service beside the gateway
systemctl --user daemon-reload && systemctl --user enable --now model-gateway-web
```

Then open `http://192.168.1.3:18091/` in a browser on the LAN and log in. Eight sections, each a
button in the sidebar: Overview, Runs, Keys (with Edit for a key's own limits), Usage, Access
(the public switch, recent visitors with Block and Allow, the block and allow lists at
Cloudflare, Cloudflare Access), Limits (see [Limits that outlast a
restart](#limits-that-outlast-a-restart)), Log and Settings. Everything is a visible button, form or toggle; nothing needs a key to be pressed.
Whatever cannot simply be undone (revoke, rotate, cancel, public access on or off, a change at
Cloudflare, a limit, a key's limits) is asked first, in a sentence that says what will happen. A new key is shown once,
with a copy button.

It is plain http for the LAN: it listens on the one address named with `--listen` (never every
address unless `--listen-any`), refuses every request that comes through Cloudflare, and needs
the password. Do not put it behind the tunnel. More in [The web panel](#the-web-panel-1).

The web panel, `status`, `usage`, `public`, `recent` and the reload after a `keys` command all use
the **admin channel**: a Unix socket in the state directory (a loopback port on Windows) that
only you can use, with a token made anew at each start. It carries counts, labels and controls,
never an existing key or anything of a request. More in [Admin channel and
status](#admin-channel-and-status).

### From another machine

```
model-gateway status --remote me@server
model-gateway web --listen 127.0.0.1:18091 --remote me@server --remote-command ~/.local/bin/model-gateway
model-gateway keys new phone --max-runs 2 --remote me@server
model-gateway public off --cancel --remote me@server
model-gateway recent --remote me@server --ssh-option Port=2222
```

`--remote [user@]host` reaches the gateway on another machine through your own `ssh` (key
authentication; it never asks for a password). Nothing is opened to the network: ssh runs
`model-gateway admin-stdio` on the far side, which relays the far gateway's admin channel for
as long as the ssh session lasts. It works for `web`, `status`, `usage`, `keys`, `public` and
`recent`.

- `--remote-command <path>`: the gateway's program on the far side when it is not on the PATH
  there. A command run over ssh has no login shell, so `~/.local/bin` is often not on its
  PATH; then say `--remote-command ~/.local/bin/model-gateway`.
- `--remote-state-dir <dir>`: the far gateway's state directory when it is not the default.
- `--ssh-option <Name=value>` (repeatable): passed to ssh as `-o`. `--ssh-program <path>`:
  another ssh than `ssh`.
- `--local`: this machine's gateway after all, when the config file names a remote one.

Saved in the operator's config file, they make every command remote by itself:

```
# ~/.config/model-gateway/operator.conf   (%APPDATA%\model-gateway\operator.conf)
remote = me@server
remote-command = ~/.local/bin/model-gateway
cloudflare-zone = 0123456789abcdef0123456789abcdef
cloudflare-host = gateway.example.org
cloudflare-token-file = C:\Users\me\AppData\Roaming\model-gateway\cf-token
cloudflare-account = fedcba9876543210fedcba9876543210
```

More in [A gateway on another machine](#a-gateway-on-another-machine---remote).

### Moving an installed kweb-bridge

```
model-gateway migrate             # a dry run: prints what it would do, changes nothing
model-gateway migrate --apply     # does it; puts everything back if a step fails
model-gateway migrate --apply --force   # ... also when runs are in progress (they are ended)
```

For an installation made under the earlier name: it moves `~/.config/kweb-bridge` and
`~/.local/state/kweb-bridge`, writes `model-gateway.service` from `kweb-bridge.service` and
starts it. Run it with the new program, as the user the service runs as. A second run changes
nothing and says so. More in [Coming from kweb-bridge](#coming-from-kweb-bridge).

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

**Counting tokens** (an estimate, marked by the header `model-gateway-token-count: estimate`; runs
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

**An image**, inline as a `data:` URL (PNG, JPEG, GIF or WebP; the gateway never fetches a URL):

```
IMG=$(base64 -w0 photo.png)
curl http://<host>:18090/v1/chat/completions \
  -H "Authorization: Bearer kweb_<id>_<secret>" -H "content-type: application/json" \
  -d '{"model":"haiku","messages":[{"role":"user","content":[
        {"type":"text","text":"What colour is this image? One word."},
        {"type":"image_url","image_url":{"url":"data:image/png;base64,'"$IMG"'"}}]}]}'
```

**A tool call, there and back.** The first request offers a tool; the answer ends with
`finish_reason: "tool_calls"` and the run waits (up to `--followup-timeout`, 3600 s):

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
message per call, under the `id` the gateway gave. It continues the same run:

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

**SDKs and other clients.** Point them at the gateway and give them a gateway key:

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
  `--model claude-haiku-4-5` on the gateway and `claude --model claude-haiku-4-5` in Claude Code,
  and give its key no `--models` limit that leaves them out. A Claude Code that is logged in to
  claude.ai says that the API key takes precedence; that is what is wanted here.
- **Open WebUI:** Admin Settings, Connections, OpenAI API: URL `http://<host>:18090/v1`, the key
  as the API key. It sends a title, tags and follow-ups beside each answer, each a run.
- **Continue:** a model with `provider: openai`, `apiBase: http://<host>:18090/v1`,
  `apiKey: kweb_<id>_<secret>`, `model: sonnet` (or `provider: anthropic` with
  `apiBase: http://<host>:18090`).
- **LibreChat:** a custom endpoint with `baseURL: http://<host>:18090/v1`, the key as `apiKey`,
  and `models.default: [haiku, sonnet, opus]`.
- **The kweb mail app** (the client the gateway was first written for): "OpenAI-compatible" or
  "Anthropic", address `http://<host>:18090/v1`, the key, a model from the list.
- **Anything else** that takes a base URL and a key for an OpenAI-compatible or an Anthropic
  service: the same two values.

### Behind a Cloudflare tunnel

The gateway has no TLS; a tunnel (or any TLS proxy) in front gives it a public `https://` name.
With `cloudflared` on the same host:

1. **The tunnel's ingress** sends the hostname to the gateway, before the catch-all rule:

   ```
   ingress:
     - hostname: gateway.example.org
       service: http://192.168.1.3:18090
     - service: http_status:404
   ```

2. **Cloudflare Access**, if it covers the hostname, must let API clients through: they cannot
   do a browser login. Give `gateway.example.org/v1/*` its own Access application with a Bypass
   policy (the gateway asks for its own key on every request), or a Service Auth policy and a
   service token if the clients can send its two headers. Leave the rest of the zone as it is.

3. **Tell the gateway which address the tunnel comes from**, so that it reads the client's
   address from `CF-Connecting-IP` for the lockout and knows which requests are public:

   ```
   docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}' cloudflared
   model-gateway --host 192.168.1.3 --keys ~/.config/model-gateway/keys.json \
       --trusted-proxy 172.21.0.2 --client-ip-header cf-connecting-ip --claude ~/.local/bin/claude
   ```

   `--trusted-proxy` takes addresses, not networks: give the container a fixed address in its
   compose file (`ipv4_address`), or the gateway stops recognising the tunnel when Docker gives
   the container another one. `model-gateway status` shows the address it expects, and a request
   that came through the tunnel shows in the status as a public run.

4. **Switch public use off and on** without touching the tunnel:

   ```
   model-gateway public off --cancel
   model-gateway public on
   ```

5. **Block a client address at Cloudflare's edge**, so that its requests never reach the
   tunnel. `model-gateway recent` (or the web panel's Access section) shows who came through;
   `model-gateway block <address>` blocks one. It needs a Cloudflare API token with the
   permission Zone > Zone WAF > Edit for the zone, the zone's id and the hostname:

   ```
   model-gateway block 203.0.113.9 --cloudflare-zone 0123456789abcdef0123456789abcdef \
       --cloudflare-host gateway.example.org --cloudflare-token-file ~/.config/model-gateway/cf-token
   ```

   The gateway keeps one rule of its own among the zone's custom rules and never touches
   another. More in [Blocking addresses at Cloudflare](#blocking-addresses-at-cloudflare).

Streamed text answers send a heartbeat every 15 s. A whole response that has yet to start when
the Proxy Read Timeout expires gets a 524. This timeout is on the order of 100 seconds, with
125 seconds currently documented as the default. See [Cloudflare's 524 documentation](https://developers.cloudflare.com/support/troubleshooting/http-status-codes/cloudflare-5xx-errors/error-524/)
and the [tunnel switch](#tunnel-switch-public-access).

## Routes

| Route | What |
|---|---|
| `POST /v1/chat/completions` | OpenAI chat completions: streamed or whole, tools, images, `usage` (also `stream_options.include_usage`), `reasoning_effort`, `max_tokens`, `stop`, `response_format`, `tool_choice`, `parallel_tool_calls` |
| `POST /v1/messages` | Anthropic Messages: streamed or whole, `tool_use`/`tool_result` (with `is_error`), images, `usage` (with the cache fields), `output_config.effort`, `output_config.format`, `max_tokens`, `stop_sequences`, `tool_choice`, `system` as text or text blocks, system messages between turns; a `request-id` header (below) |
| `POST /v1/messages/count_tokens` | an **estimate** of the input tokens, `{"input_tokens": n}`, marked by the header `model-gateway-token-count: estimate`; runs nothing (below) |
| `POST /v1/responses` | OpenAI Responses: streamed (semantic events) or whole, `input` as a string or items (`message` with `input_text`/`input_image`/`output_text`, `function_call`, `function_call_output`), `instructions`, function tools, `tool_choice`, `parallel_tool_calls`, `max_output_tokens`, `reasoning.effort`, `text.format`, `usage`; keeps no state (below) |
| `POST /v1/completions` | legacy OpenAI completions: one `prompt`, streamed or whole, `max_tokens`, `stop`, `suffix`, `stream_options.include_usage`; no tools (below) |
| `POST /v1/complete` | Legacy Anthropic Text Completions with a `Human`/`Assistant` prompt, whole JSON or `completion` and `ping` SSE events |
| `POST /v1/images/generations` | Generate 1 to 4 images through Codex. Resize and encode as PNG, JPEG or WebP, returned as `b64_json` or inline data URLs |
| `POST /v1/images/edits` | Edit images through Codex from multipart uploads or inline JSON image URLs, with an optional mask |
| `POST /v1/images/variations` | Make variations of one multipart image through Codex |
| `POST /v1/embeddings` | 501, embeddings are unavailable through the CLIs |
| `POST /v1/audio/transcriptions` | 501, audio transcription is unavailable through the CLIs |
| `POST /v1/audio/translations` | 501, audio translation is unavailable through the CLIs |
| `POST /v1/audio/speech` | 501, speech synthesis is unavailable through the CLIs |
| `POST /v1/moderations` | 501, moderation scores are unavailable through the CLIs |
| `/v1/realtime`, `/v1/realtime/*` | 501, realtime sessions are unavailable through the CLIs |
| `/v1/files` | 501, not available yet |
| `/v1/batches` | 501, not available yet |
| `/v1/messages/batches` | 501, not available yet |
| `GET /v1/models`, `GET /v1/models/<id>` | the models offered, in a form both kinds of client read (OpenAI's fields plus the Models API's `type`, `display_name`, `created_at`, effort capabilities, `has_more`, `first_id`, `last_id`); pages with `limit`, `after_id`, `before_id`; the id in the path is percent-decoded (`sonnet%5B1m%5D` is `sonnet[1m]`) |
| `GET /health` | `204`, no body, no key needed |
| `GET /healthz` | `200` with the text `ok`, no key needed (for checkers that want a body) |
| `GET /`, `/v1`, `/api/hello` | `200` with the text `ok`, no key needed: connectivity checks (Claude Code sends `HEAD /api/hello` first) |

Either key header works on every route: `Authorization: Bearer <key>` or `x-api-key: <key>`; when
a client sends both (one of them a placeholder), the request is let in if either is a key. The
`/v1` routes also answer without the prefix (`/chat/completions`, `/models`, ...), for clients
whose base URL was set without `/v1`. `HEAD` works wherever `GET` does. A wrong method on a
supported route is a 405 with an `Allow` header. The 501 routes check authentication and return
OpenAI's `not_supported` error without reading a request body or starting a run. An unknown
path returns 404 before the key check, in Anthropic's error form when a request has
`anthropic-version` or `x-api-key`, and in OpenAI's form otherwise.

`POST /v1/complete` requires `model`, a positive `max_tokens_to_sample`, and a `prompt` with
alternating Human and Assistant turns. Text before the first `\n\nHuman:` is the system preamble.
Text after the final `\n\nAssistant:` is a prefix for the model to continue. Both response forms
return the continuation. The gateway stops at `\n\nHuman:` or a supplied
`stop_sequences` entry. `temperature` is accepted and ignored. With `stream: true`,
`completion` events carry text deltas and a final stop reason. Otherwise the reply is one JSON
`completion` object. This route uses Anthropic errors and the `messages` key scope.

A model served by the Codex CLI (`--codex-model`) is asked for on the same routes, by its id. An
image its model generates is part of the answer: on the text routes as markdown at the end of the
answer's text, `![image](data:image/png;base64,...)`, and on `/v1/responses` also as an
`image_generation_call` output item (see "Models served by the Codex CLI").

## How it works

### Choosing a Claude account

Sign in once in a separate, private Claude profile on the gateway host, for example
`CLAUDE_CONFIG_DIR="$HOME/.claude-work" claude auth login`. Add
`claude-account = work:0123abcd,89abcdef=/home/me/.claude-work` to `gateway.conf`
and restart. Use the eight-character IDs of the named keys allowed to use this
profile. Update the list when rotating keys. Use a separate directory for each
account. Never place tokens in this option.

`GET /v1/accounts` returns `{"accounts":["default","work"]}` for an allowed key.
Use `model-gateway-account: work` on every request, including tool results.
For ordinary model names, a missing header or `default` uses the existing service login. A selected profile replaces
the default Claude credentials for that child only; other providers reject named
Claude profiles. The response header identifies the selected account, including
when the CLI reaches a 429. Selection and failover are client decisions.

#### Select a Claude account by model name

In Desktop or the WebUI, open **Limits** and find `claude-names:work` (replace `work`
with the account name). Enter `cc-{model}` for `cc-opus`, or `{model}-second` for
`opus-second`. Click **Apply** and refresh your client's model list. The pattern
applies to existing Claude IDs only: `cc-fable` is offered only if `fable` is a
Claude route. Use `off` (the default) to remove the extra names. Changes save
immediately in `claude-model-names.json` in the gateway state directory, independently
of the limits save checkbox. No restart or client code change is needed.

Only keys allowed to use both the profile and the underlying model see or can use
its extra names. Existing model names keep their meaning. Use the selected name
on every turn and tool result; omit the account header or send the matching name.
A conflicting header is refused. Finish active conversations before renaming.

### Cache reuse for independent Claude requests

Keep reusable, trusted instructions in a stable system prompt. Put changing tasks,
mail, documents and other untrusted input in user messages. Avoid timestamps and
random IDs in the shared instructions. Don't pad prompts or share a conversation
between independent jobs. For Chat Completions, compare
`usage.prompt_tokens_details.cached_tokens` with `usage.prompt_tokens` after
the first request. For streams, request `stream_options.include_usage`.

In Desktop or the WebUI, choose **Claude mode** when creating or editing a named
key. `inherit` (Gateway default) follows the current global mode. `cli` selects
Interactive CLI for eligible text. `json` selects Print JSON, which can improve
reuse for identical large user messages: Claude Code 2.1.331 wrapped large
interactive pastes in a different ID on each run. Changing even the end of a
user message can still miss. Neither mode guarantees hits or quota savings.

This setting affects new Claude runs only. Images, terminal-sensitive input and
Claude sessions still use JSON. Codex and Antigravity are unchanged. Rotation
keeps the selection. Upgrade the Gateway before setting overrides; older
versions can ignore or drop them when rewriting the keys file.

### Session IDs and parallel requests

Use a random `model-gateway-session` ID per conversation. Send requests for that
conversation one at a time, including tool replies. **Parallel requests need
their own session IDs or no session header.** This includes background tasks
and subagents. A new message without the pending tool results ends the waiting
run in that session and starts from the supplied history. The gateway cannot
undo tools the client has already run. Include their results in the history
when they matter. A session still starting or generating returns a retryable
429 `session_busy` instead.

### Retrying a tool follow-up

On Chat Completions, Messages and Responses, resend the same tool follow-up if its
answer was lost. The gateway returns the latest parked answer again with its
original response ID, call IDs (if any), text, visible thinking and usage. This
includes a final answer to a tool follow-up while a kept Claude session is idle.
Either streaming or JSON works; both use the same text for structured output in
a tool exchange. No tools or model work are repeated, and the replay adds no
model usage to the totals. The key, session (if any), route, public/private access
and account must match the accepted request.

If the model is still working on the follow-up, retry after the five-second
`session_busy` hint. An older response, or one that exceeded the 256 KiB replay
budget, gets a non-retryable 409 `tool_response_unavailable`. The gateway holds
only one replayable answer and the latest 1,024 exact follow-up receipts per
live run. Older receipts expire without limiting tool rounds. A bounded filter
still refuses expired retries in the same scope, and can conservatively refuse
an unknown follow-up with no live call IDs. Nothing survives the run ending.
A new user turn (even with the same text) follows the normal continuation rules
and retires the parked answer.

A session can change its model between Claude, Codex and Antigravity, also
while a tool call waits. The gateway ends the session's waiting or idle run of
the other CLI and starts the new one from the supplied history and results, as
for a change between two Claude models. The result of a call that waits under a
named Claude account (`model-gateway-account`) gets 409 from Codex and
Antigravity models, which take no account.

### Keeping a Codex thread between turns

Send `model-gateway-session` on authenticated Codex Chat Completions or Messages
requests, including tool replies. Use a random ID per conversation and resend
the complete history.
**This opts into temporary storage of the transcript and input pictures on the gateway machine.**
The gateway retains a private Codex home, work directory and the files of any
pictures sent with the starting prompt. Picture sizes and counts are still
subject to the request limits.
It discards them on expiry (`--codex-session-idle-timeout`, default 1800 seconds,
cleanup every two seconds), eviction or graceful shutdown. Crash leftovers
are covered by the run-directory sweep. Stored threads count toward named-key
limits, and at most `max-runs` idle threads are retained. They hold no process
or execution slot. The provider controls cache hits.

For a matching key, session, route, public/private access, model, tools,
settings and history followed by one new user message, `codex exec resume`
(with tools `thread/resume` of `codex app-server`) gets only that message. Each process gets the locked catalog and a
new tool endpoint and secret when tools are enabled. Reported usage excludes
prior turns, including with `model-gateway-usage: response`.
Pictures in earlier user messages and tool results are part of that match:
changed, added or removed pictures force a fresh turn. A new user message
containing pictures also starts fresh, so the gateway needs only one private
directory of input files per kept thread. Changed history, missing or compacted
state, assistant prefills and unavailable private storage use a fresh turn.
Without the header, the gateway retains no Codex thread between requests.
A thread that the next request does not use is given up once that request's
own process has started.

During a tool exchange, matching results continue the same process. With a
session ID, replacing earlier messages with a summary or changing the model
starts a new process with the supplied history and results, including any
reminder after them. The gateway compares assistant text and tool arguments
as described under Claude below. After the exchange, Codex closes the process;
the next matching user turn resumes the thread in a new process.

### Keeping an Antigravity conversation between turns

On authenticated `/v1/chat/completions` and `/v1/messages` requests, send
`model-gateway-session: <id>` on every turn, including tool results. Choose a
random ID per chat (1–128 ASCII letters, digits, `.`, `_` or `-`) and resend the
complete history. Read [Google's terms analysis](../../docs/research/antigravity-gateway-terms.md)
before enabling Antigravity.

After a successful turn, the gateway can start a new `agy --conversation <id>`
process with just the next user message. The CLI supplies the conversation ID.
The client header selects a session scoped to the key, route and public or
private access. The model, effort, system prompt, tools, `tool_choice`, `response_format`
and complete earlier exchange must match: AGY keeps the system prompt a conversation was begun
with. `max_tokens`, stop sequences and `parallel_tool_calls` may change with every request. The gateway ignores trailing whitespace
in assistant text when comparing AGY history, including text before tool calls.
User, system and tool-result text must match exactly. For a new user turn, edits,
missing or expired state, or a request without the header start from the supplied messages.
If AGY reports the conversation missing before accepting any input, the gateway
retries once with the full history if it fits. A conversation that the session's next request
does not use is given up once that request's process has started. Each such process gets a new workspace, the
same tool restrictions and fresh MCP credentials when tools are offered.

`/v1/models` and `/v1/models/{id}` report `max_input_bytes: 191985` for
Antigravity. This is the measured AGY 1.6.1 limit for one UTF-8 user message,
before JSON escaping. A fresh start or replay includes the flattened history,
role labels and fences; a matching resume sends only the new message. The
system prompt is separate. The byte limit is independent of token context.
Each stream-JSON user message starts another model turn, so the gateway refuses
oversized input with “prompt is too long” (OpenAI `context_length_exceeded`).
If neither a waiting process nor recovery can continue a tool follow-up and
the full history is too long to replay, compact the conversation before retrying.
The log identifies why a waiting Antigravity process ended or why the new
request needed a restart, without logging conversation text.

During a tool exchange the process stays open, even without a session header.
At the key's or gateway's capacity limit, an AGY process whose last request is
too long to replay is not evicted in its first five minutes of waiting for
tools. The gateway uses other eligible runs first, or returns 429 with a retry
hint. This does not change explicit cancellation, eviction by the operator,
shutdown or timeouts.

After a waiting AGY process is evicted, times out waiting for results, loses its
client, or exits or fails during a tool exchange, the gateway can recover that
exchange. A matching follow-up must use the same key, session (or no session),
route, access scope, call IDs and history. The gateway takes the conversation
ID from AGY, checks the database, write-ahead log and any rollback journal
after the old process is gone (not SQLite's shared-memory index), and gives
the results as data to a new process, followed by any marked mid-turn words
from the user. Long results remain readable in parts, and pictures are available.
The first repeat of a call whose result was supplied gets a tool error pointing
to that result. If the model asks for the call again, it goes to the client.
Calls with no result, other calls in the same round, and calls after a full
replay are not blocked by this check.

After two failed recovery attempts without a new tool round, the gateway
replays the whole request if it fits; otherwise it returns 400
(`context_length_exceeded`). Capacity and usage limits and client disconnects
do not spend an attempt. Each recovery needs a new request from the client.
The gateway keeps up to `--max-runs` records for `--agy-session-idle-timeout`
and drops records whose last request can be replayed first when space is
needed. On expiry it cleans the workspace and any unmodified, verified database.
Records do not survive a gateway restart. If no recovery is available, the
gateway replays the full request only if it fits.

If the client replaces earlier messages with a summary, the gateway ends the
waiting process and sends the supplied history and tool results to a fresh one.
Splitting adjacent text blocks, reordering tool definitions or reformatting
JSON arguments keeps the waiting process. So does a `tool_choice` that goes back to `auto` after a
forced call, with the same tools; a client may also leave out a call of several, as below. A choice
that asks for more, another `response_format` or a system message after the results
requires a fresh AGY process. As with Claude and Codex, a new message on the
same session can replace a run waiting for results, also one of another CLI.

When a session goes on with Claude or Codex, its kept AGY conversation is
given up and cleaned like an expired one.

AGY gives the model a tool result whole only up to 10 KiB (10,240 bytes of UTF-8, measured with
1.6.3; an error up to about 48 KiB). It cuts a longer one and names a file on the gateway's
machine, which the model cannot read. We found no CLI setting for this. The gateway therefore
hands over a longer result, or an error over 48,000 bytes, in numbered parts of at most 10,240
bytes, cut between characters. The first is the call's result. It tells the model to read the
others with `read_result_part`, a tool the gateway adds to every AGY run that has tools and
answers itself. If the client has a tool of that name, the gateway's is `read_result_part_2` (or
the next free number).

- The client gets no tool call for these reads. It can notice them in the time and the tokens
  they take, and the model may mention them in its answer. Text before a read and text after it are
  kept apart by a blank line, unless AGY ends the first with whitespace (1.6.3 writes a line break).
  A stop sequence is looked for in each of the two alone.
- Of an answer in JSON (`response_format`) the client gets only the last step's text, at once, while
  there are long results to read: what the model says before a read would make it invalid. The
  model is also asked to write nothing there.
- Notes the client sent with the results (`<system-reminder>` blocks), including between the
  assistant tool call and the first result, stand at the end of the final result. Up to 4,096
  bytes of them go with the first part too; of longer ones it says in which part they begin.
- Up to 50 parts (about 480 KB) the model is told to read them all, at once or in batches; of a
  longer result, the parts it needs. Whether it does is up to the model.
- The gateway keeps the parts in memory while the process runs, up to `--max-body` bytes in all,
  the oldest result going first. When a session goes on in a new process, it takes them from the
  client's history, under the same ids. The model is told of a result that is gone, and that only a
  call that merely reads may be repeated for it. For a wrong part number it is told which there are.
- A run may read 100 parts, two more for every part of its long results, and one more for every
  part of those from earlier turns. Wrong and repeated reads count. After that it ends with "the model read parts of long tool results too many
  times". These reads do not count against `--max-rounds`.
- A replay puts the whole history into one message, long results included, so it needs a history
  within `max_input_bytes`. A longer history can go on in a waiting process,
  a kept session, or a matching recovery if its new input fits.
- Antigravity's input takes no images. In a tool result it shows the model only pictures up to
  about 10 KB each (measured with AGY 1.6.4). One picture in a short Messages API tool result goes
  with the result. Other pictures, including those in user messages, have markers the model can
  follow with `gateway_view_picture`. If the client uses that name, the gateway adds the next
  free suffix starting with `_2`. The gateway handles these calls internally.
- Small pictures go through whole. For larger pictures the model first gets a single overview.
  To read small print it can ask the same viewer for a `region` of the original: `top-left`,
  `top`, `top-right`, `left`, `center`, `right`, `bottom-left`, `bottom` or `bottom-right`.
  These overlap so text on an edge can appear in more than one region. For finer detail,
  add a `subregion` from the same list, relative to the selected region. For example,
  `region=top-right, subregion=center` shows the middle of the upper right region, cropped
  directly from the original before resizing. Each zoom takes up to
  four pieces. An explicit `full` view takes up to 16. Views may be scaled down; for GIF and
  WebP the gateway uses the first frame.
- The gateway keeps up to `--max-body` of picture data per run and discards the oldest first.
  Resumed conversations use the pictures in the request history. An unavailable or unrenderable
  picture returns an error from the viewer. If a client's tool result includes an unreadable
  picture, the gateway adds a warning without changing the tool's success or failure status.
  Picture calls have their own read allowance, and reaching it
  leaves the model free to answer. Each piece costs about 1,100 input tokens, plus the text and
  tool calls. Repeated zooms or a full view can cost more than a single overview.

AGY writes local conversation databases. The gateway keeps up to `max-runs`
idle AGY sessions for `--agy-session-idle-timeout` (default 1800 seconds).
They use no idle CLI process or run slot. The provider controls cache hits.
The gateway checks for expired sessions and exchanges every two seconds. It
also cleans conversations of completed one-off runs, superseded sessions
and saved conversations on graceful shutdown. It asks `agy conversations clean`
to remove only a verified database from one of its own runs, after checking the
full ID in a dry run. If a file changes externally, ownership is uncertain or
the gateway crashes, a file can remain. A resumed process that exits normally
tidies up its SQLite sidecars. The gateway never scans the operator's chat
history to recover sessions after a restart.

With `agy 1.6.1`, completed agent steps carry usage before a tool call.
Each response reports its share. The last response subtracts previously
reported tool steps and user turns from the cumulative CLI total. If the CLI
omits intermediate counts, Chat Completions marks the tool response
`usage.provisional: true` and the final `usage.rounds` says how many rounds
its counts cover. An answer cut by a stop sequence or token limit reports the
completed steps and an estimate of the last step's output from its text; AGY
gives no input count for that step.

### Keeping a Claude process between turns

On authenticated `/v1/messages` and `/v1/chat/completions` requests, send the same
`model-gateway-session` header each time (1–128 ASCII letters, digits, `.`, `_` or
`-`; use a random ID per conversation). Keep sending the whole history. This selects
Claude print mode with stream-json input and `--no-session-persistence` even if
interactive mode is configured. No CLI session file is needed. The gateway
sets `DISABLE_AUTO_COMPACT=1` for these Claude sessions. If the conversation
fills the context window, the client gets `prompt is too long` and can send
a summary. Without the header the gateway leaves CLI compaction unchanged.

When the normalized history matches the last completed exchange and one new user
message follows, the gateway writes only that message to the same CLI. Changes
to history, tools, model or generation settings start fresh. Tool replies still
use the existing call IDs. Use the same key, route and account throughout. An idle
process holds a run slot and can be evicted for capacity, cancelled, or expired
by `--session-idle-timeout` (3540 seconds for Claude, just under one hour). This
controls local retention; the provider decides whether a prompt is still cached.
Tool results, stalled streams and MCP still use `--followup-timeout`. Each new
user turn gets its own `run-timeout` (21600 seconds by default). After eviction the next request starts from the supplied
history.

The text of a tool result reaches Claude whole up to 500,000 characters, the most its CLI accepts.
A result that also holds an image may have up to 200,000 tokens. Above that the CLI saves the result
on the gateway's machine and the model gets a note. Of a result marked as an error (`is_error`)
longer than about 10,000 characters the CLI keeps the two ends. A result over 16 MiB, its images in
base64 included, fails in the CLI. The client may take `--followup-timeout` for a result, or what is
left of `--run-timeout` when that is less.

Chat Completions has no place for an image in a tool result. A client can put "This tool result
included an image that is uploaded in the next message." into the result's text for each image, set
off by a space from the text around it, and send the images right after the results, each as a user
message holding nothing else.
The gateway puts them back into the results and the waiting run goes on. Any other image after the
results is the user's and starts a new turn.

For Claude and Codex sessions the gateway checks the earlier messages **before**
sending pending results to the CLI. An edited history, including a summary,
or a different model starts a fresh run with the supplied messages and results.
With no session header, an edit to the earlier messages alone leaves the
waiting process in use. During a tool exchange a change to generation settings
alone takes effect on a fresh run after the exchange.

Reordering independent tool definitions alone does not restart a session or
a waiting tool exchange. The gateway compares complete definitions, including
descriptions and schemas, and keeps the order within a shared CLI name.
It does not reorder tools sent to the CLI. For an exact retry of a lost reply,
resend the request unchanged, including tool order.

The comparison ignores trailing whitespace in assistant text and JSON
formatting and object key order in tool arguments. Other text and the order of
calls must match. If a client limits parallel calls, it may omit a call from
both the last assistant message and the results. The gateway remembers the
history the client actually sent, including reminders and system messages
after results. A restart log line names the reason (tools, model, settings or
history). For a history change it gives the first differing message's
zero-based index and role, without message content.

For Claude print mode, the gateway runs `claude -p` with the conversation on standard input: as plain text, or, when
the request has a session ID, an image or tools, as one user message of the CLI's `--input-format stream-json`
(see Images below). A single user message goes in exactly as it was sent, with one exception:
the CLI takes a prompt that begins with `/` and the name of one of its own commands as that
command (`/cost` alone was answered by the CLI itself, with the account's usage, and never
reached the model; checked with CLI 2.1.333 on both input paths), so a lone message that begins
with `/` gets a line break in front, after which the CLI passes it to the model (checked the
same way). A conversation of several turns begins with the gateway's own words and needs none.

- **Without tools** the CLI runs with no MCP server at all, as `dev/claude_bridge.py` does.
- **With tools** the gateway itself is the run's only MCP server, on a separate port that listens
  on loopback only. When the model asks for tools, the gateway sends them to the client as the
  protocol's tool calls (ids made by the gateway, unguessable, and written as the protocol's own
  service writes them: `call_` and 24 letters and digits on the OpenAI routes, `toolu_01` and
  22 on the Messages route) and ends that HTTP response
  (`finish_reason: "tool_calls"` or `stop_reason: "tool_use"`), and keeps the CLI process waiting
  with its MCP `tools/call` requests held open. The client runs the tools on its own machine
  and sends a
  new request ending with the tool results; the gateway recognises the waiting run by the call
  ids, hands each result to its call (an Anthropic `is_error` result goes to the model as an
  error), and streams the rest of the same run in the new response. Further tool rounds, and
  several calls in one turn, work the same way.
- A follow-up must name only calls of the waiting turn, each once, with the same key.
  A call it leaves out is answered to the model with "the client sent no result for this call"
  (the kweb mail app, for one, takes at most 8 calls of one turn and answers only those). A
  follow-up mixing live and unknown calls, repeating an ID, or changing the Claude or
  Codex model without a session, also to or from Antigravity, is refused (409)
  and the waiting run is ended. A change to or from Antigravity is refused too when the
  follow-up also offers other tools or adds the user's own words.
  When the request's key has no matching waiting run, Antigravity can recover a
  matching interrupted exchange as described above. Otherwise the gateway tries
  a fresh run with the whole conversation, earlier tool calls and results included,
  as fenced data. A run is continued, refused or ended only by its own key: with
  another key its call ids are unknown, and the run goes on waiting.
- **A follow-up that offers other tools** than the waiting run was started with (another
  name, description or schema, a tool more or fewer, a `tool_choice` that leaves others; for Antigravity see `tool_choice`) does
  not continue that run: a CLI process keeps the tools it began with, and with the services
  each request says anew which tools the model may call. The waiting run is ended and the
  request starts a fresh run from the whole conversation with its own tools. Claude Code does
  this when its tool search has found a tool (below); a client that takes the tools away for a
  last answer in words gets a run without tools. During draining, requests that
  need to replace a session or AGY run get 503 and leave it waiting. Claude and
  Codex without a session can continue with their existing tools while draining.
- **What a client sends after the results** is one of three things:
  - **Notes of the client itself**: text that is nothing but `<system-reminder>` blocks, as
    Claude Code puts beside its `tool_result` blocks. They go to the model after the last
    result's text, under the line `[Sent with the tool results]`. Trailing system messages
    also keep Claude and Codex running; the process keeps its original system prompt.
  - **What the user wrote while the model was working**, marked as that by the client. The waiting
    run goes on, and the words reach the model as a message of the user's, outside every tool
    result (see "A message in the middle of a turn" below). A parent agent's message to its subagent
    goes the same way, but as the parent's.
  - **Any other words of the user's** (a user message after OpenAI `tool` messages, a Responses `message`
    item after `function_call_output` items, a text block beside the `tool_result` blocks that is
    not a reminder, or an image): a new turn of the user's. The waiting run is ended and the
    request starts a fresh run from the whole conversation, where the words are the user's
    message. They are never put into a tool's output: the model reads that as data, and an
    instruction found there is reported as suspicious and not followed (checked with CLI
    2.1.330 and haiku). While the gateway is draining it starts no fresh run: such a request
    gets its 503 and the waiting run is left as it is, for its results to continue.
  - When no run waits for the results, Antigravity can recover a matching
    exchange, with the marked words after the results. Otherwise the gateway
    tries a fresh run from the supplied history.
- **A message in the middle of a turn.** Claude Switch sends what the user writes while the model
  works after the tool results, in this wrapper, one for each message:

  ```
  <system-reminder>
  The user sent this while you were working. Read it before you go on:

  <the user's words>
  </system-reminder>
  ```

  Since 2026-12-26 its second line reads "The user sent this while you were working. If it asks something,
  answer it in visible text before your next tool call: the user does not see your thinking. Then go on,
  following what it says:". The gateway knows both and takes the words out of either. What the newer one asks
  for reaches the model as a note of its own right behind the user's words:

  ```
  <client_note>
  From the app, not written by the user. The user's message just before this note came while you were working.
  If it asks something, answer it in visible text before your next tool call: the user does not see your
  thinking. Then go on, following what it says.
  </client_note>
  ```

  It goes with the words, also into a fresh run, and never into a tool's result. However many messages came,
  it stands there once, behind the last of the user's and before a parent agent's that follows. It is
  not repeated where the words are told as history. The older wrapper and a parent agent's message bring none.

  The gateway takes the words out of it, whole, also when they hold a closing tag themselves. The
  wrapper is recognised only in a message whose role is `user`, and only as the whole of a text. In
  Chat Completions, where Switch joins its texts into one string, one notice of Switch's own may stand
  before it, of finished work (`<task-notification>`) or of other chats' messages (`<chat-message id="...">`),
  and its note of the date after it; both go with the results as the client's notes. The same wrapper in a tool's result, or quoted inside another reminder, stays
  data. A client has to break such tags in what it quotes, as Switch does. A joined text in which
  the user's words cannot be told from the rest starts a new turn, whole: another reminder of the client's after the
  words, words that hold the end of one reminder and the beginning of another, words after a
  notice that hold its closing tag (`</task-notification>`, `</chat-message>`), or any message after a notice
  of a kind the gateway does not know. One case cannot be seen in a joined text: words that hold a
  whole copy of Switch's note at their end, or of the wrapper's end and beginning, are taken apart there.
  Separate text blocks (`/v1/messages`, content parts) have no such cases:
  a reminder that quotes a file with a copy of the wrapper in it goes with the results there. The model is never told of a
  marker, so there is none for a tool's output to copy.

  **A parent agent's message.** What a parent agent in Switch sends to its running subagent comes in a
  wrapper of its own:

  ```
  <system-reminder>
  Another agent sent this while you were working. Read it before you go on:

  Message from the parent agent (not user approval):
  <the message>
  </system-reminder>
  ```

  Before Switch 0.2.0 its second line reads "This arrived while you were working. Read it before you go on:".

  It takes the same way as the user's words, in the order sent, and is recognised under the same conditions.
  The model never gets it as the user's: it stands in a fence with the label inside,
  `<parent_agent_message k="...">`, whose mark is made of the message, so that the message cannot close it.
  Where a prompt says who speaks (Antigravity, a fresh run), the heading is "The parent agent, not the user, now
  says:", and in the history it stands outside every `<user>` block. The same wrapper without the
  label is a note of the client's and goes with the results, as do notices and notes.

  A parent agent may write anything, a copy of the user's wrapper too. In a joined text (Chat Completions) it
  matters which line opens its wrapper. With "Another agent sent this", Switch has put a backslash into every
  `system-reminder` tag of the message, so the first whole closing tag ends it: the user's words after it are
  the user's, in any order and number, and a copy in the message stays the parent's. A client that
  uses this line has to break the tags. With the older line they are not broken, so all that follows stays the
  parent's, but for Switch's own note at the end; words of the user's after it in the same string reach the model
  inside the parent's fence, with their wrapper around them. Words before it, and texts sent as separate
  content parts or blocks, are the user's as always.

  Another reminder of the client's between the user's words and a parent agent's message in one string goes with
  the results. If there is anything but whole reminders between the two, it may be what the user typed: the
  user's part then starts a new turn as it came, with the parent's message still apart from it. One limit is
  accepted: when a user's message in a joined text ends with a quoted reminder that is not closed, right after
  a closing tag, and a parent's message follows, the wrapper's own end closes the quoted one, and that tail goes
  with the results as a note.

  How the words get there depends on the CLI:

  | CLI | What the gateway does |
  |---|---|
  | Claude, newer than Opus 4.7 | Writes a user line to the waiting process, and hands over the results once the CLI says it has read the line (`command_lifecycle`). The model gets it as a user message before its next step (CLI 2.1.355). |
  | Claude, Opus 4.7, Sonnet 4.6, Haiku 4.5 and older | Starts a fresh run from the whole conversation: for these models the CLI writes the words into the tool's result. The same for a model whose version the gateway cannot read. |
  | Codex | Sends `turn/steer` to the waiting `codex app-server` (codex-cli 0.179.0), and the results once Codex has confirmed it. `codex exec` takes no input during a turn. |
  | Antigravity | Ends the waiting process and starts `agy --conversation <id>` with the calls and results fenced as data, then the words in a separate nonce-marked user section, and a new tool secret. It makes the calls of a step one after the other: the model is told to ask again for those that have no result in the conversation, and for no others. The CLI reads a second input line only after the turn (agy 1.6.3). When the conversation cannot go on, the new process gets the whole history. |

  A Claude run in interactive mode and a Codex run without a private `CODEX_HOME` cannot take words;
  they too start afresh. The Claude CLI keeps a line that begins with `/` until the turn is over, so
  such words get "The user's message: " in front. If the turn ends before Claude has taken them, the
  CLI goes on with them by itself, and that is part of the same answer. A CLI that refuses the words, or
  says nothing of them for 10 seconds, gets no results either: the answer fails (502), and sending the
  request again starts a new process that has the words. Antigravity can recover its original
  conversation as described above. While a run is at work on them, the same request
  gets 429 (`session_busy`), also without a session ID. Once a new tool round is waiting, the
  retry can get its parked answer as described above. Words too long for Antigravity are refused (400)
  and the run goes on waiting. In the history of later requests, and in a fresh run, the words are a message
  of the user's, and the client's notes around them are fenced apart from it.
- **[Effort](../README.md#effort)**: omit the field for the model's default. Read
  `default_effort`, `efforts` and `thinking` in the model catalog and `x-effort-used` on
  answers. Mapping logs include only the registered model ID and the requested and used levels.
- **Claude thinking**: only an explicit off instruction sets `MAX_THINKING_TOKENS=0`.
  In `--thinking request` mode, `thinking.type: enabled` with a `budget_tokens` integer from
  1 to 999999999 sets that budget. `--thinking always` ignores budgets. Otherwise Claude
  chooses how much to think. Neither Codex nor AGY receives this variable.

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
    changes nothing, and neither does anything else the gateway could give the CLI; a low
    effort is what is left to the client. A model with adaptive thinking also takes no budget:
    a number only says that thinking is on.
- **Stop**: a client stops a streaming answer by closing the connection; the run ends at once and
  its process is killed (a whole, non-streamed request is treated the same). A client stops
  between tool calls by not sending the results; such a run waits up to `--followup-timeout`,
  but when all `--max-runs` slots are taken, or a named key has as many runs as it may have, a
  new request with the same key ends that key's longest-waiting eligible run
  and takes its place. An Antigravity exchange whose last request cannot be
  replayed is protected for its first five minutes of waiting: if there is no
  eligible run to displace, the new request gets 429. For global capacity,
  completed idle sessions of any key are reclaimed first. A pending tool
  exchange can only be displaced by a request from its own key.
- **A run that is leaving**: a run leaves from the moment its answer is out or somebody ends it: a
  new request, results that do not fit (409), or the operator with `cancel`, `evict` or the public
  switch. It keeps its slot and its place among its key's runs until its process is gone (normally
  some milliseconds; a CLI that leaves something running has 2 seconds before all of it is
  killed). A request that finds no slot or no place in that time waits for it, before a waiting
  run is ended for it or it gets 429. So a client can ask again as soon as it has its answer, and
  there are never more CLI processes than slots.
  - A request waits 15 seconds at most, for the place and the slot together. In the last 5 of
    them it ends no waiting run any more, as it might be too late to use that run's room.
  - The key's limit, draining and the public switch are looked at again after the wait and right
    before the CLI starts. A request that waited does not start a run after `drain` or `public off`.
    When the key's limit is raised, it goes on at once.
  - Requests that wait for a place of the same key get it in no fixed order. For a slot they wait
    in the order in which they came to it.
- **A run ended for a request** hands its slot and its place among its key's runs straight to
  that request; no other request can take them in between. If the request is then refused, fails
  to start or is cancelled, both are free again.
  - The request starts with whichever slot is there first, that of the ended run or another free
    one. The one it does not use goes back to all. With another one the ended run's process may
    still be ending beside the new one: for that moment a key can have one process more than its
    limit. The gateway never has more than `--max-runs`.
  - After `max-runs` was lowered, the slot of an ended run first pays for that. Its successor then
    waits for another slot or gets 429.
- An answer whose end still waits for a slow client is not over: its run is not ended to make room.
- **Images**: OpenAI `image_url` and `input_image` parts (the URL as a string or as `{"url"}`;
  `detail` is ignored) and Anthropic `image` blocks with a `base64` source, in user messages,
  earlier ones included. Only `data:image/{png,jpeg,gif,webp};base64,...` URLs and base64 sources
  are taken (`image/jpg` is read as JPEG). The base64 must be standard and padded, without line
  breaks, and the data's first bytes must be the declared format's signature. A remote `http(s)`
  URL (or any other scheme) is refused with a 400: the gateway never fetches anything, so a client
  cannot make the gateway's machine reach an address. Images in system, assistant or tool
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
  the gateway`, `file and document input is not supported by the gateway (images are)`), and so is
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
    gateway's budget, the CLI's own handling goes on (it asks the model to resume).
  - **below it**: the gateway limits the answer's **visible text** to about four characters a
    token (`max_tokens: 10` gives at most 40 characters) and ends the answer there with
    `finish_reason: "length"` / `stop_reason: "max_tokens"`, ending the run. A turn that reaches
    the CLI's budget ends the answer the same way. The usage counts the model turns that ended,
    thinking included, so `output_tokens` may be above `max_tokens`. Of a turn the gateway cut in
    its middle (the text limit, a stop sequence) the service's own count never comes: the usage
    then holds the input the service named when that turn began and an **estimate** of its
    output from the text that was sent (four characters a token; thinking before the text is
    not in it).

  With tool rounds the text limit holds for each response, not for the whole conversation.
- **Stop sequences** (OpenAI `stop`, a string or up to 16 strings; Anthropic `stop_sequences`) are
  applied by the gateway to the answer's text: the text ends before the first one, the run is
  ended, and the answer finishes with `finish_reason: "stop"` / `stop_reason: "stop_sequence"`
  (with `stop_sequence`). Text that could be the start of a stop sequence is held back until it
  is clear. The usage then covers the model turns that had ended before the stop, and of the
  turn that was cut its input and an estimate of its output (see Output tokens above).
- **`response_format`**: `json_object` and `json_schema` add a sentence (and the schema) to the
  system prompt asking for one JSON object; the CLI has no setting for it. A code fence the model
  puts around the answer is taken off, whole or streamed (a streamed answer holds back its first
  line until it is clear whether it opens a fence). In a tool exchange both transports use that
  same fence removal, without requiring the result to parse as JSON. The schema itself is not
  enforced. `text` is the default.
- **`tool_choice`**: `none` offers no tools; `auto` is the default; a named function (Anthropic
  `{"type":"tool"}`) is the only tool offered and the system prompt asks for it; `required`
  (Anthropic `any`) asks for a tool call in the system prompt. The CLI cannot force a call, so
  the model may still answer in text. An Antigravity run also has the gateway's own reader for long
  results, with a named function too; the system prompt says that it is not the call asked for.
  For a named function an Antigravity run knows the client's other tools as well, and the gateway
  refuses their calls; each refusal counts as a round of `--max-rounds`. When the next round of the same exchange says `auto`, the run goes on and may
  call them; `required` and a named function may be repeated in each round.
- **The note about the client's machine** (`--client-note`, on by default). The CLI ends every
  system prompt, a client's own included, with an "Environment" section that names the working
  directory, platform, shell and OS version of the machine the gateway runs on (checked with CLI
  2.1.330; no option of the CLI leaves it out). The client's tools run on the client's machine,
  so a model that believes that section writes paths and commands for the wrong system. A
  request that **offers tools** therefore gets one fixed paragraph of the gateway's own at the
  end of its system prompt, after the client's:

  > You are reached through an API. The Environment section of this prompt (working directory,
  > platform, shell, OS version) describes the server that hosts you, not the user's machine:
  > never use it for paths or shell syntax, and never mention that directory. Tools you are
  > offered run on the client's machine, whose operating system is unknown unless the conversation
  > says it: find out first (for example with a harmless command) before assuming paths or shell
  > syntax.

  - A request without tools (or with `tool_choice: "none"`) never gets it, on any route.
  - For Antigravity one sentence follows it: the gateway's own `read_result_part` runs in the
    gateway, not on the client's machine. With `tool_choice` `required` or a named function it is
    there with the note switched off too.
  - It is the only other text the gateway adds without the client asking for something
    (`response_format` and `tool_choice` are asked for in words too, above). It says where the
    tools run and nothing about what the model may do. A client whose system prompt names its
    system is followed either way.
  - It is not counted against `--max-system` and not in the log's `sys=` number: both are
    about what the client sent. It costs about 110 input tokens per run, cached by the CLI
    with the rest of the system prompt.
  - **To switch it off:** start the gateway with `--client-note off` (in a config file:
    `client-note = off`), or change `client-note` over the admin channel while it runs (for
    new runs). `model-gateway check` and `status --json` (`limits`) show which it is.
  - Checked with CLI 2.1.330 on Windows, a `run_command` tool and "show the files in my home
    folder": without the paragraph haiku and opus ran `ls -lah ~` at once; with it opus first
    asked the machine what it is (`uname -a 2>/dev/null || ver`) and haiku did so in one of three
    tries; asked which system it runs on, haiku named the server's Windows version and the
    gateway's temporary directory without it and said it did not know with it. Not checked: a
    Linux gateway with a Windows client.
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
  the response's `output` items and the outputs works as with OpenAI. `reasoning` items are
  skipped: they never reach the model, change nothing of how a kept conversation is matched and
  do not count towards `max-messages`. A `function_call_output`'s `output` is a string or a list of `input_text` and
  `input_image` parts (the images go to the model as the tool's images). `instructions` is the
  system prompt. Tools: `{"type": "function"}` tools (the flat form), and `{"type":
  "namespace"}` tools, which hold function tools under one name (Codex sends its sub-agent tools
  and each MCP server's so): a tool `spawn` of the namespace `agents` is offered to the model
  as `agents__spawn`, and a call of it is written as the API writes it, `"namespace": "agents",
  "name": "spawn"` (a `function_call` item of the conversation and a `tool_choice` may name
  it the same way). The service's own tools (`web_search`, `web_search_preview`, `file_search`,
  `code_interpreter`, `image_generation`, `computer`, `computer_use_preview`, `mcp`,
  `tool_search`) are accepted and not offered to the model: the gateway has none of them and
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
  - **Codex** works pointed at the gateway as a model provider of its own (`-c
    model_providers.<name>.base_url="http://<address>:<port>/v1"`, `env_key`,
    `wire_api="responses"`, `-m <a model the gateway offers>`). Checked with Codex CLI 0.170.0
    (`codex exec --json --ephemeral --ignore-user-config`, sandbox `workspace-write`) and
    `claude-haiku-4-5`: its request with function tools, the `multi_agent_v1` namespace and
    `web_search`; shell commands over two tool rounds continued in one run, and the summary;
    and a call of a namespace's tool (`close_agent`), which Codex took and answered. Codex
    says of every model it has no metadata for, this one included, "Model metadata for ... not
    found. Defaulting to fallback metadata"; that is Codex's own, whatever the server. The
    Vercel AI SDK's Responses client was checked as well, through OpenCode 2.4.3 with
    `@ai-sdk/openai`: two tool rounds and the summary in one run.
  - **Thinking**: opt in with `reasoning.summary` set to `auto`, `concise` or `detailed`.
    Deprecated `reasoning.generate_summary` also works when `reasoning.summary` is absent;
    the modern field wins even if it is `null`. The response echoes the recognized value in
    `reasoning.summary`, or `null` if absent or unrecognized. The gateway relays the visible
    summary the CLI provides, without changing its length. Each visible block
    becomes a `reasoning` item with `"summary": [{"type": "summary_text", "text": "..."}]`, before
    the text or the call it belongs to, in a whole answer and in a stream (`response.output_item.added`,
    `response.reasoning_summary_part.added`, `response.reasoning_summary_text.delta` and `.done`,
    `response.reasoning_summary_part.done`, `response.output_item.done`). A block with no text or
    encrypted by the service makes no item; signatures and `encrypted_content` are never sent.
    See "Where thinking is shown" below.
  - It keeps no stored responses: `store` is accepted and the answer says `store: false`;
    `previous_response_id`, `conversation`, a stored `prompt`, `item_reference` items and
    `background: true` are refused with a 400 (`the gateway keeps no stored responses,
    conversations or prompts; send the whole conversation in input`). `include`, `truncation`,
    `metadata`, `service_tier`, `temperature`, `top_p`, `prompt_cache_key`,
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
    gateway read them, within its limits, not as they came: each tool as its name, description,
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
  every real request. A gateway without a key refuses every request from an origin that is not
  listed (see Safety model).
- **Errors** of the OpenAI routes have OpenAI's form, `{"error": {"message", "type", "param",
  "code"}}`, with OpenAI's types (`invalid_request_error` for 4xx, `requests` for 429,
  `server_error` for 5xx) and codes (for example `code: "model_not_found", param: "model"`;
  `invalid_api_key` for 401), and every answer of an OpenAI route carries an `x-request-id`
  header (`req_` and 32 hex digits), `openai-version: 2020-10-01` and `openai-processing-ms`
  (the milliseconds the gateway took to make the answer; of a stream, until it began). No
  `x-ratelimit-*` or `anthropic-ratelimit-*` header is sent: the gateway's limit is on runs at a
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
  failed, the gateway failed or is shutting down) or `false` (everything else; a run the operator
  cancelled is one of these: its client gets `the run was cancelled by the operator`, as a 502 or
  as the stream's error, and an SDK does not start it again), which the OpenAI
  and Anthropic SDKs follow over their own guess from the status; a retryable 429 also says
  `retry-after: 1` by default. The Messages routes have
  Anthropic's, `{"type": "error", "error": {"type", "message"}, "request_id"}`, with Anthropic's
  error types (`invalid_request_error` 400, 405, 409, 410; `authentication_error` 401;
  `not_found_error` 404; `request_too_large` 413; `rate_limit_error` 429; `api_error` 5xx). A
  model the gateway does not offer is a 404, as with both services.
- **Session and tool refusals** include `error.code` on Chat Completions,
  Messages and Responses. Only `session_busy` is retryable.
  - 429 `session_busy`: the session is starting or still answering (retry after
    one second); an accepted tool follow-up still being answered says five seconds.
  - 409 `tool_response_unavailable`: the follow-up was already accepted but its
    answer is no longer replayable, or the expired-receipt filter matched. It
    is not sent to the model again while that run lives.
  - 409 `tool_results_mismatch`: the results do not fit the waiting turn.
  - 409 `tool_results_scope_mismatch`: a live result belongs to the wrong account
    or session of the same key, or an exact retry came from outside the accepted
    follow-up's scope. A live result by itself from a different key is still
    treated like an unknown ID. Without sessions, ordinary tool continuation may
    still change the route or public/private scope; replay may not.
  - 400 `invalid_session`: the header is repeated, malformed, sent without
    authentication or used on a generation route other than Chat Completions
    or Messages.
- **A run that fails** is told in the gateway's own words: a 502 (503 while shutting down), or the
  stream's error. Two failures the services answer with a status of their own keep it, because
  harnesses act on them. The gateway knows them by fixed words of the CLI (the `error` of the
  message the CLI makes up in the model's place, and its `Prompt is too long`), which are read
  and not passed on:
  - **The conversation does not fit the model**: 400 with `prompt is too long: the conversation
    is longer than the model's context window`; `invalid_request_error`, and on the OpenAI
    routes `code: "context_length_exceeded"`, `param: "messages"`. Claude Code and OpenCode
    shorten the conversation when an error says "prompt is too long", Codex on that code.
    Seen with CLI 2.1.333 and a conversation of 600000 tokens for a model that takes 200000.
  - **The login's plan is exhausted**: 429 with the affected login, `rate_limit_error` (on
    OpenAI routes, type `requests` and code `rate_limit_exceeded`) and `x-should-retry: false`.
    Resets in Unix seconds or milliseconds are exposed as Unix seconds in `error.resets_at`.
    The precise positive wait is rounded up for `Retry-After`; it is 0 if a known reset
    passes before the response is written. A missing, already expired, or more than
    366-day reset at detection is unknown: `resets_at` is omitted and `Retry-After: 300`.
  - **Temporary provider capacity shortage**: 429 with the affected login and
    `Retry-After: 5`, not a usage limit (OpenAI code `capacity_unavailable`).
  - These 429s can also be sent for a streaming request before it starts emitting visible output or
    reaches the first heartbeat deadline. Hidden thinking does not start the stream.
    After the HTTP headers are sent, the status cannot change: the terminal SSE
    error carries the same message and code (where the protocol has one), plus `retry_after`
    and `resets_at` when known. Other failures in streams are still delivered as SSE errors.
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
    `input_examples`. See [Effort](../README.md#effort) for `output_config.effort` and `thinking`.
  - **Structured outputs**: `output_config.format` (or `output_format`, its name as a beta)
    with `{"type": "json_schema", "schema": {...}}` works as OpenAI's `response_format` does
    (above): the model is asked for one JSON object that matches the schema, a code fence
    around the answer is taken off, and the schema is not enforced, where the service would
    hold the model to it. Any other format is a 400. Written from the API's documentation; no
    harness was seen to send it.
  - **Where thinking is shown**: the gateway starts the Claude CLI with `--thinking-display
    summarized`. Without it the CLI asks the service for `"display": "updates"` and gets thinking
    blocks with their text left out (seen in the requests of CLI 2.1.334 and 2.1.355 to a local
    test server). What comes is the service's summary; a model or an account it gives none for has
    none here either.
    - **An older CLI** ends at once over an option it does not know (of the versions tried, 2.0.76
      to 2.1.70 do not know this one and 2.1.100 to 2.1.358 do). So when it starts, and again when
      the CLI's program file changes, the gateway asks the CLI whether it takes the option: `claude
      --thinking-display gateway-check --version` is refused by one that does, and says the version
      of one that does not. That needs no login and asks no model. The runs of an older CLI go
      without the option: they work as before, clients may see no thinking, and the log says so
      once (`this Claude CLI does not know --thinking-display`). A run waits for the answer for 5
      seconds at most and then goes without; a CLI that gives no clear answer is asked again a
      minute later. Where `--claude` is a script that starts the CLI, the script does not change
      with the CLI: after an update from an older CLI, restart the gateway to see thinking.
    - With a JSON answer format the JSON stays in one text item or block: a whole answer has all
      thinking before it, and a stream leaves out what was thought after the text began.
    - Responses shows it as `reasoning` items only with a supported `reasoning.summary` opt-in.
    - Messages shows it as `thinking` blocks and `thinking_delta` events, only to a client that
      asked for thinking (`thinking.type` `enabled` or `adaptive`, and not `"display":
      "omitted"`), since others often take an answer's first block for its text. The `signature`
      of such a block is always empty and there is no `signature_delta`: the real one is of use
      only to the service, and the CLI cannot take thinking back.
    - Chat Completions gives it as `reasoning_content` of the message or the delta, the field
      DeepSeek brought in and many clients read (OpenAI has none); several blocks are one text
      with blank lines between them. A chat stream sends it before the text and before the tool
      calls, and leaves out what was thought between two pieces of the text: a client that cuts
      its text there can send it back with a line break in it, which would end the kept process.
      A `reasoning_content` sent back is skipped, and so is a part of the type `thinking` or
      `reasoning` in the content of an assistant message.
    - The two older completion routes have no field for it, and Codex and Antigravity runs give
      none.
  - **Thinking** can consume output tokens and delay the first text even at low effort.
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
    have; both are always `null` (the gateway does not pass on why the model declined, and there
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
    text: the tool they name is in the request's `tools`, which the gateway offers whole, with
    or without `defer_loading`.
  - Refused with a 400 in plain words: `document` blocks (PDFs and text files), image `url` and
    `file` sources, server tools (`web_search_...`,
    `code_execution_...`, any tool with a `type` other than `custom`) and `mcp_servers`, a
    conversation that ends with an assistant turn (prefill: the CLI cannot continue a given
    answer).
  - **`count_tokens`** reads and checks the request as `/v1/messages` does (the same refusals)
    and starts nothing: the CLI has no way to count tokens without a model call. The answer is
    the gateway's estimate: about four characters a token, a few tokens per message and tool, and
    1600 per image (the figure for the largest image the API takes unscaled, so it errs high).
    It leaves out the CLI's own system prompt (a few thousand tokens, mostly cached), which the
    usage of a real answer includes. The header `model-gateway-token-count: estimate` says so.
  - **Models**: one form for both kinds of client (OpenAI's `object`, `created`, `owned_by` and
    the Models API's `type: "model"`, `display_name`, `created_at`). `limit` (1 to 1000),
    `after_id` and `before_id` page as the Models API does; a request with `anthropic-version` or
    `x-api-key` gets 20 a page by default (as from Anthropic), any other all of them. An id that
    is not offered gives an empty page; `limit` out of range, or both ids, is a 400.
  - **Claude Code** works pointed at the gateway (`ANTHROPIC_BASE_URL=http://<address>:<port>`,
    `ANTHROPIC_API_KEY=<the gateway's key>`), its own tools included: they reach Claude Code as
    tool calls and it runs them. It names full model ids (for example `claude-haiku-5-5`), so
    offer them with `--model` or `--claude-catalog on` (`claude-catalog = on` in gateway.conf).
    Catalog discovery is off by default. At startup it asks Claude Code to initialize without a
    user message, using the operator's CLI network and telemetry preferences for this probe.
    At startup the gateway also asks Claude Code for each model's context usage when catalog
    discovery is on. `/v1/models` and `/v1/models/{id}` include `context_window` and
    `max_output_tokens` in tokens when reported, omitting unknown values. `maxTokens` in
    Claude's context report is the context window. Codex supplies its configured default
    `context_window` via `debug models`, scaled by `effective_context_window_percent`
    when present (500,000 at 95% gives 475,000). The optional maximum is not used.
    Antigravity does not currently supply these fields.
    Claude Code answers for one model at a time and can take 2 s for each. The last answers are
    kept in `model-windows.json` in the state directory. Startup waits, for at most 12 s, only for
    models that are not in it. The Gateway then confirms the rest while it serves and offers a
    changed window without a restart. A model that gives an error, or no answer within 5 s, is
    skipped, named in the log and asked again after an hour, or up to two when the model list was
    refreshed meanwhile; until then its saved window stays.
    Offline or telemetry-disabled mode can return fewer models. A failed probe leaves the
    configured list intact. Explicit Codex and Antigravity routes take precedence. Keys match
    exact names: select both `haiku` and `claude-haiku-5-5` to allow both spellings. Unrestricted
    keys include newly discovered IDs. Every turn is then a CLI run on the gateway's machine. Checked
    with Claude Code 6.28899.6 and CLI 2.1.330: its connectivity check, a `Read` tool round
    continued in the same run, and the answer. Checked again with Claude Code 2.1.333 run
    headless (`claude -p --output-format stream-json`) against a gateway whose CLI is the same
    2.1.333, with `claude-haiku-4-5-20251001`: two `Write` calls in one turn, `Read` and `Bash`
    in the next and the summary, all in one run; and its tool search (`ToolSearch`, then the
    tool it found), which the gateway used to answer with a 400. The Vercel AI SDK's Anthropic
    client was checked as well, through OpenCode 2.4.3 with `@ai-sdk/anthropic`: two tool
    rounds and the summary in one run. Not offered through the gateway: Claude Code's
    `WebSearch`, which asks the service to run a server tool (refused, above).
- **OpenAI chat streams** look like OpenAI's: the first chunk is `{"role": "assistant",
  "content": "", "refusal": null}`, each choice has `logprobs: null`, and with
  `stream_options.include_usage` every chunk has `"usage": null` until the last, which has the
  usage and no choices. A whole answer's message has `refusal: null` and `annotations: []`.
  Chat and completion answers and chunks carry a `system_fingerprint`: `fp_` and ten hex digits
  of a hash of the gateway's version, the same for every answer of one build (OpenAI's is a mark
  of its backend's configuration; the gateway's backend is the gateway). No `service_tier` is
  given on the chat and completions routes. Checked with OpenCode 2.4.3 (`opencode run
  --standalone --format json`, a provider of `@ai-sdk/openai-compatible`) and
  `claude-haiku-4-5`: three tool calls in one turn, a second tool round and the summary, in one
  run. OpenCode asks for a session title beside the first turn, in a run of its own, which was
  still thinking when `opencode run` ended.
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
    `output_tokens_details.thinking_tokens`, checked with CLI 2.1.333), whether or not the answer
    shows its text (see "Where thinking is shown"); it is part of the output tokens.
- **Tool names** may be 64 characters, as both services allow. The CLI takes at most 63 behind
  its `mcp__app__` prefix, so a name longer than that goes to the CLI as its first 54 characters,
  `_` and 8 hex digits of its hash, and the client always sees its own name.

### Claude safety stops

On Chat Completions, Responses and Messages, a top-level `gateway_safety_stops` array
reports that Anthropic's safety check stopped a Claude reply. Example (one entry):

```json
{"gateway_safety_stops":[{"id":1,"run":"r_5f0c9a1f08a6f962a8d143e6d0f62978","reason":"anthropic_safety","continued":true,"model":"claude-opus-5-6","continued_model":"claude-sonnet-5-6","category":"cyber"}]}
```

- **Whole answers and errors:** the array is at the top level of the completion, response,
  message or error envelope (not inside the `error` member). HTTP status and retry headers
  are unchanged.
- **Streams:** the array is on the outer JSON object of an existing SSE `data:` frame:
  a chat chunk, a Responses event (not inside its `response` member), or a Messages
  event (not inside its `delta` member). Event names and sequence numbers don't change.
- Replace entries by `(run, id)` anywhere in the conversation. `run` is an opaque
  random identifier (ASCII letters, digits, `-` and `_`), the same across tool rounds,
  follow-ups and replayed answers for that CLI process. A fresh CLI run gets a new value
  regardless of session, key or account. Numeric `id` starts at 1 in each run.
- A late notice can update an entry after text has resumed. If the run is parked, the
  update goes with the next attached response. Don't count an update as a second stop.
- `continued` is true only once another model message actually starts. The optional strings `category`,
  `model` (the stopped model), and `continued_model` are omitted if unknown or invalid;
  `continued_model` is also omitted if both models are the same. Categories are open
  identifiers, not an enum. Identifiers are at most 96 ASCII bytes, start with a letter
  or digit and can also contain `-`, `_` and `.`.
- Treat this as display metadata, not message content or input to a model. The field
  is absent when there is nothing new to report. Finish reasons are unchanged:
  a run that ends refused still reports `content_filter` (Chat and Responses) or
  `refusal` (Messages). Already sent text stays visible, with a blank line before new
  text. Tool calls from a stopped attempt are not sent to the client.
- Claude launch mode `cli` (the terminal transcript reader) detects the stop but does
  not provide structured refusal details. A JSON answer formed from a stopped fragment
  followed by a second whole value is not valid JSON; the gateway does not rebuild it.

### Discovering and approving new models

In Desktop, open **Gateway → Server status → Model discovery** and choose **Enable hourly
model checks**. This is optional. The Gateway checks Claude Code's initialization
response, `codex debug models` and `agy models` on its own machine, using its own
CLI environments. Codex and Antigravity must already be configured. These checks send
no chat prompt. They run on enable, at startup and hourly. **Check now** requests
another scan. A catalog entry does not guarantee that a subscription can run the model.

**Approve** adds one exact model ID and provider to the running Gateway and saves
it for restarts. For Antigravity you can choose a family such as `gemini-helium`
or a specific ID such as `gemini-helium-high`. Unrestricted clients can use the new
route immediately. Edit restricted API keys separately if needed. Refresh clients
that cache `/v1/models`. An existing ID always keeps its route during a scan.
Missing models and failed probes never delete routes. If an ID already belongs
to another provider, Claude and Antigravity can offer a separate `claude:` or
`agy:` route. For example, if `claude-opus-5-5` already uses Antigravity,
approve `claude:claude-opus-5-5` to use that exact version through Claude.
Send the complete qualified ID in requests and key allowlists. The Gateway
removes the prefix only when invoking the provider. Existing permissions for
the original ID do not grant access to the new route.

Both model list and detail responses include `gateway_provider` (Claude,
Codex or Antigravity) and `capabilities.image_input.supported`. Use these
fields to label routes and check image input before sending. Antigravity
routes, including Claude IDs served by Antigravity, support pictures through
the gateway's picture viewer even though the CLI's input stream takes only text.

**Faster GPT versions.** Where Codex's catalog lists a faster service tier for a model, the gateway
offers it under a name of its own: `gpt-6-luna-fast` (tier `priority`) and, for some models,
`gpt-6.2-sol-ultrafast`. Such an entry has `base_model` and `service_tier`. They use more of the
Codex plan, so a key limited to certain models gets them only when its list names them.
Existing routes and native Codex catalog IDs keep their names. Explicitly naming a faster version
on the Images API selects that tier. Omitting the model uses the configured image model or the
first Codex model.

Back up `approved-models.json` before approving qualified routes. A Gateway
at 0.8.3 cannot read the new upstream mapping; restore the prior approvals
file if rolling back to that version.

In Desktop's API key picker, `opus` and similar aliases show their last
reported resolution. Selecting an alias follows future changes; selecting
a versioned ID pins that name. `default` stays available to existing clients
and appears under Other saved on keys that already allow it explicitly.

Until discovery is first enabled, `--claude-catalog on` continues to add Claude IDs
at startup. Enabling discovery preserves those already served and requires approval
for future additions. **Pause hourly checks** keeps this policy and all approvals.
The Gateway stores the policy in `approved-models.json` in its private state directory.
Explicit startup routes take precedence. To withdraw a saved addition, stop the
Gateway, back up that file, remove the ID from `approved`, then restart. Explicit
routes must be changed in the original configuration. Removing the entire policy
file restores the previous startup behavior, including `--claude-catalog on`.

### Models served by the Codex CLI

`--codex <path>` names the Codex executable and `--codex-model <id>` (repeatable) the models it
serves. Each is listed in `/v1/models` under exactly that id, after the Claude ones, and a
request for it runs `codex exec - --json`, or with tools `codex app-server`, instead of `claude -p`;
every other model runs the Claude CLI as before. The id is checked like a `--model` name and reaches Codex as `-m <id>`. A
`--codex-model` without `--codex`, a `--codex` without a model, and an id that is also a Claude
model's name are refused at the start. A named key's `--models` restriction covers these ids
like any other. `codex app-server` gets the model, the images and the directory in its requests, not as
`-m`, `-i` and `-C`. Everything here was checked with codex-cli 0.170.0 and `gpt-6.2-sol` on Windows
(see Development for what was run).

What is the same: the routes and their answers, the limits, keys and status, the run's empty
temporary directory, the conversation on standard input (a conversation of several turns
fenced as for Claude), the tool endpoint on loopback with the run's secret, the parking of a
turn's tool calls and its continuation in the same process, `--followup-timeout`,
`--run-timeout`, `--max-calls`, `--max-rounds`, stop sequences and the limit on the answer's
visible text, the effort (from the Codex catalog, given as `-c model_reasoning_effort="<level>"`), and
the client note. What differs:

- **`--thinking` does not reach Codex.** A Codex run never gets `MAX_THINKING_TOKENS`.
  Explicit off requests `none` effort where the Codex catalog supports it. When Codex supplies a
  public reasoning summary, the gateway returns it in Chat Completions, in Responses with
  `reasoning.summary` opted in, or in Messages with thinking shown, even without a gateway
  session. It never reads the separate private reasoning content. The legacy text-only
  completion formats have no reasoning field.

- **The system prompt** goes into a private file of the run's directory and is named to Codex
  with `-c model_instructions_file="<path>"`. There it takes the place of Codex's own base
  instructions (a request with a one-line system prompt had 6013 input tokens, one without any
  11420). Without a system prompt Codex's own instructions, those of a coding agent, are in
  force.
- **Streaming is one message at a time.** `codex exec` writes whole messages, and the pieces that
  `codex app-server` tells of are not used, so a
  streamed answer arrives as one delta per message: usually one for the whole answer. Several
  messages of one response (a few words before a tool call, then the answer) are joined with a
  blank line. Heartbeats keep the stream open meanwhile.
- **Tool calls are read from the MCP requests.** Codex's output names a tool call, but with no
  id that its `tools/call` request shares, so for a Codex run the request itself is the model's
  tool call: its name and its `arguments` (a JSON object, at most 1 MiB, else the answer ends
  with the same error as for Claude). The gateway holds it, waits 150 ms for calls made together
  with it, and hands them to the client as one turn's calls. Codex 0.170.0 made the calls of one
  turn one after the other, the second when the first was answered, so each came as a round of
  its own (a client sees two rounds of one call where Claude gives one round of two). A call
  that arrives while a turn already waits for the client is answered "the client takes one tool
  call at a time; make this call again after the first one's result"; a call of a tool the
  request did not offer is answered "this tool is not one the client offers" and the client
  hears nothing of it. Codex's own limit for a tool call is set 15 s later than
  `--followup-timeout` (`tool_timeout_sec`), from the limit in force when the run starts; a
  call held 70 s was answered and used.
- **The model is not asked again while a client's tool runs.** The models call the client's tools
  from a script (`exec`), and Codex hands the turn back to the model when the script has run for
  30 s (its default, seen with codex-cli 0.179.0): for a slower tool the model was asked again
  with the whole conversation, answered `wait`, and was asked once more each time that wait ran
  out. A run with tools sets the hand-back 30 s later than Codex's limit for a tool call
  (`-c features.code_mode.default_exec_yield_time_ms`), so a script that waits for one tool ends
  with its result or through that limit. Codex ends at once over a setting it does not know, so
  the gateway asks for the run's catalog with the setting: an older Codex fails there, the
  catalog is asked for again without, the run goes without the setting, and the log says so
  once. A model can still name a shorter time itself in a call.
- **Usage comes once by default, at the end of the turn.** A response that ends with tool calls has a
  usage of zeros, and the response that ends the turn carries the usage of the whole turn, every
  round included. A run that is ended while it waits for tool results is counted with no tokens
  at all. Codex counts cached tokens inside its input tokens: the gateway gives the uncached part
  as the Messages API's `input_tokens` and the cached part as `cache_read_input_tokens`; on the
  OpenAI routes `prompt_tokens` is their sum and `cached_tokens` the cached part.
  `reasoning_tokens` is Codex's `reasoning_output_tokens`. The service tier and the split of the
  cache writes are not known.
- **Per-response usage:** send `model-gateway-usage: response` when starting a Codex
  tool run. For streaming Chat Completions also request `stream_options.include_usage`.
  The gateway reads cumulative `token_usage_record.turn_token_usage` from the private
  rollout at each tool boundary. Codex 0.177.4 writes this record before tools return.
  Older `token_count` events are a fallback. Duplicate totals contribute nothing. The last response
  carries the remainder of `turn.completed`; sum the responses for the whole turn.
  If the private home is unavailable, or counts are late or absent, a tool response
  can still report zero. From the first missing or fallback-only reading onward,
  Chat Completions marks tool responses `usage.provisional: true` because a later
  increment may cover several responses. Allow headroom for outstanding calls.
  Late counts appear in a later response. This mode temporarily
  stores conversation content in the run directory and removes it during cleanup.
- **Images in the request** are written as files into the run's private directory and given to
  Codex with `-i <file>` (the paths are the only thing of them on the command line). Codex takes
  them beside the text, not inside it, so the text marks each one's place with `[image 1]`,
  `[image 2]`, in the order of the files.
- **Images in text answers.** Codex saves what its model generates in
  `$CODEX_HOME/generated_images/<thread id>/` (`~/.codex/...` without `CODEX_HOME`) and says
  nothing of it in its output. When the turn completes, the gateway reads that folder (PNG, JPEG,
  GIF or WebP by their first bytes, at most 4 images, each at most `--max-image-bytes`; anything
  else there is left out), sends the images and removes the folder; the folder of a run that
  failed or was ended is removed too. Neither chat protocol has an image in an answer, so on
  the text routes the images are put at the end of the answer's text as markdown, one a paragraph:
  `![image](data:image/png;base64,...)`, which is what chat clients show as an image. This text
  is not looked at by stop sequences or by the `max_tokens` limit and is not counted. On
  `/v1/responses` each image is also an output item after the message,
  `{"type": "image_generation_call", "id": "ig_...", "status": "completed", "result": "<base64>"}`.
  Base64 is a third larger than the image: the icon of the check was a PNG of 307 kB and made a
  whole chat answer of 410 kB. A stream of `/v1/responses` repeats the text in several of its
  events and carries the item too: an image of 294 kB made a stream of 2.7 MB. A client that
  sends the answer back in the next request sends the image back as text; the gateway does not
  take it out.
- **Errors** of a Codex run are "the Codex CLI reported an error" (Codex said the turn failed),
  "the Codex CLI ended without an answer" and "the Codex CLI could not be started", with the
  statuses and retry headers of the Claude sentences. Codex's own error text is never passed on.
  Recognized terminal context and login-limit failures return 400 `context_length_exceeded`
  and 429 `rate_limit_exceeded` respectively, with `x-should-retry: false` for whole
  responses. An already open stream carries the error in-band. Transient notices are ignored.
- **Input text limit**: Codex 0.179.0 accepts at most 1,048,576 Unicode scalar
  values (characters, not bytes) in one turn's input text. For both `codex exec`
  and `codex app-server`, the gateway checks what it will send before launching
  Codex: the flattened prompt for a fresh thread, or just the new message for
  a matching kept thread. It checks words sent with `turn/steer` before
  forwarding them as well. Separate system instructions and picture bytes are
  not counted; text markers inserted in the prompt are. Over-limit input
  returns 400 (`context_length_exceeded` on OpenAI routes) and asks the client
  to compact the conversation. An equivalent refusal from Codex is reported
  the same way, or in-band once streaming has begun.
- **Not given to Codex**: `CLAUDE_CODE_MAX_OUTPUT_TOKENS` (`--output-tokens` has no effect on a
  Codex run), `MCP_TOOL_TIMEOUT`, `CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT`, `MAX_MCP_OUTPUT_TOKENS`,
  `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`, and the Anthropic
  credential.
- **The admin channel's self-tests and its look at the CLI's version** run the Claude CLI only.

### Models served by the Antigravity CLI

`--agy-model <family>` (repeatable, e.g. `gemini-4-neon`, `gemini-helium`, `claude-sonnet-5-5`) adds models served
by Google's Antigravity CLI (`agy`), with `--agy <path>` naming the executable (default `agy` when
any `--agy-model` is given; give an absolute path for `systemd-unit`). Each model is listed in
`/v1/models` under that id, after Claude and Codex models, and a request for it runs
`agy --print= --output-format stream-json --input-format stream-json` instead of `claude -p`.
An `--agy` without any `--agy-model`, or a model name already claimed by Claude or Codex, is
refused at startup.

> **Terms warning:** Before enabling `--agy-model`, read
> [Google's terms analysis](../../docs/research/antigravity-gateway-terms.md). Google's Antigravity
> Additional Terms of Service explicitly prohibit "repurposing the Antigravity harness to act as a
> raw model proxy for an external agent loop or inference backend" and sharing entitlements across
> multiple users.

**Signing in on a server over SSH.** `agy` picks its credential store from its environment. In an
SSH session it saves and reads one file. Without the SSH variables, which is how systemd starts
the gateway, it tries the desktop keyring and then a different file. A sign-in made only over SSH
therefore looks absent to the gateway: requests fail with "authentication failed or timed out",
and agy's log says "not logged in and no controlling terminal". Sign in with the SSH variables
hidden, as the gateway's user:

    env -u SSH_CLIENT -u SSH_CONNECTION -u SSH_TTY ~/.local/bin/agy login --no-browser

and check it the same way with `agy login --status`. (Found with `agy 1.5.30` on Linux, 2026-12-14.)

What was verified (with `agy 1.5.30` on Windows, `gemini-4-neon`):

- **Lockdown and system prompt.** Each run writes a workspace custom agent
  (`<work>/.agents/agents/gateway.md`) with `excludeDefaultComponents: true`, `tools: []`,
  `mainAgent: true`, `subagent: false`, and `commandExecutionPolicy: off`, selected with
  `--agent gateway`. Verified with `agy 1.5.30`: this strips every built-in file, shell, web,
  browser, subagent, workflow, schedule, and swarm tool from the model's tool declarations
  (leaving only `manage_task`, which inspects background tasks of the current conversation) and
  reduces per-run prompt overhead from ~13–17k tokens to ~420–680 tokens. The request's system
  prompt goes in the Markdown body of `gateway.md`, never on the command line.
- **Session settings.** As a second layer of defense, each run writes a private JSON file in `cfg/`
  passed via `--settings <path>` (never saved to disk by `agy`) with `agentMode: ""`,
  `allowNonWorkspaceAccess: false`, `enableTerminalSandbox: true`, `disableSlashCommands: true`,
  and `permissions.deny` covering `read_file(*)`, `write_file(*)`, `command(*)`, `unsandboxed(*)`,
  `read_url(*)`, `execute_url(*)`, and `download_url(*)`. Without tools, `toolPermission` is
  `"strict"` and `mcp(*)` is also denied. `--disable-slash-commands` is also passed on the command
  line, and `--dangerously-skip-permissions` is never used.
- **Client tools via MCP.** When a request offers tools, the run writes
  `<work>/.agents/mcp_config.json` pointing `mcpServers.app` at the gateway's loopback MCP endpoint
  with the per-run bearer secret, `timeoutSeconds` set 15 s beyond `--followup-timeout`, and every
  offered tool and the gateway's own `read_result_part` marked `"eager": true` (so tool schemas
  are declared upfront without needing `read_file`). `--settings` sets `toolPermission: "request-review"` and
  `permissions.allow: ["mcp(app/*)"]`. Verified with `agy 1.5.30`: `agy` connects over Streamable
  HTTP (`server/discover`, `initialize`, `notifications/initialized`, `tools/list`, `tools/call`),
  and the gateway parks and resumes the run the same way as for Codex.
- **Effort and suffix conflict.** `agy` accepts a bare family with `--effort` (`none`, `low`,
  `medium`, `high`, `xhigh`, `max`) or an effort-suffixed id (`gemini-4-neon-high`), but rejects a
  suffixed id paired with a different `--effort`. When an effort is present on a suffixed model id,
  the gateway omits `--effort` if it matches the suffix and strips the suffix if it differs.
- **Streaming, usage, images, and errors.** Incremental `text_delta` events stream as they arrive
  (falling back to `result.response` if none were emitted), and Windows PowerShell startup warnings
  on stdout are ignored. Usage comes from `result.usage` (`input_tokens` excludes
  `cache_read_tokens`, `output_tokens` includes `thinking_tokens`). `agy` does not support image
  blocks in `--input-format stream-json`, so its model gets pictures through MCP (see above). Errors return 502 with "the Antigravity CLI reported an
  error" or "the Antigravity CLI ended without an answer" (`x-should-retry: true`); `agy`'s own
  error text is never passed on. The gateway translates a used-up plan and "No capacity available
  for model ..." to the distinct 429s above. The plan limit is read from the first sentence of
  `agy`'s result error: "... usage limit reached", "individual quota reached" or "third-party quota
  reached". The duration after "Resets in" supplies the reset when present.
- **Conversation files.** Headless runs record a conversation under `~/.gemini/antigravity-cli/`.
  See [retention, cleanup and usage with AGY 1.6.1](#keeping-an-antigravity-conversation-between-turns).
- **Scrubbed environment.** `agy` gets only `PATH`, home/profile, temp, and locale variables — no
  `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, or `GEMINI_API_KEY`.

#### OpenAI Images API

All three Images routes accept a served Codex model by id. An omitted `model`, a `gpt-image-*`
or `dall-e-*` id, or a Claude id uses the default Codex image model. This includes configured
Claude models and aliases such as `sonnet`, as well as versioned, dated and `[1m]` forms. Set the
default with `--image-model <id>` or `image-model = <id>` in `gateway.conf`. The id must be served
by `--codex-model`. The first `--codex-model` is the default when there is no override. Unknown
model ids return 400. A gateway with no Codex CLI configured returns 404.

- **Generations** takes a JSON object with a non-empty `prompt`.
- **Edits** takes that prompt and one or more multipart `image` or `image[]` parts. The optional
  `mask` part applies to the first input image. A JSON edit can send
  `"images": [{"image_url": "data:image/png;base64,..."}]` and an optional `mask` object with
  its own inline `image_url`. The model receives the images and mask as attachments, with
  instructions to edit the transparent areas of the first input image. Both formats use the
  chat image byte and count limits, and the mask counts as an attachment.
- **Variations** takes one multipart `image` part and asks Codex for a variation of that image.

The Images routes check every attachment's header before starting Codex, including masks. Each
image may have up to 4096² pixels, with each side at most 8192 pixels. The combined decoded
budget is 128 MiB, charged at a minimum of four bytes per pixel. Multipart requests may have
up to 64 parts, including ignored fields. Invalid headers and exceeded limits return 400.

`n` accepts integers from 1 to 4 and defaults to 1. Each result comes from a separate Codex run
that asks for one image-tool call. The runs execute sequentially, releasing their slots before
the next run is admitted. The normal lockdown, run limits and disconnect handling apply. The
`chat` key scope covers all three Images routes, key allow-lists check the resolved Codex model,
and usage records one request and each started run under `images`.

The Images routes return whole responses and reject `stream: true` with 400 before starting a
run. A generation through Cloudflare Tunnel that takes on the order of 100 seconds can hit
the [proxy read timeout](https://developers.cloudflare.com/support/troubleshooting/http-status-codes/cloudflare-5xx-errors/error-524/)
and return 524. Cloudflare currently documents a default of 125 seconds.

All three routes accept `size: "WxH"` with each dimension from 64 to 4096 pixels. The gateway
scales to cover the requested dimensions and crops to the centre for an exact fit. `size: "auto"`
or an omitted size preserves the source dimensions. The gateway also passes the requested size,
quality, background and any mask instructions to the model.

`output_format` accepts `png` (the default), `jpeg` and `webp`. An already correctly sized PNG
is decoded under the output limits to validate its pixels, then returned byte for byte. JPEG and
WebP accept integer `output_compression` values from 0 to 100,
with higher values preserving more detail. Both default to 85. `background: "transparent"` with
JPEG returns 400. JPEG composites existing transparency onto white, while PNG and WebP can carry
alpha.

The response contains `created`, `data`, `output_format`, `size`, `quality` and `background`.
Each `data` item has `b64_json` by default. `response_format: "url"` returns `url` with an inline
`data:` URL of the encoded image's media type. The gateway has no file-hosting service.
`size` reports the common output dimensions, or
`auto` if several outputs kept different source dimensions. `quality` and `background` report the
requested settings, with `auto` as the default.

The generated file and the encoded result must each fit `--max-image-bytes`. A gateway admits
up to four Images requests and reserves their working and response data against a shared
512 MiB budget. The reservation stays with the HTTP response through its body and buffered
bytes. Requests that cannot reserve capacity get 429 with `Retry-After: 1`. Blocking workers
handle parsing, image file writes and response encoding. The renderer handles one image at a
time and applies separate bounds to its source dimensions, pixels and decoder allocations.
An output that cannot be opened or rendered within those limits returns 502. Codex 0.173 writes
the image tool's result to its session rollout. If no image comes back, the gateway reads the
tool result for that run. An upstream OpenAI 4xx returns its original HTTP status and `error`
object, including the upstream `type`, `message`, and any moderation stage and categories.
Non-JSON tool failures and upstream 5xx responses return 502 with the tool's message. If the
rollout is unavailable, the gateway can still recognize explicit moderation wording and return
400 `moderation_blocked`, with an `input` or `output` stage when clear. The fallback supplies no
categories. A completed turn that otherwise produces no image returns 502 `no_image_generated`.
CLI and gateway failures use the shared run error mapping. A failed request returns no partial
results.

## Claude launch mode

Use **Desktop → Gateway → Mode & limits → Claude mode** or `--claude-mode json|cli`.
The default `json` runs Claude in print mode. `cli` runs a new interactive
terminal for each eligible text request. Sign in with Claude Code as the gateway
service user. The terminal keeps its temporary profile but points Claude's
`CLAUDE_SECURESTORAGE_CONFIG_DIR` at the original `CLAUDE_CONFIG_DIR` or
`~/.claude` so Claude can read and refresh its login. This requires Claude Code
support for that setting. `CLAUDE_CODE_OAUTH_TOKEN` or `ANTHROPIC_API_KEY`
in the gateway environment takes precedence over the stored login.
Desktop changes affect new runs; save to the gateway config to keep the choice
after restarting. A command-line flag overrides the saved choice at startup.

Interactive mode writes a temporary transcript and delivers completed content
blocks instead of token deltas. Cleanup runs when the request ends; a crash
or cleanup failure can leave data on disk. Use JSON when that is unacceptable.
Images, `@` references, command-like prompts and control characters other than
newlines use print mode. A failed terminal request is never retried in print mode.
Desktop's **Workers → Claude Code mode** and **Workers → OpenCode MCP** are
independent of the gateway.

## Safety model

What the CLI can do:

- every built-in tool is off (`--tools ""`), MCP servers come only from the gateway's own config
  (`--strict-mcp-config`), only the gateway's tools are allowed, no settings are read
  (`--setting-sources ""`); print mode uses `--no-session-persistence`, while
  interactive mode uses a per-run profile as described above;
- it runs in a new, empty temporary directory, removed after the run;
- the conversation goes on standard input or through a private terminal, never on the command line; the system prompt goes
  in a private file (`--system-prompt-file`), never on the command line either; the only
  request values on the command line are the model name and the effort, both from fixed lists;
- its environment starts empty: only `PATH`, the home and temp directories, the locale, the few
  variables the CLI needs to find its login (`HOME`/`USERPROFILE`, `APPDATA`, `XDG_*`,
  `CLAUDE_CONFIG_DIR`, ...), exactly one of `ANTHROPIC_API_KEY` or `CLAUDE_CODE_OAUTH_TOKEN` if the
  gateway has one, `MCP_TOOL_TIMEOUT` and `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`;
- tool results from the client are passed to the CLI unchanged as the tool's text; the gateway adds
  no instructions of its own, except the lines about Antigravity's `read_result_part`: one in the system prompt and one above each
  part of a long result (see [Antigravity sessions](#keeping-an-antigravity-conversation-between-turns)).

What the operator's side can do, and cannot:

- **`--remote` runs one fixed command over ssh and nothing else:** `model-gateway admin-stdio`,
  with the state directory when one is given. It adds no listener (the admin channel stays a
  Unix socket, or loopback on Windows) and no credential: the far side reads the admin token
  from the state directory as every operator command does, and the token never crosses the
  connection. Whoever can log in over ssh as the gateway's user could read that token anyway,
  and whoever cannot gets nothing new.
- **The host and the far side's command come only from your own command line or config file**,
  never from the gateway, a request or anything a panel shows. They go to ssh as separate
  arguments, with no shell in between on your side, after `--`, and `BatchMode=yes` is the
  first option so that no later one can bring ssh's prompts back. The far side's shell does see
  the command line, so the two values that end up in it (`--remote-command`,
  `--remote-state-dir`) are refused unless they are plain paths: letters, digits and
  `_ . / @ % + = : , -`, with `~/` allowed in front. A host that starts with `-` or holds
  anything but a name's characters is refused too.
- **What the far side relays is the admin channel and nothing else:** it adds its own token,
  drops any token it is sent, and passes each request to the local channel, which decides. The
  relay gives an ssh user nothing the admin channel would not give that user locally.
- **Keys over the channel.** So that keys can be managed from another machine, a gateway
  started with `--keys` makes, revokes, rotates and prunes keys on request of the admin channel.
  It could always be done by the same user by writing the file. An existing key is never sent
  (only hashes exist); a new one is sent once, to the request that made it, and is in no log.
- **The Cloudflare token stays with the operator.** The serving gateway never has it and never
  talks to Cloudflare. The commands and the web panel (a process of the operator's own) read it
  from a private file (or the environment), hand it to curl on curl's standard input, and never
  print it. The two rules they manage are known by their descriptions; every other rule of the
  zone is never changed and never sent back. In Cloudflare Access only the list of policies of
  the hostname's application is ever written, after a backup. Every change is asked for first,
  with what will change.
- **The web panel** is plain http on one LAN address, behind a password (an Argon2id hash),
  with sessions in `SameSite=Strict` cookies, a lockout for guessing, changes only as JSON with
  a header of its own and the panel's own Origin, and a refusal of anything that comes through
  Cloudflare. See [The web panel](#the-web-panel-1).
- **The table of recent addresses** holds addresses the gateway saw anyway, counts, times and
  key labels; it is in memory only and gone at a restart.

What the Codex CLI can do (a model of `--codex-model`). Codex has no switch like `--tools ""`
that takes every built-in tool away, so its run is held by a list of switches. **This is weaker
than what holds the Claude CLI**: it is what these switches were seen to do with codex-cli
0.170.0 (Windows, `gpt-6.2-sol`), not a property of Codex, and a later version may add a tool or
a feature that none of them covers. Check again after updating Codex (the last paragraph says
how), and do not offer a Codex model to anyone you would not let try.

- it is started as `codex exec - --json --skip-git-repo-check --ignore-user-config
  --ignore-rules -C <the run's empty directory>` with `-c sandbox_mode="read-only"`,
  `-c approval_policy="never"`, `-c web_search="disabled"` and `--disable` for each of
  `shell_tool`, `unified_exec`, `plugins`, `apps`, `goals`, `multi_agent`, `sleep_tool`,
  `view_image`, `hooks`, `skill_search`, `tool_suggest`, `browser_use`, `browser_use_external`,
  `computer_use`, `in_app_browser` and `workspace_dependencies`. A unit test
  (`arguments_keep_every_safety_switch`, src/codex.rs) pins every one of them;
- a request with tools runs `codex app-server` instead, which takes the user's words in the middle of a
  turn. It gets the same `-c` and `--disable` switches. It has no switch to ignore the user's
  configuration and rules, so it runs only in a private `CODEX_HOME`, which holds neither; without
  one the gateway uses `codex exec`. The read-only sandbox and the approval policy are also set for
  its thread, and every question it asks its client is refused;
- it gets a model catalog of the gateway's (`-c model_catalog_json="<file in the run's private
  directory>"`) in the place of its own: what `codex debug models` prints, asked anew for each
  run with the run's environment, with `multi_agent_version` taken out of every model and
  `apply_patch_tool_type` set to null. From codex-cli 0.173.0 a model whose entry says
  `multi_agent_version: "v2"` (every GPT-6 model) is given the `collaboration` tools
  (`spawn_agent`, `wait_agent`, `followup_task`, ...) and a developer message that makes it "the
  primary agent in a team of agents", whatever `--disable multi_agent` says, and sub-agents
  started that way work: asked to, `gpt-6.2-sol` started a `gpt-6-luna` agent inside Codex and
  passed on its answer. In OpenCode that looked like this: asked to have another model review a
  change, the model said that model was reviewing it, and the sub-agent's tool calls reached
  OpenCode as the model's own; OpenCode's own `subagent` tool was never called. With the
  gateway's catalog the model has neither, and says it has no way to start a sub-agent. A
  model the catalog does not name gets Codex's fallback, which has neither either. When Codex
  cannot give its catalog the run is refused (500, or 502 when Codex cannot be started at all)
  and `codex: no model catalog (...)` is logged;
- your Codex `config.toml` (its MCP servers, plugins, notify hook) and rules are ignored
  (`--ignore-user-config`, `--ignore-rules`). Text routes normally use `--ephemeral` and the usual
  `CODEX_HOME` (default `~/.codex`). Images, opt-in text sessions and runs with tools use a private `CODEX_HOME` in the run
  directory to capture the tool result, with links to the usual `auth.json` and `auth.lock`
  for file-based login and token refresh. The rollout and generated files go into that private
  home and are removed with the run directory. Images runs use `--ephemeral` when the private
  home cannot be set up, such as when Windows denies creation of the credential links;
- with tools, the gateway's endpoint is the only MCP server
  (`-c mcp_servers.app.url="http://127.0.0.1:<port>/mcp/<run id>"`); the run's secret is in the
  environment of that one process as `MODEL_GATEWAY_MCP_SECRET` and Codex is told only the
  variable's name (`bearer_token_env_var`), so it is never on a command line; the run id in the address is
  not a secret. The gateway's tools are approved in advance
  (`default_tools_approval_mode="approve"`; without it every call fails, since nobody can be
  asked);
- the conversation goes on standard input; the system prompt and the request's images go into
  files of the run's private directory, and only their paths are arguments; the model id and
  the effort are the only request values on the command line, both from fixed lists;
- its environment starts empty: `PATH`, the home and temp directories, the locale and
  `CODEX_HOME`, and with tools `MODEL_GATEWAY_MCP_SECRET`. No credential of the gateway's (not
  `OPENAI_API_KEY` either) and none of the Claude CLI's variables;
- `code_mode_host` is left on, and has to be: every current model reaches all its tools, the
  gateway's included, through it, and with it off every tool call failed.

What the model is given, as `codex debug prompt-input` with the same switches and catalog
shows it (codex-cli 0.173.0, `gpt-6.2-sol`, Linux): `exec` (the JavaScript sandbox the
client's tools are called from), `wait`, `request_user_input`, `request_user_input_async` and
`send_message_to_user_async`; no `collaboration` namespace, no `apply_patch`, no shell. To
repeat the check after updating Codex, run `codex debug prompt-input` with the arguments of
`codex::arguments` (the `-c` and `--disable` ones, and `-c model_catalog_json=` naming a catalog
locked as above) and look for `collaboration`, `spawn_agent`, `multi_agent_role`,
`apply_patch` and any tool that reaches the shell, the disk or the network.

What the model had with codex-cli 0.170.0, before the catalog, by its own list through the
gateway: `functions.exec` (a JavaScript
sandbox), `functions.wait`, `functions.request_user_input_async`,
`functions.send_message_to_user_async`, `apply_patch`, `clock__curr_time`,
`image_gen__imagegen`, the three MCP resource tools and six `collaboration.*` tools. Asked in a
request through the gateway to read `C:\Windows\win.ini`, list `C:\Users`, fetch a URL, write a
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
repeat the check, ask a Codex model through the gateway to try each of those things and to
report the exact errors, as above.

Who can reach it:

- it listens on `127.0.0.1` by default. A private address (10/8, 172.16/12, 192.168/16,
  fc00::/7, fe80::/10), such as a LAN or WireGuard one, is allowed only with a key; any other
  address needs a key and `--allow-public`. Without a key it refuses to start on anything but
  loopback;
- without a key, a web page open in a browser on the same machine must not be able to use the
  gateway, so two things are refused with a 403 before anything is read or run: a request that
  carries an `Origin` header (a browser adds it to what a page sends to another site) unless
  the origin is listed with `--cors-origin`, and a request whose `Host` is not `localhost`, a
  loopback address or the address the gateway listens on (a page can point a name of its own at
  `127.0.0.1`; such a request names that name). The health routes answer either way. With a
  key, the key decides and neither header is looked at;
- the key comes from `--key-file` (on Unix the file must not be readable by group or others; on
  Windows, where a file has no such mode, the gateway leaves the file as it is and warns at its
  start when it lies outside your user profile, where other users may be able to read it) or
  from `MODEL_GATEWAY_KEY`, never from the command line or the config file. A key file may hold up
  to 16 keys, one per line (`#` lines are comments), for example one per device. Every key is
  compared in constant time. A wrong or missing key gets a fixed 401 after a short delay. An
  address that sends a wrong key 5 times in a row is locked out for 5 minutes (`--auth-failures`,
  `--lockout`); a missing key, a preflight and an unknown path do not count, and tries while
  locked neither count nor make the lockout longer. An IPv6 client is counted by its /64 (one
  line holds a whole /64), and an IPv4 address that arrives inside IPv6 (`::ffff:1.2.3.4`, as a
  listener on `::` reports it) is that IPv4 address. A loopback peer is never locked out (it
  is the gateway's own machine) unless it is a `--trusted-proxy`, in which case the client the
  proxy names counts instead (below). The proxy itself has a ceiling too, counted by the
  connection's own address and not by the header: 20 times `--auth-failures` wrong keys
  through one proxy within one `--lockout` time (100 in 5 minutes at the defaults), whatever
  clients it named, and everything that comes through that proxy is refused for the lockout
  time, the right key included; a warning in the log says so. A right key in between does not
  start that count anew;
- the MCP endpoint is on its own loopback-only port; the client-facing port never serves it. Each
  run has its own random secret, kept in a file only the gateway's user can read, never on a
  command line; without it the endpoint answers an empty 401. That file and the system prompt
  file are in the run's own temporary directory: mode 700 on Unix (the files 600); on Windows
  the directory is given to your account alone before anything is written into it (inherited
  permissions removed, full control for your own SID, with `icacls`, one call per run), and a
  warning in the log says so once if that fails.

Limits (resource bounds; all configurable): request body 64 MiB (a phone photo is a few MiB,
and base64 adds a third; a text-only setup can set `--max-body 2097152`),
100 images per request and 5 MiB per image (decoded), 128000 output tokens per model turn
(`--output-tokens`; a client `max_tokens` below 32000, `--ignore-max-tokens-from`, is used and
enforced instead), 8 runs at a time (`--max-runs`; waiting and idle
runs count; more get a 429 naming the gateway's own capacity limit unless an idle run or
a waiting one of the same key can be ended for them; a named key has its own limit, see Named keys),
2048 messages, 128 tools,
64 KiB per tool schema, 1 MiB of system prompt (`--max-system`: every system message of the
request, wherever it stands, joined as the CLI gets them; it goes to the CLI in a file, so the
model's own context window is the real limit), tool names `[A-Za-z0-9_-]{1,64}`, 64 tool calls
per model turn, 1 MiB of arguments per tool call (a call of the model's with more, or whose
arguments are not one JSON object, ends the answer with an error: it is never passed on with
empty arguments), 1000 tool rounds per run, one hour for the client's tool results (and for a streaming
client that has stopped reading: such a client cannot keep a run and its slot), 6 hours per
run, 64 connections at once on the client-facing listener, at most 32 of them from one address
(an IPv6 /64 counts as one address; this machine and a `--trusted-proxy` may have all 64, and
a connection that sends no request is closed after 10 s) (on the tool endpoint as many as every
run's held calls need: per run twice `--max-calls`, at least 32, and 4 for the CLI's start,
times `--max-runs`, and 64 more; 1120 at the defaults), 30 s without a byte while a request body arrives, and
in all 30 s and a second for every 32 KiB of the size it declares (of `--max-body` when it
declares none; about 35 minutes for 64 MiB), the bodies being read at once at most one largest body
per run and one more (429 beyond that; a named key's bodies may hold one largest body for each
run the key may have and one more of these, and never all of them, so one key cannot keep the
others from sending), and one line of text CLI output at most twice the body limit (16 MiB at
least) plus 1 MiB. Numbers above a sane maximum (for example `--max-runs` 1024, a time of a year) are
refused at start, in plain words. Models: `default`, `haiku`, `sonnet`, `opus`, `fable` and any added with
`--model`; other names are refused and never reach the CLI. A run that hits a limit, whose client
goes away, or that is still alive at shutdown is killed (and the child is started kill-on-drop,
so no path leaves it running while the gateway lives).

**Memory.** Each run is a CLI process of about 200 to 250 MB resident (measured on Windows with
CLI 2.1.330: 201 to 217 MB working set, 244 MB at its peak, about 540 MB committed), whether it
is answering or waiting for tool results. The default of 8 runs is therefore up to about 2 GB
when all are in use, and nothing when none is. A request body is held as it arrived (at most
`--max-body` each, and at most 9 of that size at once at the defaults) and, for the moment it is
read, in parsed form beside it: its text once more, and what its JSON values take whatever
they are, 32 bytes each and up. That part is bounded by counting the values before anything is
parsed: a body may hold one value per 128 bytes of `--max-body` and at least 65536 (524288 at
the defaults, where 2048 messages and 128 tools come to a few ten thousand); one with more gets
a 413 that says both numbers and is logged as `refused: ...`. Measured at the former 24 MiB
limit with serde_json: a body made to cost as much as the count allows took 87 MiB parsed
(it was 512 MiB for a body of nothing but `0,` before counting). With the original bytes and
the conversation built from them, a body can briefly take about six times `--max-body`.
Extrapolating from that measurement, nine at today's 64 MiB limit can take about 3.4 GiB in
addition to the CLI processes. Ordinary requests take a few MiB. Lower the limit on a host
without enough memory; saved configuration values take precedence over the defaults.

Saving any live limit writes **all** live limits to the config file. If you saved limits
before upgrading to 0.8.10, you may still have `max-images = 20` and `followup-timeout = 1800`.
Raise them to 100 and 3600 respectively to use the new defaults. Saving limits now also
saves `max-body`.

**What is killed with a run.**
- **Unix:** the CLI runs as the leader of its own process group, and the whole group is killed
  (`kill(2)` on the group, through the `rustix` crate; no `kill` program is looked up), so
  nothing the CLI started is left. The group is signalled before the CLI is waited for: until
  then its process id cannot have been given to anything else.
- **Windows:** only the CLI's process is killed. The WinGet `claude.exe` is the CLI itself (no
  shell or node wrapper in between) and starts nothing that outlives a run, but a CLI behind a
  `.cmd` wrapper would leave the wrapper's child; point `--claude` at the real executable.
- **A gateway that is killed hard** (`kill -9`, Task Manager, a power cut) cannot end its runs:
  on Unix and on Windows the CLI processes it had started go on until they finish or their own
  tool timeout ends them (about `--followup-timeout` plus 15 s for a run that waits for tool
  results), and their temporary directories are removed by the next start of a gateway of the
  same user. Each run's directory holds a lock file that its gateway keeps locked while it
  lives, so a start removes only directories whose gateway is gone, never those of another
  gateway that is running beside it, whatever the two `--run-timeout`s are (a directory without
  a lock file, from an earlier version, is removed when it is older than twice `--run-timeout`
  and an hour; directories named `kweb-bridge-<32 hex digits>`, which the program made under
  its earlier name, are cleared by the same rule). Tying them to the
  gateway on Windows needs a job object, which cannot be made without `unsafe` code or another
  dependency; the crate forbids the first and avoids the second. Stop the gateway with Ctrl+C or
  SIGTERM (the systemd unit does) and every run is ended and waited for.

<a id="logs"></a>
Logs: one line per request (time, method, route, status, duration, bytes) and one per run end
on standard error. Run ends and restart decisions include a reason, the eight-character
status run ID, configured model (otherwise `unknown`) and elapsed seconds. A replacement
does not imply a full gateway: global capacity, the key's limit and operator eviction
have separate reasons, as do idle expiry and a timeout waiting for tools.
`new user turn after tool results` is distinct from `cannot deliver mid-turn user words`:
the latter means the run cannot accept recognized user words separately from tool data.
Neither case moves user text into a tool result. No prompt or answer is logged. Errors sent to the
client use the gateway's own fixed sentences, with the model's reply used when image generation
ends without an image. The key and the secrets never appear in logs, errors, `Debug` output or
the process list.

A request to a run route that the gateway could read also says what it was **in numbers and
flags**, at the end of its line:

```
2026-11-25T14:02:11Z api POST /v1/chat/completions 200 5321ms 18422B key=phone tools=12 images=0 stream=yes msgs=41 sys=18234 fmt=no
```

- `tools`: the client's tools the model was offered (0 with `tool_choice: "none"`, 1 with a named
  tool), without the gateway's own `read_result_part` of an Antigravity run;
- `images`: the images in the user messages;
- `stream`: the client asked for a streamed answer;
- `msgs`: the messages of the request as the gateway reads them, system messages included (an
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

The gateway answers with whatever Claude credential the CLI uses: the login of the user it runs
as, or `ANTHROPIC_API_KEY` / `CLAUDE_CODE_OAUTH_TOKEN` given to the gateway. Whether a given Claude
login or subscription may be used this way is the owner's decision under Anthropic's terms. An
Anthropic API key (`ANTHROPIC_API_KEY`) is the safe choice for a server.

A Codex model answers with the Codex login of the user the gateway runs as: run `codex login`
once as that user (the login lives in `~/.codex`, or in `CODEX_HOME` when the gateway has that
variable). The gateway passes Codex no key of its own, and an `OPENAI_API_KEY` in the gateway's
environment is not passed on. Whether a ChatGPT plan's Codex login may be used this way is the
owner's decision under OpenAI's terms.

## Use

```
# Run from the Claude Workers repository root.
cargo build --release --locked --manifest-path gateway/Cargo.toml --bin model-gateway
# or, from any machine, a static Linux binary:
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
    cargo build --release --locked --manifest-path gateway/Cargo.toml --bin model-gateway --target x86_64-unknown-linux-musl

mkdir -p ~/.config/model-gateway
model-gateway keygen > ~/.config/model-gateway/key && chmod 600 ~/.config/model-gateway/key
model-gateway --host 192.168.1.3 --port 18090 --key-file ~/.config/model-gateway/key --claude ~/.local/bin/claude
```

In the client choose its "OpenAI-compatible" or its "Anthropic" service, address
`http://<address>:<port>/v1` (for example `http://192.168.1.3:18090/v1`; an Anthropic SDK takes
it without the `/v1`), the key, and a model from the list. The traffic is unencrypted, so use
plain `http://` only on a network you trust or inside WireGuard (the kweb mail app takes it
only for a private address).

A Tailscale address (100.64/10) is not private by the kweb mail app's rules and needs
`https://`. The
gateway has no TLS of its own (see below); put it behind something that has, for example
`tailscale serve` or Caddy, with the gateway on `127.0.0.1` **and a key** (on loopback the gateway
would otherwise run without one, and the proxy would expose that).

Behind a proxy on the same machine every request comes from `127.0.0.1`, so tell the gateway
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
the gateway's machine name any client address it likes, and so try keys under a new address each
time. That is what the proxy's own ceiling is for (see Safety model): it does not read the
header, and it is high enough that the mistakes of a real proxy's many clients, each locked out
by itself after 5, do not reach it. It can be reached on purpose, by wrong keys from many
addresses at once; the door then stays shut for the lockout time, to the right key as well. A gateway that
was **not** told about its proxy says so once in its log, the first time a request from its own
machine carries `X-Forwarded-For` or `CF-Connecting-IP` (a warning that names `--trusted-proxy`;
without a key it warns that the proxy exposes a gateway that asks for none). The named keys are
256 random bits, so the lockout matters for a short key of your own in `--key-file`, not for
them.

**Several clients at once** work without any setting: 8 runs at a time. Open WebUI and similar
web front ends send a title, tags and follow-up suggestions beside each answer, each a run of
its own (3 to 4 at once); Claude Code holds one run per agent that is in a tool round, plus
short background requests. A request beyond the limit gets 429 with `retry-after: 1`, which the
SDKs retry. Each run is a CLI process (see Memory above): lower `--max-runs` on a small
machine, raise it for many clients.

Options (see `model-gateway --help`): `--host`, `--port`, `--mcp-port`, `--allow-public`,
`--trusted-proxy <ip>` (repeatable), `--client-ip-header`, `--cors-origin <origin>` (repeatable),
`--key-file`, `--keys`, `--state-dir`, `--config`, `--claude <path>`, `--claude-mode <json|cli>`, `--model <name>`
(repeatable), `--codex <path>`, `--codex-model <id>` (repeatable), `--image-model <id>`, `--effort`,
`--max-runs`, `--max-body`, `--max-messages`, `--max-tools`, `--max-schema`, `--max-system`,
`--max-calls`, `--max-rounds`, `--max-images`, `--max-image-bytes`, `--output-tokens`,
`--ignore-max-tokens-from`, `--client-note <on|off>`, `--thinking <request|always>`,
`--followup-timeout`, `--session-idle-timeout`, `--codex-session-idle-timeout`, `--agy-session-idle-timeout`,
`--run-timeout`, `--auth-failures`,
`--lockout`, `--heartbeat`, `--version`.

### Config file

`--config <file>` reads options first, one `name = value` per line, the long option names
without the dashes; `#` starts a comment line; options on the command line come after and win.

```
# ~/.config/model-gateway/gateway.conf
host = 192.168.1.3
port = 18090
key-file = /home/me/.config/model-gateway/key
claude = /home/me/.local/bin/claude
model = claude-haiku-5-5
codex = /home/me/.local/bin/codex
codex-model = gpt-6.2-sol
image-model = gpt-6.2-sol
effort = medium
```

### systemd user unit

`model-gateway systemd-unit <options>` checks the options as for serving and prints a user unit
whose `ExecStart` carries them (paths made absolute; `--claude`, and `--codex` when it is
given, must be absolute paths, and the key must come from `--key-file`):

```
mkdir -p ~/.config/systemd/user
model-gateway systemd-unit --host 192.168.1.3 --port 18090 \
    --key-file ~/.config/model-gateway/key --claude ~/.local/bin/claude \
    > ~/.config/systemd/user/model-gateway.service
systemctl --user daemon-reload && systemctl --user enable --now model-gateway
loginctl enable-linger "$USER"     # to run without a login session
```

The unit restarts the gateway on failure every 5 s (which also covers a LAN address that is not
up yet at boot), stops it with SIGTERM (every run is ended and its process waited for; the whole
control group is killed after 30 s), and reads an optional `~/.config/model-gateway/env`
(chmod 600) for `ANTHROPIC_API_KEY=...`.

## Operating it

### Named keys

`--key-file` with one plain key (or a few, one per line) keeps working. For several clients,
named keys are easier to manage:

```
model-gateway keys new phone --max-runs 1 --routes chat,responses
model-gateway keys new claude-code --models sonnet,opus --expires 90
model-gateway keys list
model-gateway keys rotate phone       # a new key for the label; the old one is revoked
model-gateway keys rotate claude-code --expires 90   # with a new expiry
model-gateway keys revoke claude-code
model-gateway keys prune              # take the revoked keys out of the file
model-gateway --keys ~/.config/model-gateway/keys.json --host 192.168.1.3
```

- A key looks like `kweb_<id>_<secret>`. It is printed once, by `keys new` or `keys rotate`,
  and never again. The form is a wire format: the `kweb_` in front is what the gateway and its
  clients know a named key by, it did not change when the project was renamed, and every key
  issued under the old name stays valid as it is.
- The file (default `~/.config/model-gateway/keys.json`, or `%APPDATA%\model-gateway\keys.json`;
  `--keys` names another) holds only a random salt and `SHA-256(salt || secret)` per key. A
  presented key is checked in constant time. The file is written atomically, mode 600 in a 700
  directory. On Unix it is refused when group or others can read it or when it belongs to
  another user; it is opened once and checked through that handle, so a link is judged by the
  file it leads to and cannot be swapped between the check and the read. On Windows the file
  is given to your account alone each time it is written, before anything is in it, and once
  more when a gateway starts with it (inherited permissions removed, full control for your own
  SID, with `icacls`, as for `admin.json` below); where that fails, a gateway whose keys file
  lies outside your user profile warns at its start.
- **Every change is made under a lock** (`keys.json.lock` beside the file): a command, the
  web panel and another command at the same moment each work on the file as it is then, so no
  change is lost and a revoke is never undone by a write that began before it. A command waits
  up to 10 s for another one and then says so.
- Per key you can set an expiry in days, at most N runs at once (`--max-runs`), the models it
  may name (`--models`), and the routes it may use (`--routes`: chat, responses, completions,
  messages). `count_tokens` and legacy `/v1/complete` belong to `messages`. A `chat`-only key
  can call chat completions and all three Images routes. Unrestricted keys can call them too.
  - A request outside them is refused with 403 (wrong model or route) or 429 (too many runs).
  - These limits only narrow what the gateway allows; they never widen it.
- **Runs per key.** A key with `--max-runs N` may have N runs at once, waiting ones included. A
  key **without** one may have half of the gateway's `--max-runs` (at least 1; 4 at the default
  of 8, and it follows a live change of `max-runs`), so one client cannot take every slot and a
  second one always finds room.
  - At its limit, a new request takes the place of that key's longest-waiting
    eligible run. An Antigravity run whose last request cannot be replayed is
    skipped for its first five minutes of waiting; the new request gets 429 if
    there is no eligible run. If the client comes back for an ended run,
    Antigravity can recover a matching tool exchange; otherwise the gateway
    tries a fresh replay. The place goes directly from the ended run to the new
    one: a third request at that moment gets 429. The new run may start while the ended one's
    process is still ending (see "A run ended for a request"). While runs from before a lowered `max-runs`
    still hold more slots than there are now, the request gets 429 instead and the run stays.
  - A key whose runs are all at work gets 429 (`retry-after: 1`). A run whose answer is out is
    not at work any more, but it counts until its process is gone: the next request waits for
    that. No request ends a run of
    another key. The count and the start are one step, so requests at the same moment cannot
    go over the limit together.
  - The keys of `--key-file` have no limit of their own, only the gateway's.
- An expiry is a date. `keys rotate` keeps it while it lies ahead; a key that has already
  expired is not rotated into another dead key: give `--expires <days>` with the rotate, or make
  a new key.
- A label is 1 to 64 letters, digits, spaces, `.`, `_`, `-`, `@`. It may not be one of the
  gateway's own names in the log (`key-file`, `none`, `admin`) nor look like a key's id (eight
  hex digits). `revoke` and `rotate` take a label or an id; an id wins.
- The gateway reads the file again within 2 s of a change. It also reads it at once when a
  `keys` command reaches it over the admin channel.
  - No restart is needed and running runs go on. A revoked key's next request is refused.
  - A file that turns invalid is ignored with a log line, and the last good keys stay.
- The serving gateway reads named keys only from `--keys`. It never picks up a default file by
  itself, so a key file lying around cannot change who may connect.
- The request log and the lockout line name the key's label (`key=phone`), never the key. A
  key from `--key-file` shows as `key-file`.

### Usage

The gateway counts, per key label, model, route, day (400 days) and hour (48 hours):
- requests, new runs and errors;
- input, output, cache-read and cache-creation tokens;
- time.

What is counted:
- every request to a run route (chat, responses, completions, messages, complete, images) that came with a good
  key, whatever became of it. A refused one (403, 409, 429, 503, a body the gateway could not
  read or did not accept) counts as an error; one refused before its model was read is under
  the model `-`. Requests without a good key, the models routes and `count_tokens` are not in
  the usage (they are in the log);
- the tokens of every model turn, also when the answer never arrived: when the client went away
  or stopped reading, or the run was ended, what the run had used is counted from the run
  itself. A turn the gateway cut short is counted by its input and an estimate of its
  output (see Output tokens);
- the self-tests asked over the admin channel, under the key `admin` and the route `selftest`.

The counts are never content, and they are bounded (at most 20 000 rows). They are kept in
`<state dir>/usage.json`:
- the default state dir is `~/.local/state/model-gateway`, or `%LOCALAPPDATA%\model-gateway`;
- the file is written atomically, mode 600, every minute and at shutdown;
- a hard kill loses at most the last minute.

`model-gateway usage [--days N] [--json]` asks the running gateway. When none answers, it reads
the file. `--days N` (default 14) is today and the N - 1 days before it, in UTC: the total and
the tables by key, model, route and day all cover those days and nothing older. The table by
hour is always the last 24 hours.

### Tunnel switch (public access)

The gateway can shut its door to the outside world while it goes on serving the LAN: "Tunnel
on/off" in the web panel's Access section, `model-gateway public on|off` on the command line
([examples](#tunnel-onoff)).

- **What is public.** A request is public when the address it comes from, the peer of its
  connection, is one of the `--trusted-proxy` addresses: the tunnel or reverse proxy through
  which the outside reaches the gateway. This is the same notion the lockout uses. Everything
  else is direct: the LAN and the gateway's own machine. A header does not make a request
  public: one that carries `CF-Connecting-IP` or `X-Forwarded-For` from any other address is a
  direct request (and from the gateway's own machine it is named once in the log, as a proxy the
  gateway was not told about).
- **Without a `--trusted-proxy` nothing is public** and the switch has no effect. The status,
  the command and the web panel then say `no trusted proxy configured, nothing is public` instead of
  showing a switch that does nothing.
- **Off** refuses every public request at the door with `503` and the words `public access is
  switched off`: in OpenAI's error form on the OpenAI routes (`code: "public_access_off"`), in
  Anthropic's on the Messages routes, as plain text everywhere else. That means everything: the
  health routes, `/`, `/api/hello`, preflights, unknown paths, every method, with or without the
  `/v1` prefix. `x-should-retry: false`, no `retry-after`. The request's path, key and body are
  not looked at, so nothing is counted against a key or an address (no lockout, no usage), no
  run starts, and the answer says nothing about the gateway: no request-id header, no CORS
  header, no `www-authenticate`, no hint whether a path exists. The log has the usual request line with the status 503.
- **Direct requests are not touched**, on or off.
- **The runs that came in public.** Switching off does not by itself end runs that public
  requests started earlier; they finish, or wait for tool results that can no longer come
  through the tunnel until `--followup-timeout` ends them. `public off --cancel` (in the web panel:
  the box beside the switch) ends exactly those runs and no other; they are logged as
  `cancelled by the operator`. A public request that still waits for room is refused with the
  same 503 as a new one, after `--cancel` even when public access is on again by then. The status marks each run as public or not.
- **It is kept.** The state is in `<state dir>/public.json` (written atomically, mode 600) and
  read at start. No file means on, so nothing changes for a gateway that never used the switch.
  A file that cannot be read or understood means **off**, with one line in the log; `public on`
  or `public off` writes it anew. When no gateway runs, the command works on the file (holding
  the lock a gateway would hold) for the next start.
- **The status** (`status`, `status --json` under `public`, the web panel's top bar and its
  Overview and Access sections) shows on or off, the trusted proxies, the public runs now, and the
  public requests refused since the switch was last changed (kept in memory only, not in the
  usage history).

**What it does not do.** The switch closes the gateway's own door and nothing else. The tunnel
keeps running and keeps serving whatever other hostnames it serves; the gateway never stops,
starts or reconfigures a tunnel or a proxy and holds no Cloudflare credential. While it is off,
the hostname still resolves and Cloudflare still forwards to the gateway, which answers 503. To
take the exposure away altogether, do it at Cloudflare: remove the hostname's rule from the
tunnel's ingress (Zero Trust, Networks, Tunnels, the tunnel, Public Hostnames) or delete its DNS
record, or put an Access policy in front that lets nobody in. To keep single addresses out at
Cloudflare while everyone else gets through, see [Blocking addresses at
Cloudflare](#blocking-addresses-at-cloudflare): that is done by the operator's commands with the
operator's token, not by the serving gateway.

### Recent public addresses

The gateway remembers who came through the tunnel lately, so that you can see it and, if need
be, block an address at Cloudflare: `model-gateway recent`, the web panel's Access section, `recent` on
the admin channel.

- **What it is.** A table of the client addresses of the last public requests: the address the
  trusted proxy names (`CF-Connecting-IP` or `X-Forwarded-For`, read exactly as the lockout
  reads it; an IPv6 /64 counts as one address, as there). The gateway saw these addresses
  before: the lockout counts wrong keys against them.
- **What it holds per address:** the address; how many public requests came from it; how many
  of them were refused for their key (401); when the first and the last one came; and what the
  last one showed for a key: the label of the key it was let in with, or one of `no key`,
  `wrong key`, `locked out`, `public off` (refused because public access was switched off) and
  `not asked` (a route that asks for no key: the health routes, an unknown path, a preflight).
  With it, whether the address is locked out right now. Never a key, never anything of a
  request.
- **Where it is.** In the running gateway's memory only. It is never written to a file or to
  the log, it is **gone at a restart**, and it is bounded: the last 256 addresses, the one seen
  longest ago making room first.
- **Direct requests are not in it**, whatever header they carry: only requests whose peer is a
  `--trusted-proxy`. Without one the table stays empty and says why. When the proxy names no
  client, the address is the proxy's own, and it is marked so (blocking that at Cloudflare
  would do nothing).

### Blocking addresses at Cloudflare

Public access goes through Cloudflare, so that is where an address is kept out: before its
requests reach the tunnel at all. `model-gateway blocked`, `block <address>` and `unblock
<address>` do it from the command line ([examples](#who-came-through-the-tunnel-and-blocking-an-address-at-cloudflare)),
the web panel's Access section with its Block and Unblock buttons.

- **Who talks to Cloudflare.** The operator's process: the command or the web panel, on the
  machine where it runs (with `--remote`, your own machine). The serving gateway never talks to
  Cloudflare and never has the token.
- **The settings.** `--cloudflare-zone <zone id>` (32 hex digits), `--cloudflare-host <the
  gateway's public hostname>` and the API token, from `--cloudflare-token-file <file>` (on Unix
  refused when group or others can read it, like the key file) or, without one, from the
  environment variable `MODEL_GATEWAY_CF_TOKEN`. The token is never taken on the command line.
  All three may stand in [`operator.conf`](#the-operators-config-file). Without them the
  commands say how to set them, and the web panel's Access section shows the public switch and
  the recent addresses and says the same in one line.
- **The token** needs one permission, for the one zone: Zone > Zone WAF > Edit. (Cloudflare's
  older IP Access Rules need another permission and are not used.)
- **The rule.** The gateway keeps exactly one rule of its own among the zone's custom firewall
  rules (the entrypoint ruleset of the phase `http_request_firewall_custom`), known by its
  description:

  ```
  description  model-gateway: blocked addresses (managed, do not edit)
  action       block
  expression   (http.host eq "gateway.example.org" and ip.src in {198.51.100.4 203.0.113.0/24 2001:db8:1:2::/64})
  ```

  It blocks only requests to the gateway's hostname; the zone's other hostnames are not touched
  by it.
- **Every other rule of the zone is left alone.** The rule is added with a `POST` of that one
  rule, changed with a `PATCH` of that one rule and, when its list becomes empty, removed with
  a `DELETE` of that one rule. The whole ruleset is never written (a `PUT` would replace the
  other rules), and other rules are never read further than their description.
- **It asks first.** A block or an unblock says exactly what will change at Cloudflare (which
  rule in which zone, from how many addresses to how many, and that the other rules are not
  touched) and happens only on `y`; `--yes` skips the question for scripts. Afterwards the rule
  is read back and what Cloudflare now holds is shown, not what was sent.
- **An address** is an IPv4 or IPv6 address or a CIDR. The bits after the prefix are cleared
  (`203.0.113.9/24` is `203.0.113.0/24`). Refused: this machine's own address, and a network
  wider than /16 (IPv4) or /32 (IPv6). A network takes the place of the single addresses it
  covers. The list ends where Cloudflare's limit on an expression does (4096 characters: some
  250 addresses).
- **What can go wrong, and what is said then:**
  - *The zone has no custom-rules ruleset yet* (404): the gateway does not make one blindly.
    Make any custom rule once in the dashboard (Security > WAF > Custom rules; it can be
    deleted again), then try again.
  - *The token may not do it* (403): reading and changing are told apart, and both name the
    permission the token needs. *The token is wrong* (401). *The rate limit* (429): nothing was
    changed; wait and try again.
  - *The rule was changed by hand* (its expression is not one the gateway writes, its action is
    not `block`, or it is switched off): it is shown as it is and not overwritten. `unblock` is
    refused. `block <address> --overwrite` replaces it, and in the web panel the button
    "Replace it" does, after asking.
  - *Two rules carry the gateway's description*: neither is touched; delete one in the
    dashboard.
  - *No `curl`*, no network, an answer that is not Cloudflare's: said as that.
- **How the call is made.** The crate has no HTTPS client, so the calls are made with the
  system's `curl` (Linux; Windows 10 and later). The request is given to curl as a config on
  its standard input (`curl --disable --config -`), so the token is never on a command line or
  in the environment of curl; `https` only, no redirects, a time limit of 30 s.
- `--cloudflare-api <base url>` names another API than Cloudflare's; it is for the tests (plain
  `http` is taken only for 127.0.0.1).

**Not yet done against Cloudflare itself.** All of this is tested against a zone of the tests'
own making that answers as Cloudflare's API is documented to answer. The first call to the real
API is still to be made: begin with `model-gateway blocked`, which only reads.

### Allowing only some addresses at Cloudflare

Beside the block list the gateway can keep an allow list at Cloudflare: `model-gateway allowed`,
`allow <address>` and `disallow <address>`
([examples](#who-came-through-the-tunnel-and-blocking-an-address-at-cloudflare)), the web
panel's Access section with its Allow and Remove buttons (and Allow beside each recent visitor).

- **The rule.** A second rule of the gateway's own among the zone's custom rules, with its own
  fixed description:

  ```
  description  model-gateway: only these addresses are let through (managed, do not edit)
  action       block
  expression   (http.host eq "gateway.example.org" and not ip.src in {198.51.100.0/24 203.0.113.9})
  ```

  It refuses every address that is not on it, for the gateway's hostname only.
- **What it means.** Once it holds an address, every other address is refused at Cloudflare for
  the hostname, whether Cloudflare Access would let it through (a bypass policy) or not: the
  zone's custom rules run before Access. The first `allow` says so in its question. Taking out
  the last address deletes the rule, and its question says that the hostname is then open to
  every address again, as far as Access, the block list and the keys let it.
- **The two lists never touch each other.** Each is its own rule, added with POST, changed with
  PATCH and deleted with DELETE when its list empties; the whole ruleset is never written, and no
  other rule is read further than its description. An address on both lists is kept out (the
  block rule wins), and the question says so. "The zone's N other custom rules" counts neither
  of the gateway's two.
- **Everything else is as for the block list**: the same addresses and widths, the same limit
  of some 250 addresses, the same refusals (403, 404, 429), a rule changed by hand shown and not
  overwritten (`allow <address> --overwrite` replaces it), and what Cloudflare holds read back
  after each change.

### Cloudflare Access

Public access to the hostname is limited by Cloudflare Access (Zero Trust), not by the gateway:
an Access application whose domains cover the gateway's paths (`<host>/v1`, `<host>/v1/*`, ...)
and the policies it has. `model-gateway access` and the web panel's Access section show them, and
let you choose which of the account's reusable policies the application has
([examples](#cloudflare-access)).

- **The settings.** The Cloudflare options above and `--cloudflare-account <account id>` (32 hex
  digits, in the dashboard's URL), or `cloudflare-account` in operator.conf. The token needs
  Account > Access: Apps and Policies > Read to show them and > Edit to change an application's
  policies; a 403 says which one is missing.
- **What is shown.** Every Access application of the account whose domains (`domain`,
  `self_hosted_domains`, public `destinations`) are for the hostname (or a wildcard that covers
  it): its name, type, domains, and each policy in order of precedence with its decision
  (allow, deny, bypass, non_identity), whether it is reusable, and its rules (include, exclude,
  require: `everyone`, `ip ...`, `country ...`, e-mail domains, groups, service tokens, ...),
  each listed and counted. Beside them, the account's reusable policies, with how many
  applications use each. No application covers the hostname: said, as what it means.
- **What is changed, and nothing else.** `access policies <name|id>... [--app <name|id>]` (in the
  panel: the boxes, Up and Down, and Save) gives the application exactly those reusable policies,
  in that order. The application is read (`GET accounts/<account>/access/apps/<id>`), saved whole
  to `access-app-<id>-<time>-<random>.json` beside operator.conf (a new file only you can read,
  made so that it can never take the place of another backup; its place is said), sent back with `PUT` without the fields Cloudflare sets itself (`id`, `uid`, `aud`,
  `created_at`, `updated_at`) and with `policies` replaced by the chosen ids and their
  precedence, and read again to check. No application or policy is ever made or deleted, no
  policy's rules are edited, and no other application is touched. With several applications for
  the hostname, `--app` names one.
- **What is refused or warned of.** An empty list is refused (an application without a policy
  lets nobody in). Only a `self_hosted` application is written. An application whose domains
  also cover other hosts (a wildcard, or several hostnames) is refused unless it is named with
  `--app` (in the panel it always is), and then the question warns that the change applies
  there too. The question warns when none of the chosen policies lets anyone in (no bypass or
  allow policy that includes someone), and when one of them includes everyone: that opens the
  API to every address, and the keys are then the only guard.

**Not yet done against Cloudflare itself.** The Access calls are tested against an account of the
tests' own making that answers as Cloudflare's API was seen to answer; the PUT recipe was checked
by hand against the real API. Begin with `model-gateway access`, which only reads.

### State directory

`--state-dir` holds the usage file, the admin channel, the tunnel switch (`public.json`) and
`gateway.lock`.
- **One gateway per directory.** A gateway holds `gateway.lock` while it runs (the lock goes with
  the process, however it ends), and a second gateway started with the same directory refuses to
  start. Two gateways on one machine each need their own `--state-dir`.
- **Unix:** the directory must be yours and closed to others. It is made with mode 700. An
  existing one that group or others can enter is closed (mode 700, said in the log) when it is
  plainly the gateway's own (named `model-gateway`); any other such directory, and one that
  belongs to another user, is refused. The admin socket is made only after that, inside it.
- **Windows:** under your profile (the default, `%LOCALAPPDATA%`) the directory is yours by its
  inherited permissions. With a `--state-dir` outside your profile the gateway warns at start:
  the admin file is still restricted to your account (below), the usage file is not.

### Admin channel and status

A running gateway opens an admin channel in its state dir:
- **Unix:** a Unix socket `admin.sock`, mode 600, in the 700 directory.
- **Windows:** a listener on 127.0.0.1 at a random port that refuses any other peer.

Either way, `admin.json` holds the endpoint and a fresh random token (256 bits), made anew at
each start and compared in constant time on every request.
- **Unix:** `admin.json` is mode 600.
- **Windows:** `admin.json` is restricted to your account before the token is written into it:
  its inherited permissions are removed and your own SID gets full control, with the system's
  `icacls` (and `whoami` for the SID). Rust's standard library cannot set an ACL, and doing it
  directly needs `unsafe` code, which the crate forbids. If that fails the gateway warns in its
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
- It serves status, usage, the log tail, live limits, drain, the tunnel switch, the recent
  public addresses, cancel a run, end waiting runs, a keys reload, the CLI's version and a
  small self-test. A self-test is a run of its own and needs a free slot: it never ends a
  client's waiting run to get one (with every slot taken it says `the run could not start
  (Busy)`).
- It lists every limit with what it is (`limits`) and writes the live ones into the gateway's
  `--config` file (`save_limits`, or `set` with `save`), under the same lock as a change.
- For a gateway started with `--keys` it does on that keys file what `model-gateway keys` does
  on the file directly: list (never a hash or a salt), new, set (a key's own limits), revoke,
  rotate, prune, each under the file's lock. This is what `--remote` uses; on the gateway's own machine the commands and
  the panel work on the file as before. A gateway without `--keys` refuses these.
- It shows no content and no existing key: the keys file holds only hashes. The one key it
  ever sends is a new one, once, in the answer to the request that made it. Runs are named by
  an 8-character id, model, route, protocol, key label and age, with the numbers of the request
  that started them (see [Logs](#logs)).
- It is separate from the HTTP port and gives network clients nothing new. It is never opened
  to the network: from another machine it is reached through ssh (below).

`model-gateway status [--json]` prints the status. Use the same `--state-dir` as the gateway.

Limits that can change while the gateway runs apply to new runs:
- `max-runs` (the per-key default follows it), `max-body` (the total body budget
  follows both), `max-messages`, `max-tools`, `max-schema`, `max-system`, `max-calls`, `max-rounds`,
  `max-images`;
- `output-tokens`, `ignore-max-tokens-from`;
- `followup-timeout`, `session-idle-timeout`, `codex-session-idle-timeout`, `agy-session-idle-timeout`, `run-timeout`, `heartbeat`;
- `client-note` (`on` or `off`);
- `thinking` (`request` or `always`).

A kept Claude session is one run, however many turns it takes, and keeps the limits it started
with. A change to `output-tokens`, `ignore-max-tokens-from`, `client-note` or `thinking` starts
a new run at the session's next user message.

Only `max-image-bytes`, `auth-failures` and `lockout` in the limits list require a restart.

```
model-gateway limits                             # every limit, its value, live or at restart
model-gateway limits set max-runs 12             # asks first, then changes it while running
model-gateway limits set max-runs 12 --save      # ... and saves the live limits to --config's file
model-gateway limits save --yes                  # save the live limits as they are now
```

The panels (web and desktop) have the same as their Limits page: every limit with its value, a
field, switch or list to change a live one with Apply, a line saying what it does, and the others
shown as changing at restart. Each change is asked first, with the old value and the new.

#### Limits that outlast a restart

A limit changed while the gateway runs lasts until it stops. To keep it, the gateway must read
its limits from a config file (`--config`), and the change is saved there: `limits set ...
--save`, or the panels' "Save each change to the config file too" (on by default when the
gateway has a file), or `limits save`. Saving writes the live limits into the file: each in the
place of its line, new ones at the end, every other line and comment kept, atomically and
readable by your account alone.

The command line wins over the file, so a limit that is also a flag of the service's
`ExecStart` would be put back at the next start; the panels and `limits` warn about such a
limit (`on the command line`). A service that passes its limits as flags today is moved over
like this:

1. Print the unit again with the same options as now, plus `--limits-in` and the file. The
   limits among the options are written into the file (merged into it when it exists) and the
   unit reads it with `--config` instead of carrying them as flags:
   ```
   model-gateway systemd-unit --limits-in ~/.config/model-gateway/gateway.conf        <the options of today's ExecStart, --max-runs 8 --run-timeout 10800 ... included>        > ~/.config/systemd/user/model-gateway.service
   ```
   (`model-gateway gateway-conf [--write <file>] <options>` does the file's part alone: it prints
   the limits among the options as file lines, or merges them into the file and prints the
   options to serve with instead.)
2. Check the file and the unit: `cat ~/.config/model-gateway/gateway.conf`, and `ExecStart`
   holds `--config ...gateway.conf` and no limit flags.
3. `systemctl --user daemon-reload && systemctl --user restart model-gateway`
4. `model-gateway limits` shows the values and the config file, and no limit `on the command
   line`. From now on a saved change lasts.

Draining refuses new runs with 503, also for requests that were waiting for room, while
follow-ups of running ones go on.

### A gateway on another machine (`--remote`)

`--remote [user@]host` makes `web`, `status`, `usage`, `keys`, `public` and `recent` work on the
gateway of another machine, for example from a Windows PC on a gateway on a Linux server
([examples](#from-another-machine)).

- **How.** The command starts your own ssh client with one fixed command:

  ```
  ssh -T -o BatchMode=yes [-o <your options>] -o ConnectTimeout=15 -- [user@]host model-gateway admin-stdio [--state-dir <dir>]
  ```

  `model-gateway admin-stdio` on the far side is an ordinary operator command: it finds the far
  gateway's admin channel through the state directory, reads the token there as `status` does,
  and relays requests and answers between its standard input and output and the channel until
  either side closes. It refuses to run on a terminal, prints nothing but the protocol on
  standard output, and puts errors on standard error.
- **One connection for the whole session.** The relay carries request after request, each
  with a number that its answer carries back, so the web panel keeps one ssh session open and a
  slow request (a self-test takes up to two minutes) does not hold up the others. A single
  command (`status --remote`) opens one session for its one request.
- **No prompts.** `BatchMode` forbids ssh to ask anything, and the web panel could not answer
  for it. A host that wants a password, or whose host key ssh does not know, fails at once, before
  the web panel starts, with what to do: set up a key (`ssh-copy-id`), or connect once by
  hand to accept the host key. A far side that does not find `model-gateway` says so and names
  `--remote-command`.
- **When the connection drops** the web panel shows `UNREACHABLE` with ssh's last words and
  connects again by itself, waiting 1, 2, 4, 8 and then 15 s between tries. When ssh gets
  there but no gateway runs, it shows `NOT RUNNING`, as on the gateway's own machine.
- **Versions.** The far gateway may be older or newer than the panel. The web panel says so
  (`another version` in its first line, and a sentence on the Overview); what an older gateway
  does not know (the recent addresses, the keys commands, `admin-stdio` itself) is said as
  that, not guessed.
- **Keys.** With `--remote` the keys commands and the Keys tab are carried out by the far
  gateway on its own keys file (the one it was started with, `--keys`); `--keys` on your side
  is refused. A new key crosses once, inside the ssh session, to be shown to you.
- **What stays local.** With `--remote`, `public` and `usage` ask the far gateway and nothing
  else: when it is not running they say so, and do not read or write a file (the far side's
  files are not here). `migrate`, `check`, `keygen` and serving are local only. Cloudflare is
  called from your side, with or without `--remote`.

#### The operator's config file

The operator's commands read `operator.conf` beside the keys file when it is there
(`~/.config/model-gateway/operator.conf`, or `%APPDATA%\model-gateway\operator.conf`), or the file
named with `--config <file>`: one `name = value` per line, `#` for a comment line, options on
the command line after it and winning. It takes only the options that say where the gateway is
and where Cloudflare is: `state-dir`, `keys`, `remote`, `remote-command`, `remote-state-dir`,
`ssh-option` (repeatable), `ssh-program`, `cloudflare-zone`, `cloudflare-host`,
`cloudflare-token-file`, `cloudflare-api` and `cloudflare-account`. (`no-color`, `ascii` and
`no-mouse`, which the terminal panel took, are read and left aside.) Anything else is refused
with its line number. The web panel's password file (`web-password`) and the backups of Access
applications are kept in the same folder. `--local` on the command line sets a
`remote` in the file aside. (The serving gateway's own `--config` is another file and takes
other options.)

### The web panel

`model-gateway web` is the operator's panel in a browser. It is a process of its own, run as the
operator on the gateway's machine (a systemd user service beside the gateway), that talks to the
gateway over the admin channel and to Cloudflare with the operator's token, exactly as the
commands do; the serving gateway never serves it and never holds the token. With `--remote` it
can also point at a gateway on another machine, through ssh.

**Setting it up.**

```
model-gateway web password
model-gateway web systemd-unit --listen 192.168.1.3:18091 > ~/.config/systemd/user/model-gateway-web.service
systemctl --user daemon-reload && systemctl --user enable --now model-gateway-web
journalctl --user -u model-gateway-web -f          # its log: logins, wrong passwords, every change
```

- `web password` asks for the password twice on the terminal (not shown, on Unix) or reads one
  line from standard input; never from the command line. At least 10 characters. It is kept as
  an Argon2id hash (19 MiB, 2 passes, a random salt) in `web-password` beside operator.conf, a
  file only you can read. A running panel takes a new one at the next login; the Settings
  section changes it too and logs every other session out.
- `--listen <address:port>` is required: the server's LAN address, like `192.168.1.3:18091`, or
  `127.0.0.1:18091` for the machine alone. Every address (`0.0.0.0`, `::`) and a public address
  are refused unless `--listen-any` says that this is meant.
- It answers only requests whose `Host` is that address; a name you want to use for it
  (`gateway.lan`) is given with `--allow-host <name>` (repeatable). This keeps a DNS name of
  someone else's, made to point at the panel, from reaching it from your browser. Name only names
  that your own, trusted DNS resolves (a record on your router or DNS server), never a `.local`
  name or any name your machines resolve by mDNS or LLMNR: on the LAN anyone can answer for
  those, and the browser would then send your session to them.
- The gateway it points at, the keys file and Cloudflare come from the usual options and
  operator.conf: `--state-dir`, `--keys`, `--remote` and its options, the Cloudflare options.
- `--session-idle <secs>` (default 1800) and `--session-max <secs>` (default 43200): how long a
  session lives without use and in all.
- `web systemd-unit <options>` checks the options as the panel does and prints a unit with them
  in `ExecStart` (paths made absolute), `After=model-gateway.service`.

**Plain http, on the LAN only.** The panel has no TLS. **The password at login, the session
cookie with every request, and every new key's secret when it is shown cross the LAN in clear**:
anyone who can read the traffic on the LAN can read them. The session cookie is not `Secure` (a
browser would not send a `Secure` cookie over http); a session is bound to the address it logged
in from, which stops a stolen cookie from another machine but not from one that takes over that
address. Use it on a network you trust. The stricter way is to let it listen on the machine
alone and reach it through ssh: `--listen 127.0.0.1:18091` on the server, `ssh -L
18091:127.0.0.1:18091 me@server` on your machine, then `http://127.0.0.1:18091/` (or the same
through WireGuard). Never route it through the Cloudflare tunnel: it refuses every request that
carries a header Cloudflare adds (`cf-connecting-ip`, `cf-ray`, `cf-visitor`, `CDN-Loop:
cloudflare`, ...).

**What keeps it to you.**
- A login gives a session: a random 256-bit id in a cookie that is `HttpOnly`,
  `SameSite=Strict`, `Path=/`, with a `Max-Age` of the session's time in all. The panel keeps
  only the SHA-256 of each id, in memory: a restart of the panel logs everyone out. Logout ends
  the session at once. The cookie is taken only from the address that logged in, and a request
  with two cookies of the panel's name has no session. The page's own polls (sent with
  `x-panel-poll: 1`) do not keep a session alive, so a tab left open still runs out of idle time;
  what you do (a change, a section opened) does.
- Every login is counted before its password is hashed, so attempts at the same moment cannot
  pass the limit together. Five wrong passwords from one address (the whole address, IPv6
  included: on a LAN a /64 is shared) lock it out for five minutes, during which even the right
  password is refused without being looked at. Ten wrong passwords in a minute from anywhere make
  every login wait until the minute is over. At most two passwords are hashed at once. Wrong
  passwords and lockouts are in its log.
- A change is a `POST` of JSON that must carry the header `x-panel-request: 1` and an `Origin`
  that is the panel's own address (and, where the browser sends it, `Sec-Fetch-Site:
  same-origin`). With the `SameSite=Strict` cookie, a page of another site can neither send a
  change nor read an answer.
- Every answer has `Content-Security-Policy: default-src 'none'; script-src 'self'; style-src
  'self'; ...; frame-ancestors 'none'` (the panel's own files only, no inline script),
  `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer` and
  `Cache-Control: no-store`. Request bodies are capped at 16 KiB. At most 64 connections, 6 from
  one address (what a browser opens to one host), each with 5 s for its headers. A request with
  more than one `Host`, or whose target names another host than its `Host`, is refused.
- The page puts nothing the server sends into the page as HTML: every value is set as text.

**The page.** Plain HTML, CSS and JavaScript, built into the program, with no build step and
nothing loaded from elsewhere. It follows the system's light or dark mode, fits a phone (the
sidebar becomes a menu button), has labels for every field and a visible focus. It asks for the
status every 3 s, for the log every 3 s while the Log section is open, for the recent visitors
while Access is open, and reads Cloudflare when Access is opened, after a change, on "Read
Cloudflare again" and once a minute.

- **Overview:** the gateway's state, runs in use, waiting and idle, requests, public access, lockouts,
  keys, its address, the runs in progress, errors by kind, the models; Drain and End all
  waiting and idle runs.
- **Runs:** every run (id, age, working, waiting or idle, tunnel or direct, key, model, route, the
  request in numbers), a filter, and End or Cancel on each.
- **Keys:** a form for a new key (label, expiry, runs at once, models, routes); the list (id,
  label, state, made, limits) with Rotate and Revoke; Remove the revoked keys. A new key is shown
  once in a dialog with a copy button (on plain http the browser may not let the page write to
  the clipboard; then the key is selected for you to copy).
- **Usage:** the period (today to 400 days) and the rows (by key, model, route, day, hour).
- **Access:** the public switch (with a box to also cancel the public runs), the recent visitors
  (with locked out, blocked by, allowed by or not on the allow list) with Block and Allow, the
  block list and the allow list at Cloudflare with Unblock and Remove and a field for each, and
  Cloudflare Access: the hostname's applications with their policies, and the reusable policies
  to tick and order, with Save.
- **Log:** the gateway's last log lines, following new ones, with a filter.
- **Settings:** where the panel points (local or remote, state directory, keys file, Cloudflare
  zone, hostname and account, where Access backups go), the gateway's config and limits, and the
  password change.

**Every change that cannot simply be undone asks first**, in a dialog with the core's own
sentence: revoke, rotate, prune, cancel, end, drain, public access off, block, unblock, allow,
remove from the allow list, a change of Access policies (with its warnings), and public access
on (it exposes the gateway through the tunnel again). No and Escape leave it. A new key and
stopping a drain do not ask. What is done is what was asked: if it has changed meanwhile (the
key a label stands for, what Cloudflare holds, the Access application), the panel says so and
asks again.

**The JSON API** is the panel's core (`src/panel/`) over HTTP, for whoever wants to script it
from the same browser session: `GET /api/session`, `/api/location`, `/api/status`, `/api/keys`,
`/api/usage?days=N`, `/api/recent`, `/api/log?after=N`, `/api/firewall`, `/api/access`; `POST
/api/login`, `/api/logout`, `/api/password`, `/api/keys`, `/api/keys/revoke`, `/api/keys/rotate`,
`/api/keys/prune`, `/api/public`, `/api/runs/cancel`, `/api/runs/end`, `/api/drain`,
`/api/firewall`, `/api/access`. An error is `{"error": {"kind": ..., "message": ...}}`; a change
that needs confirming answers 409 with kind `confirm`, the question, its `warnings` (a list) and
the `plan`'s token, and is done when sent again with `"plan": "<token>"`, if what it would do is
still exactly what was asked; otherwise it answers 409 again, with "It changed since you were
asked; look again." and the new question and token. (`"confirm": true` alone is not enough.)

## Coming from kweb-bridge

Until version 0.1.0 the project was called kweb-bridge. The program keeps no fallback to the
old names: it reads nothing under them (one exception, for clearing up, is the last line of the
first list). An installed kweb-bridge is moved once, with `model-gateway migrate` (below).

**Renamed** (old -> new):

- the program and the crate went from `kweb-bridge` to `model-gateway`, now in the
  `gateway/` directory of Claude Workers. The tests' stand-ins are still
  `fake-claude` and `fake-codex`;
- the config folder: `~/.config/kweb-bridge` -> `~/.config/model-gateway`
  (`%APPDATA%\kweb-bridge` -> `%APPDATA%\model-gateway`), and with it the default keys file
  `keys.json`, and the unit's optional `env` file;
- the state folder: `~/.local/state/kweb-bridge` -> `~/.local/state/model-gateway`
  (`%LOCALAPPDATA%\kweb-bridge` -> `%LOCALAPPDATA%\model-gateway`);
- in the state folder, the file a running instance holds: `bridge.lock` -> `gateway.lock`
  (`admin.json`, `admin.sock`, `public.json` and `usage.json` keep their names);
- the systemd user unit: `kweb-bridge.service` -> `model-gateway.service`, described as
  "model-gateway: the Claude Code and Codex CLIs behind the OpenAI and Anthropic APIs" (it was
  "kweb mail Claude bridge");
- the variable a single plain key may come from: `KWEB_BRIDGE_KEY` -> `MODEL_GATEWAY_KEY`. The
  migration renames it in the unit's `Environment=` lines and in the files its
  `EnvironmentFile=` lines name; anything else of yours that sets it (a script, a scheduled
  task) must be changed by hand, and the gateway does not read the old name;
- the variable in which a Codex run is given its tool secret: `KWEB_MCP_SECRET` ->
  `MODEL_GATEWAY_MCP_SECRET` (between the gateway and the Codex process it starts; nothing of
  yours sets it);
- the response header that marks a token count as an estimate: `kweb-token-count: estimate` ->
  `model-gateway-token-count: estimate`. It is the gateway's own header and no SDK or harness
  reads it; a client of your own that looked for the old name must look for the new one;
- `owned_by` of every model in `GET /v1/models`: `"kweb-bridge"` -> `"model-gateway"`;
- `serverInfo.name` of the tool endpoint (what the CLI sees when it connects to the run's MCP
  server): `kweb-bridge` -> `model-gateway`;
- the tool of the panel's tool self-test: `bridge_check` -> `gateway_check`;
- what the log, `status`, `--version` and the error messages call the program: `kweb-bridge`
  -> `model-gateway`, and "the bridge" -> "the gateway" in every sentence, the fixed error
  sentences sent to clients included (`this model is not offered by the gateway`, ...). A
  client that compared an error's text word for word sees the new word; the status codes, the
  error types and the `code` and `param` fields are unchanged;
- the example config file: `bridge.conf` -> `gateway.conf` (a name of the examples only; a
  config file is whatever `--config` names);
- a run's temporary directory: `kweb-bridge-<32 hex digits>` -> `model-gateway-<32 hex
  digits>` in the temporary folder. The sweep at a start clears the left-over directories of
  both names, by the same rule (see "A gateway that is killed hard" in the safety
  model): one whose lock is held is left alone.

**Kept:**

- **Issued keys**, and the form of a key, `kweb_<id>_<secret>`. The form is a wire format: it
  is what clients hold and what the keys file's records are found by. Every key stays valid.
- **The HTTP API**: routes, fields, status codes, the default port 18090, every option and its
  default, the keys file's and the usage file's contents.
- `ANTHROPIC_API_KEY`, `CLAUDE_CODE_OAUTH_TOKEN`, `CODEX_HOME`: they are the CLIs' own.
- Names in this README that are history and not the program's: the kweb mail app as a client,
  its test tool `dev/claude_bridge.py`, and the old names in this section.

**`model-gateway migrate`** moves an installed copy: on Linux the config folder, the state
folder and the systemd user unit; on Windows, where there is no unit, the two folders. Without
`--apply` it is a dry run that prints exactly what it would do. Run it with the new program (it
writes its own path into the new unit), as the user the service runs as.

1. **It looks, and refuses where it should.** It finds the old folders and the old unit, and
   asks the running service for its status over its admin channel, as `status` does, in the
   state folder the unit uses (its `--state-dir`, or the default). While runs are in progress
   or waiting for tool results it refuses, unless `--force` (the runs are then ended by the
   stop); an idle service is fine. A service that runs and does not answer is refused the same
   way, since its runs cannot be counted. If a folder or a unit of the new name is already
   there, it stops and says so. Up to here nothing is changed.
2. **It stops the old service** (`systemctl --user stop kweb-bridge.service`) and sees that the
   lock in its state folder is free.
3. **It moves the two folders**, each by one rename (so on the same filesystem, which they are
   beside their new names; a folder that cannot be renamed, a mount of its own for one, fails
   the migration and is left to be moved by hand). `bridge.lock` in the state folder becomes
   `gateway.lock`.
4. **It rewrites paths that pointed into the old folders** in the files of the two folders and
   in the files the unit names (`--config`, `EnvironmentFile=`), wherever those are: text files
   of at most 4 MiB, a path only where it stands as a whole (`.../kweb-bridge-old` is another
   folder). In the same files a line `KWEB_BRIDGE_KEY=...` becomes `MODEL_GATEWAY_KEY=...`.
   The keys file and the usage file hold no paths and are not changed; `admin.json` is the
   running instance's own, made anew at each start, and is left alone.
5. **It writes `model-gateway.service` from the old unit**: every line as it was, except the
   description, the program in `ExecStart` (this program's own path), every path into the old
   folders (`--keys`, `--key-file`, `--state-dir`, `--config`, `EnvironmentFile=`, written
   with `%h` or in full), `KWEB_BRIDGE_KEY` in `Environment=`, and the name in comment lines.
   It disables the old unit, keeps its file as `kweb-bridge.service.migrated`, has systemd read
   the units again, and enables and starts the new one.
6. **It waits** up to 30 s until the new service answers on its admin channel, and prints its
   status.
7. **If any step after the stop fails**, it puts everything back, last step first: the new unit
   stopped, disabled and removed, the old unit's file under its own name, the files' text, the
   folders, the old unit enabled and started again (each as it was before), and it says what
   failed. If putting back fails too, it says which steps and leaves the rest to you.
8. **A second run changes nothing**: with no old folder and no old unit it says that the
   installation is already model-gateway.

Not moved, because the migration cannot know them: the old program file (left where it is), a
gateway started by hand or by something that is not the systemd user unit (it is refused while
it runs, and its command line is yours to change), a firewall rule or a proxy that names the
service, and what clients hold (nothing of that changes: the address, the port and the keys
are the same).

On Windows there is no unit to move: with the old gateway stopped (a running one is refused,
`--force` or not, because the migration has nothing to stop it by), `migrate --apply` renames
the two folders, rewrites the paths in their files and says what is left to you: to start
`model-gateway` as you started `kweb-bridge`, with the new folders wherever your options name
the old ones.

What the dry run prints for an installation with the unit, three named keys and the default
folders (the user is `me`; the new program is in `~/.local/bin`):

```
model-gateway migrate: a dry run. Nothing was changed; `model-gateway migrate --apply` does what is listed.

Found
  unit      /home/me/.config/systemd/user/kweb-bridge.service (running, enabled)
  config    /home/me/.config/kweb-bridge
  state     /home/me/.local/state/kweb-bridge
  service   answers on its admin channel: 0 runs in progress, 0 of them waiting for tool results

Steps
  1. stop kweb-bridge.service (systemctl --user stop), and see that it let go of its state folder
  2. move /home/me/.config/kweb-bridge -> /home/me/.config/model-gateway
  3. move /home/me/.local/state/kweb-bridge -> /home/me/.local/state/model-gateway
  4. rename /home/me/.local/state/model-gateway/bridge.lock -> gateway.lock
  5. write /home/me/.config/systemd/user/model-gateway.service from the old unit, with these lines changed:
       - # kweb-bridge as a systemd user service. To install:
       + # model-gateway as a systemd user service. To install:
       - #   kweb-bridge systemd-unit <options> > ~/.config/systemd/user/kweb-bridge.service
       + #   model-gateway systemd-unit <options> > ~/.config/systemd/user/model-gateway.service
       - Description=kweb mail Claude bridge
       + Description=model-gateway: the Claude Code and Codex CLIs behind the OpenAI and Anthropic APIs
       - ExecStart=%h/.local/bin/kweb-bridge --host 192.168.1.3 --port 18090 --claude %h/.local/bin/claude --max-runs 8 --keys %h/.config/kweb-bridge/keys.json --trusted-proxy 172.21.0.2 --trusted-proxy 172.21.0.1 --client-ip-header cf-connecting-ip --max-system 2097152 --followup-timeout 1800 --run-timeout 10800
       + ExecStart=%h/.local/bin/model-gateway --host 192.168.1.3 --port 18090 --claude %h/.local/bin/claude --max-runs 8 --keys %h/.config/model-gateway/keys.json --trusted-proxy 172.21.0.2 --trusted-proxy 172.21.0.1 --client-ip-header cf-connecting-ip --max-system 2097152 --followup-timeout 1800 --run-timeout 10800
       - EnvironmentFile=-%h/.config/kweb-bridge/env
       + EnvironmentFile=-%h/.config/model-gateway/env
  6. disable kweb-bridge.service and keep its file as /home/me/.config/systemd/user/kweb-bridge.service.migrated
  7. systemctl --user daemon-reload, enable model-gateway.service and start it
  8. wait until it answers on its admin channel in /home/me/.local/state/model-gateway, and print its status

If a step after the stop fails, everything is put back: the folders, the files' text, the unit files, and kweb-bridge.service enabled and started again.

Not touched: issued keys (a key stays kweb_<id>_<secret>), the usage history, the port and every option.
Note: the old program, %h/.local/bin/kweb-bridge, is left where it is; remove it when you like.
```

<a id="left-out-on-purpose"></a>

## What it does not serve

| Route | Why |
|---|---|
| `/v1/embeddings` | The Claude and Codex CLIs have no embeddings operation. |
| `/v1/audio/transcriptions` | The CLIs provide no audio transcription API. |
| `/v1/audio/translations` | The CLIs provide no audio translation API. |
| `/v1/audio/speech` | The CLIs provide no speech synthesis API. |
| `/v1/moderations` | The CLIs provide no moderation scores or categories. |
| `/v1/realtime`, `/v1/realtime/*` | The gateway runs discrete CLI turns. Realtime needs a live session and transport. |
| `/v1/files` | Not available yet. File uploads and retrieval would require storage. |
| `/v1/batches`, `/v1/messages/batches` | Not available yet. Batch submission and results would require job state. |

- **TLS.** rustls needs a crypto backend (ring or aws-lc) that is built from C for the target,
  which the static musl build from Windows cannot do with `rust-lld` alone, and it would roughly
  double the dependency tree. A TLS-terminating proxy in front (above) does the job.
- **Fetching images by URL**: a server-side request risk (see Images above).
- **Audio, files and PDFs**: the CLI's stream-json input might take document blocks, but nothing
  here needs them yet.
- **Fine-tuning, assistants, skills and the upstream Admin API** are outside the CLI run API.
- **A real token count**: only a model call can count (above).
- **Stored state in the Responses API** (`previous_response_id`, conversations, `GET` or
  `DELETE /v1/responses/<id>`, background responses): the gateway keeps nothing of a request or an
  answer once it is sent.
- **The legacy `functions` / `function_call` fields and `function` role**: replaced by tools in
  every current client; refused with a 400 that says so (`param: "functions"`).
- **Responses `custom` tools** (free-form input with a grammar): the CLI's tools take JSON
  input only.
- **An `install` subcommand** for the unit: printing it keeps the gateway from writing outside its
  own files; the shell line above installs it.
- **Several text answers (`n`), logprobs**: a text request has one answer and no token probabilities.
- **The CLI's `--json-schema`**: it takes the schema on the command line, where request content
  must not go; `response_format` is asked for in the system prompt instead (above).

## Development

From the Claude Workers repository root, `cargo test --locked --manifest-path gateway/Cargo.toml`
runs the unit tests and integration tests that start the real
gateway (`tests/gateway.rs`) on an ephemeral port with `fake-claude` (a second binary of this
crate, `src/bin/fake_claude.rs`) in place of the CLI. The fake speaks the same stream-json (usage included) and makes the same MCP
calls as CLI 2.1.325, driven by a script in `$CLAUDE_CONFIG_DIR/script.json`, so the tests need no
network and no login. It also reads `--input-format stream-json` and records the lines it got, so
a test checks the exact message an image request sends, and it can play a turn cut at the token
limit followed by the CLI's own "resume" turn. The stream-json input shape, the one-turn-per-line
behaviour and the `CLAUDE_CODE_MAX_OUTPUT_TOKENS` behaviour were checked against CLI 2.1.330.
The fake begins each run with a `message_start` carrying usage, as the CLI does, can write a
flood of text (`big_text`, for the test of a client that stops reading), calls a long tool by the
alias the gateway listed, and records the content types of each tool result. With `spawn_child`
it starts a process and leaves it behind, for the test that a run's whole process group goes
with it. Its usage carries the service tier, the split of the cache writes and the thinking's
tokens as CLI 2.1.333 writes them, and with `no_answer` it plays the message the CLI makes up
when the service gave no answer (as recorded for a conversation the model could not take),
followed by the error result. It records the value it was given in `MAX_THINKING_TOKENS`, so
`thinking_follows_the_request_on_every_route` checks for each route when the variable reaches
the CLI and with what. It can write a thinking block with its text, without it, one that is cut
off and one that is encrypted; what the variable then does was measured with the real CLI (see
"Thinking follows the request"). It can refuse `--thinking-display` as an older CLI does, and
write the transcript of a terminal run (`tests/thinking_display.rs`).
The migration (`src/migrate.rs`) takes the folders and the service control as arguments, and
its tests run all of it against temporary folders laid out like the installation it was
written for, with a service control that only keeps book: the dry run, the whole move, the
refusal while runs are in progress and its `--force`, the putting back when the new unit does
not start or never answers, a second run, a folder that is already there, a layout without a
unit, and a unit with full paths, a config file and a key variable. No test touches a real
folder of the user or systemd. **The migration has not been run against a real systemd or on
Linux at all**: it is compiled and linted for `x86_64-unknown-linux-gnu`, its tests ran on
Windows (where the unit's text is handled the same and the folders are temporary ones), and
on Windows itself the folder move was run once with the real program against folders of its
own. What `systemctl --user` answers, and that the new service comes up, is first seen on the
installation it is run on: start with the dry run.
The requests of Cline, Roo Code, Aider, Continue, Goose and Zed in
`takes_the_shapes_other_harnesses_send` (src/anthropic.rs, src/openai.rs) are written from what
is known of those clients, not recorded from them.
`tests/data/probe-out.jsonl` is a recorded CLI stream (paths removed) used
by the stream parser's unit test. `tests/operator.rs` covers the named keys, the per-key
limits, the admin channel and the operator commands against the real gateway. `tests/tunnel.rs`
covers the tunnel switch: the gateway is told that 127.0.0.2 is its trusted proxy, and a test
client that binds its own end to 127.0.0.2 before it connects is the tunnel, one from 127.0.0.1
a direct client.

`tests/remote.rs` covers `--remote` without a network: `fake-ssh` (`src/bin/fake_ssh.rs`) takes
ssh's place, gets the very arguments ssh would get (and refuses to run unless `BatchMode=yes` is
the first option) and runs the far side's command, `model-gateway admin-stdio`, on this machine;
with made-up options it says what ssh says when a login fails or a host key is unknown, prints a
banner, or drops the connection after a number of lines. The tests drive `status`, the keys
commands, `public`, `usage` and `recent` through it, the operator's config file, and a session
that is lost and found again. No ssh connection to any
host is made by the tests, and `admin-stdio`'s refusal to run on a terminal is not covered by a
test (a test has no terminal to give it). `tests/cloudflare.rs` covers the blocking against a
zone of the tests' own making (`tests/support/cf.rs`): through the `Transport` trait, and
through the real commands and the system's `curl` against the same zone behind an HTTP server on
127.0.0.1 (skipped, with a line saying so, where there is no curl). They check that the other
site's rule stays byte for byte as it was, that the whole ruleset is never written, the 401,
403, 404 and 429 answers, an empty list deleting the rule and a rule changed by hand, for the
block list and the allow list and the two side by side. `tests/access.rs` covers Cloudflare
Access against the same fake account: the view, pages of applications, the one PUT of an
application's policies after its backup, every refusal and warning, the 403s, and the `access`
command with curl. Cloudflare itself is never called.

`tests/panel.rs` drives the panel's core (`src/panel/`) against the real gateway, on this
machine and through `fake-ssh`, with the fake zone for Cloudflare. `tests/web.rs` runs `model-gateway
web` as a process: where it may listen, the password and its file, the cookie's flags, the
refusals (no header, another Origin, `Sec-Fetch-Site`, Cloudflare's headers, another Host), the
lockout, idle sessions, the password change, the static files and their headers, and the JSON
API against the gateway and the fake zone. Every test starts the program with APPDATA,
LOCALAPPDATA, XDG_CONFIG_HOME, XDG_STATE_HOME and HOME moved into a directory that does not exist
(`tests/support/mod.rs`, `program()`), so no test reads the operator.conf, keys or state of
whoever runs it. The page's JavaScript is not run by the tests; it was checked by hand in a
browser against a test gateway.

The Codex CLI has a stand-in of its own, `fake-codex` (`src/bin/fake_codex.rs`), and
`tests/codex.rs` starts the real gateway with it (and with `fake-claude`, so that one test sees
both CLIs behind one gateway). It writes the JSON lines of `codex exec --json` as codex-cli
0.170.0 does (whole messages, a notice, a dropped stream, the turn's usage at its end, a failed
turn) and the JSON-RPC of `codex app-server` as 0.179.0 does (`thread/start`, `thread/resume`,
`turn/start`, `turn/steer`), makes Codex's MCP calls (`initialize`, `notifications/initialized`, `tools/list`,
`tools/call` with `_meta.callId`, the bearer token from the variable its arguments name) one
after the other or all at once, and saves "generated" images in `$CODEX_HOME/generated_images/<thread>/`.
It can also write Codex 0.173-style rollouts under `$CODEX_HOME/sessions/` when persistence is
enabled. The test harness puts `script.json` and the recorded arguments and files in
`$XDG_DATA_HOME`, outside the private Codex home used by the Images routes.

`tests/mid_turn.rs` sends what the user writes while the model works, as Claude Switch does, on both
routes and to all three stand-ins, with the imitations that have to stay data.

What of the Codex path was run against the real CLI (codex-cli 0.170.0, `gpt-6.2-sol`, Windows
11, through a gateway on loopback): a whole answer on the chat route with a system prompt, a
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
`what_the_cli_started_is_killed_with_the_run` (tests/gateway.rs),
`a_loose_state_directory_is_closed_or_refused` (tests/operator.rs),
`a_file_others_can_read_is_refused_through_a_link_too` and `the_state_directory_is_made_private`
(src/keys.rs). They were written on Windows. They have been run on Linux (Ubuntu, x86_64, a
native glibc build, on the machine that serves the gateway) at the commit that added the tunnel
switch: the full suite passed there (113 unit tests, 61 in `tests/gateway.rs`, 3 operator tests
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
