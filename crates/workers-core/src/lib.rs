//! Shared, UI-independent core for Claude Workers.
//!
//! Used by `desktop/` and the upcoming Rust MCP bridge so both share identical
//! on-disk formats, lock protocols, path resolution, and validation rules.

pub mod identity;
#[cfg(feature = "config")]
pub mod json_compat;
#[cfg(feature = "config")]
pub mod jsonc;
#[cfg(feature = "config")]
pub mod lock;
#[cfg(feature = "config")]
pub mod paths;
#[cfg(feature = "config")]
pub mod quota;
#[cfg(feature = "config")]
pub mod registration;
#[cfg(feature = "config")]
pub mod workers;
