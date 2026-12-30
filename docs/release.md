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
files as the `claude-workers-release` artifact. Before uploading, the workflow uses the app's
update parser to check the manifest against the actual installer (version, filename, URL,
size and SHA-256). The Windows desktop test suite also runs the manifest writer with a
stand-in installer using PowerShell 7 (`pwsh`).

- `claude-workers-setup-<version>.exe` contains the per-user Windows x64 app and workers MCP bridge.
- `release-notes-<version>.md` is the text of the GitHub release. Its first line is also shown in the app's update bar.
- `claude-workers-update.txt` is what installed copies read to find the release: its version, and the setup's address, size and SHA-256. `packaging/inno/write-update-manifest.ps1` writes it.

Push `v<version>` once the build is verified. The release workflow checks that the tag matches
the desktop version and publishes the installer and the update manifest, with those notes, as the
public latest release. From then on installed copies offer it, so publish only what should go to
everyone.
