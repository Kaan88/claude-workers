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
| `POST /v1/chat/completions` | OpenAI chat completions: streamed or whole, tools, `usage` (also `stream_options.include_usage`), `reasoning_effort` |
| `POST /v1/messages` | Anthropic Messages: streamed or whole, `tool_use`/`tool_result` (with `is_error`), `usage`, `output_config.effort`; key as `x-api-key` |
| `GET /v1/models`, `GET /v1/models/<id>` | the models offered, in a form both kinds of client read (OpenAI's fields plus the Models API's `display_name`, effort capabilities and `has_more`) |
| `GET /health` | `204`, no body, no key needed |

Either key header works on every route: `Authorization: Bearer <key>` or `x-api-key: <key>`.

## How it works

Every request runs `claude -p` with the conversation on standard input.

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
- Accepted and not used, because the CLI decides them: `max_tokens`, `temperature` and other
  sampling settings, `stop`, `thinking`, `metadata`, `tool_choice` other than "none"
  (`tool_choice: "none"` offers no tools). `n` other than 1 is refused.
- **Images, audio and files** are refused with a fixed 400 ("images, audio and files are not
  supported by the bridge; send text only"). The CLI's text input on standard input cannot carry
  them; its stream-json input could, but that would change how every run is fed, for something
  the app does not send.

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

Limits (resource bounds; all configurable): request body 2 MiB, 2 runs at a time (waiting runs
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
`--key-file`, `--config`, `--claude <path>`, `--model <name>` (repeatable), `--effort`,
`--max-runs`, `--max-body`, `--max-messages`, `--max-tools`, `--max-schema`, `--max-system`,
`--max-calls`, `--max-rounds`, `--followup-timeout`, `--run-timeout`, `--auth-failures`,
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
- **Image input** (see above).
- **An `install` subcommand** for the unit: printing it keeps the bridge from writing outside its
  own files; the shell line above installs it.
- **Several answers (`n`), `response_format` / structured output, logprobs**: the app uses none
  of them.

## Development

`cargo test -p kweb-bridge` runs the unit tests and integration tests that start the real bridge
on an ephemeral port with `fake-claude` (a second binary of this crate, `src/bin/fake_claude.rs`)
in place of the CLI. The fake speaks the same stream-json (usage included) and makes the same MCP
calls as CLI 2.1.325, driven by a script in `$CLAUDE_CONFIG_DIR/script.json`, so the tests need no
network and no login. `tests/data/probe-out.jsonl` is a recorded CLI stream (paths removed) used
by the stream parser's unit test. The key-file permission and SIGTERM tests run on Unix only;
`cargo clippy -p kweb-bridge --target x86_64-unknown-linux-musl --all-targets` checks that they
build.
