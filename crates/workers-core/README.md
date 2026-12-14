# workers-core

Shared, zero-UI, zero-async Rust library for Claude Workers.

## What it provides

- `identity`: cross-platform process birth stamps (`process_birth`, `same_birth`) interoperable with `process-identity.mjs`.
- `lock`: cross-process worker file lock (`WorkerFileLock`), private file creation, symlink target resolution, and atomic staged file replacement (`StagedFile`, `write_private_atomic`).
- `workers`: `workers.json` schema validation, normalization, runner/model/effort constants, and editing helpers.
- `quota`: `quota.json` reading, tightest-window formatting (`WorkerQuotas`), and bridge state directory quota path resolution (`worker_quota_file`).
- `paths`: `LocalPaths` resolution (`WORKERS_HOME`, `WORKERS_FILE`, `WORKERS_CLAUDE_FILE`, `OPENCODE_GUI_CONFIG`), pre-4.0 migration detection (`unmigrated`), and registered MCP bridge lookup.
- `jsonc`: CST-preserving JSON/JSONC decoding and patching (`decode_jsonc`, `patch_jsonc`, `patch_document`).

## Consumers

- `desktop/` (`model-gateway-desktop`): the Windows desktop app.
- `bridge/` (planned): the Rust MCP bridge (`workers-bridge`).
