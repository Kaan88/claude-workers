# model-gateway

Run Claude Code and optionally Codex on a machine you control, then call their models from OpenCode, SDKs, or other clients over the Anthropic Messages and OpenAI-compatible APIs.

## Install on Linux

You’ll need Git, Rust with Cargo and a C linker, and Claude Code. Sign in with `claude` as the user who will run the gateway. To serve Codex models too, install Codex and run `codex login` as that user.

```sh
git clone https://github.com/Kaan88/model-gateway.git
cd model-gateway
./packaging/linux/install.sh
systemctl --user daemon-reload
systemctl --user enable --now model-gateway
```

The installer builds from source, puts the binary in `~/.local/bin`, and generates a systemd user unit. The default endpoint is local to this machine. Running the installer again upgrades the binary and keeps an existing unit unless you pass new service options. When it replaces a unit, it saves the previous one as `model-gateway.service.bak`.

## Try it

```sh
curl http://127.0.0.1:18090/v1/models
```

Use `http://127.0.0.1:18090/v1` as the base URL for an OpenAI-compatible client or `http://127.0.0.1:18090` for an Anthropic client. Choose a model from the listing. For a foreground run, stop the service first and run `~/.local/bin/model-gateway`.

To connect from another machine, configure an API key and a listen address before exposing the service. The guide covers [named keys](docs/gateway.md#named-keys), [remote clients](docs/gateway.md#from-another-machine), and [client examples](docs/gateway.md#client-examples).

## Windows app

The Windows app now lives in [Claude Workers](https://github.com/Kaan88/claude-workers). The gateway can run on its own. If you use the app, connect it to your Linux gateway over SSH.

## Documentation

- [Gateway guide](docs/gateway.md) for CLI options, API behavior, systemd, monitoring, keys, Cloudflare, and development.
- [Systemd service options](docs/gateway.md#systemd-user-unit) and [migration from kweb-bridge](docs/gateway.md#coming-from-kweb-bridge).
