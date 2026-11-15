//! What every request handler shares.

use std::ffi::OsString;
use std::sync::Arc;

use tokio::sync::{watch, Semaphore};

use crate::auth::Lockout;
use crate::config::Config;
use crate::run::Registry;

#[derive(Debug)]
pub struct State {
    pub config: Config,
    /// The port the MCP endpoint actually listens on (loopback only).
    pub mcp_port: u16,
    pub registry: Registry,
    /// One permit per CLI run, parked runs included.
    pub slots: Arc<Semaphore>,
    pub lockout: Lockout,
    /// The CLI's whole environment, worked out once.
    pub child_env: Vec<(OsString, OsString)>,
    /// Turns true when the bridge shuts down.
    pub shutdown: watch::Receiver<bool>,
}
