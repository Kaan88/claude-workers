//! Blocking, UI-independent backend for the Claude Workers desktop app.
//!
//! Config destinations are resolved from Studio's fixed paths and launch environment.
//! Legacy settings are read-only and the pre-4.0 migration guard defers to bridge setup.
//! Saves check content revisions, serialize in-process writers, and replace flushed
//! files atomically. Backups and staged content are private before any bytes are written.
//!
//! OpenCode uses Studio's lookup order with absolute executable paths and fixed CLI argument lists. Restart and
//! reload deadlines leave an in-progress CLI alone. Bridge setup and prerequisite checks use the script shipped with the app. The system opener accepts only plain HTTPS links.
//!
//! Sign-in uses the installed `workers-bridge` binary's `auth` subcommand (or a
//! launch-time `WORKERS_BRIDGE_BIN` override). The service contract provides only absolute
//! profile paths, never commands or addresses. Provider IDs and actions are allowlisted.
//! Key bytes go through stdin, with output suppressed and the owned buffer zeroized.
//! Interactive arguments travel as data through environment variables. No auth database
//! is opened by this library, and sign-in status needs an explicit call.
//!
//! Discovery uses bounded HTTP(S) GETs and blocks redirects and URL userinfo. A file-backed
//! key is resolved only for its provider's configured endpoint. Alternate-host probes skip
//! URLs with queries and carry no configured headers. Gateway differences redact keys and URL credentials.
//! The bundled schemas are verbatim Studio snapshots, embedded with `include_str!`.

mod agent_edits;
mod agent_permissions;
mod agent_presets;
mod catalog;
mod config;
mod connection;
mod context_cap;
mod discovery;
mod document;
mod gateway;
mod model_edits;
mod paths;
mod prerequisites;
mod runtime;
mod schema;
mod schema_edits;
mod test_route;
mod test_runtime;
mod worker_routes;
mod workers;

#[cfg(test)]
pub(crate) use document::SAVE_TEST;

pub use agent_edits::*;
pub use agent_permissions::*;
pub use agent_presets::*;
pub use catalog::*;
pub use config::*;
pub use connection::*;
pub use context_cap::*;
pub use discovery::*;
pub use document::*;
pub use gateway::*;
pub use model_edits::*;
pub use paths::LocalPaths;
pub use prerequisites::{bridge_install, install_prerequisite, Prerequisite, PrerequisiteStatus};
pub use runtime::*;
pub use schema::*;
pub use schema_edits::field_pointer;
pub use test_route::*;
pub use worker_routes::*;
pub use workers::*;
pub use workers_core::jsonc::{decode_jsonc, patch_jsonc};
pub use workers_core::quota::{worker_quota_file, WorkerQuotas};

#[cfg(test)]
mod tests;
