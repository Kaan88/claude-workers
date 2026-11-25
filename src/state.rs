//! What every request handler shares.

use std::ffi::OsString;
use std::sync::Arc;

use tokio::sync::{watch, Semaphore};

use crate::auth::Lockout;
use crate::config::Config;
use crate::run::Registry;

pub struct State {
    pub config: Config,
    /// The port the MCP endpoint actually listens on (loopback only).
    pub mcp_port: u16,
    pub registry: Registry,
    /// One permit per CLI run, parked runs included.
    pub slots: Arc<Semaphore>,
    /// The request body bytes held at once, in KiB.
    pub body_budget: Arc<Semaphore>,
    pub lockout: Lockout,
    /// The CLI's whole environment, worked out once.
    pub child_env: Vec<(OsString, OsString)>,
    /// Turns true when the bridge shuts down.
    pub shutdown: watch::Receiver<bool>,
}

/// Written by hand: the CLI's environment holds the user's whole environment (and maybe a
/// credential), so only the names' count is shown, never a value.
impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("config", &self.config)
            .field("mcp_port", &self.mcp_port)
            .field("registry", &self.registry)
            .field("slots", &self.slots)
            .field("lockout", &self.lockout)
            .field("child_env", &format_args!("({} variables)", self.child_env.len()))
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_shows_no_environment_value() {
        let (_tx, rx) = watch::channel(false);
        let state = State {
            config: match crate::config::parse(vec![], &|_| None) {
                Ok(crate::config::Command::Serve(config)) => *config,
                _ => panic!("a config"),
            },
            mcp_port: 1,
            registry: Registry::default(),
            slots: Arc::new(Semaphore::new(1)),
            body_budget: Arc::new(Semaphore::new(1)),
            lockout: Lockout::new(1, std::time::Duration::from_secs(1)),
            child_env: vec![("SECRET_NAME".into(), "hunter2-value".into())],
            shutdown: rx,
        };
        let shown = format!("{state:?}");
        assert!(!shown.contains("hunter2-value") && !shown.contains("SECRET_NAME"), "{shown}");
        assert!(shown.contains("1 variables"));
    }
}
