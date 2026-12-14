//! Shared, UI-independent core for Claude Workers.
//!
//! Used by `desktop/` and the upcoming Rust MCP bridge so both share identical
//! on-disk formats, lock protocols, path resolution, and validation rules.

pub mod identity;
pub mod json_compat;
pub mod jsonc;
pub mod lock;
pub mod paths;
pub mod quota;
pub mod registration;
pub mod workers;
