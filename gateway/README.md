# model-gateway

Run Claude Code and optionally Codex or Antigravity (`agy`) on a machine you control, then call their models from OpenCode, SDKs, or other clients over the Anthropic Messages and OpenAI-compatible APIs.

## Effort

For **Default**, omit the effort field. The gateway uses the selected model's default and
leaves thinking enabled where supported. `low` still allows thinking. For a specific level:

| Endpoint | Request fragment |
| --- | --- |
| `/v1/messages` | `{"output_config":{"effort":"high"}}` |
| `/v1/chat/completions` | `{"reasoning_effort":"high"}` |
| `/v1/responses` | `{"reasoning":{"effort":"high"}}` |

`GET /v1/models` and `GET /v1/models/{id}` include `default_effort` (string or `null`),
`efforts` (supported levels in ascending order), and `thinking` (known thinking support).
Use these per-route values for a picker. The older `capabilities.effort` fields remain for
compatibility. An unknown registered model gets `null`, `[]`, `false` and no invented
effort or thinking override. Registration and API-key restrictions still apply.

- [Anthropic's effort table](https://platform.claude.com/docs/en/build-with-claude/effort)
  specifies `medium` for Opus 5.5/5.6, Sonnet 5.6 and Haiku 5.5, and `high` for other
  supported models. The gateway uses the resolved model behind a Claude alias when available.
- Codex supplies its own default and levels through `codex debug models`.
- Antigravity's `agy models` lists variants. A suffix such as `-high` selects that level.
  Bare families leave the choice to AGY; it publishes no default.

The gateway maps a recognized but unsupported level to the nearest supported enabled
level, preferring the lower level on ties. Unknown words and requests with no usable
level return HTTP 400. To disable thinking where supported, use `thinking: {"type":"disabled"}`
on Messages or effort `none` (`off` also accepted). This takes precedence over a level.
Opus 5.5/5.6, Sonnet 5.6 and Codex catalogs without `none` reject off with HTTP 400.

Read `x-effort-used` on whole and streamed answers. It reports the level sent to the CLI,
`none` for an off instruction or `default` when the choice stays with the backend.
The header describes the run's settings, not measured reasoning tokens. Tool results that
continue a waiting run retain that run's setting.

**Upgrade:** `--effort` now applies only to legacy completions. The three routes above
use model defaults even if a global effort was configured. `--thinking request` honors
explicit Claude thinking budgets; `always` leaves budgeting to Claude. Both honor explicit off.

## Install on Linux

You’ll need Git, Rust with Cargo and a C linker, and Claude Code. Sign in with `claude` as the user who will run the gateway. To serve Codex models too, install Codex and run `codex login` as that user. To serve Antigravity models too, install `agy` and run `agy login` (or `agy login --no-browser` on a headless server) as that user — see [Models served by the Antigravity CLI](docs/gateway.md#models-served-by-the-antigravity-cli) and [Google's terms analysis](../docs/research/antigravity-gateway-terms.md) first.

```sh
git clone https://github.com/Kaan88/claude-workers.git
cd claude-workers
./gateway/packaging/linux/install.sh
systemctl --user daemon-reload
systemctl --user enable --now model-gateway
```

The installer builds from source, puts the binary in `~/.local/bin`, and generates a systemd user unit. The default endpoint is local to this machine. Running the installer again upgrades the binary and keeps an existing unit unless you pass new service options. When it replaces a unit, it saves the previous one as `model-gateway.service.bak`.

### Upgrade from the standalone repository

Clone Claude Workers as shown above. From that checkout, run `./gateway/packaging/linux/install.sh` with no options as the existing service user, then run `systemctl --user daemon-reload`, `systemctl --user restart model-gateway`, and `systemctl --user status model-gateway`. This keeps the existing user unit, configuration, keys, and state. If your unit or SSH command points directly into the old checkout, update it to use `~/.local/bin/model-gateway` before restarting or reconnecting. Update any source-based deploy scripts to use `gateway/Cargo.toml` and `gateway/packaging/linux/install.sh`.

The Windows app’s setup uses a new managed checkout at `~/.local/share/model-gateway/claude-workers` and leaves the old checkout in place.

### Binary rollback

Before upgrading, copy the working binary to a backup that the installer will not overwrite:

```sh
cp -p ~/.local/bin/model-gateway ~/.local/bin/model-gateway.before-upgrade
```

If you need to roll back, stop the service, restore the saved binary to the path the unit runs,
and start the service again. For the default install:

```sh
systemctl --user stop model-gateway
cp -p ~/.local/bin/model-gateway.before-upgrade ~/.local/bin/model-gateway
systemctl --user start model-gateway
```

Wait for open turns to finish before stopping if possible. An upgrade or rollback that replaces the
running gateway ends live streams and parked tool turns and loses its kept-session resume state.
Clients keep their own history and can resend it, including completed tool results. Binary rollback
does not revert configuration, keys, or service-unit changes.

## Try it

```sh
curl http://127.0.0.1:18090/v1/models
```

Use `http://127.0.0.1:18090/v1` as the base URL for an OpenAI-compatible client or `http://127.0.0.1:18090` for an Anthropic client. Choose a model from the listing. For a foreground run, stop the service first and run `~/.local/bin/model-gateway`.

To connect from another machine, configure an API key and a listen address before exposing the service. The guide covers [named keys](docs/gateway.md#named-keys), [remote clients](docs/gateway.md#from-another-machine), and [client examples](docs/gateway.md#client-examples).

## Windows app

The gateway can run on its own. To manage it over SSH from Claude Workers, see the [Windows app guide](../docs/windows-app.md#have-a-model-gateway-server-connect-it).

## Documentation

- [Gateway guide](docs/gateway.md) for CLI options, API behavior, systemd, monitoring, keys, Cloudflare, and development.
- [Systemd service options](docs/gateway.md#systemd-user-unit) and [migration from kweb-bridge](docs/gateway.md#coming-from-kweb-bridge).
