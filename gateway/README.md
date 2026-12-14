# model-gateway

Run Claude Code and optionally Codex or Antigravity (`agy`) on a machine you control, then call their models from OpenCode, SDKs, or other clients over the Anthropic Messages and OpenAI-compatible APIs.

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
