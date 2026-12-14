# Windows release

Set the version in `desktop/Cargo.toml` and update `desktop/Cargo.lock`. Add
`docs/release-notes/<version>.md` with a one-line summary on its first line.

Run the release workflow manually for a dry build, or build locally on Windows with Inno Setup
installed.

```powershell
pwsh -File packaging/inno/release.ps1
```

The desktop build uses `desktop/Cargo.lock` and compiles the gateway library from
`gateway/` at the same checkout, while the Rust bridge build uses `bridge/Cargo.lock`
to produce `workers-bridge.exe` (no Node.js files are bundled). The **gateway** workflow
tests and builds the Linux server separately.

The local script writes `dist/release-<version>/` by default. The dry workflow uploads the same
files as the `claude-workers-release` artifact.

- `claude-workers-setup-<version>.exe` contains the per-user Windows x64 app and workers MCP bridge.
- `hub.txt` points to the tagged installer and records its SHA-256 and byte size.
- `release-notes-<version>.md` is the Markdown asset linked by `hub.txt`.

Push `v<version>` once the build is verified. The release workflow checks that the tag matches
the desktop version and publishes those three assets as the public latest release.
