//! What every request handler shares.

use std::collections::HashMap;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::{watch, Semaphore};

use crate::auth::{Lockout, ProxyCeiling};
use crate::config::{Config, Limits};
use crate::keys::KeyStore;
use crate::public::Switch;
use crate::run::Registry;
use crate::usage::{History, Stats};

pub struct State {
    pub config: Config,
    /// The address the app-facing listener actually has.
    pub public_addr: SocketAddr,
    /// The port the MCP endpoint actually listens on (loopback only).
    pub mcp_port: u16,
    pub registry: Registry,
    /// One permit per CLI run, parked runs included.
    pub slots: Arc<Semaphore>,
    /// The request body bytes held at once, in KiB.
    pub body_budget: Arc<Semaphore>,
    /// What each named key holds of that budget now, in KiB, by the key's id.
    pub body_shares: Arc<Mutex<HashMap<String, usize>>>,
    pub lockout: Lockout,
    /// The wrong keys that came through each trusted proxy, whatever client the proxy named.
    pub proxy_ceiling: ProxyCeiling,
    /// The CLI's whole environment, worked out once.
    pub child_env: Vec<(OsString, OsString)>,
    /// Turns true when the bridge shuts down.
    pub shutdown: watch::Receiver<bool>,
    /// The keys that let requests in (reloaded from `--keys` while running).
    pub keys: KeyStore,
    pub stats: Stats,
    pub history: Mutex<History>,
    /// Whether requests that come through a trusted proxy (the tunnel) are let in at all.
    pub public: Switch,
    /// The limits in force; some can be changed while running (see `admin`).
    limits: RwLock<Arc<Limits>>,
    /// No new runs are started; waiting runs may still be continued.
    pub draining: AtomicBool,
}

/// What `State::new` needs besides the config.
pub struct Parts {
    pub public_addr: SocketAddr,
    pub mcp_port: u16,
    pub lockout: Lockout,
    pub child_env: Vec<(OsString, OsString)>,
    pub shutdown: watch::Receiver<bool>,
    pub keys: KeyStore,
    pub history: History,
    pub public: Switch,
}

impl State {
    pub fn new(config: Config, parts: Parts) -> State {
        let limits = config.limits.clone();
        let body = crate::server::body_budget_kib(limits.max_body, limits.max_runs);
        State {
            public_addr: parts.public_addr,
            mcp_port: parts.mcp_port,
            registry: Registry::default(),
            slots: Arc::new(Semaphore::new(limits.max_runs)),
            body_budget: Arc::new(Semaphore::new(body)),
            body_shares: Arc::default(),
            lockout: parts.lockout,
            proxy_ceiling: ProxyCeiling::new(limits.auth_failures, limits.lockout),
            child_env: parts.child_env,
            shutdown: parts.shutdown,
            keys: parts.keys,
            stats: Stats::default(),
            history: Mutex::new(parts.history),
            public: parts.public,
            limits: RwLock::new(Arc::new(limits)),
            draining: AtomicBool::new(false),
            config,
        }
    }

    /// The limits in force now.
    pub fn limits(&self) -> Arc<Limits> {
        match self.limits.read() {
            Ok(l) => l.clone(),
            Err(e) => e.into_inner().clone(),
        }
    }

    pub fn set_limits(&self, limits: Limits) {
        if let Ok(mut l) = self.limits.write() {
            *l = Arc::new(limits);
        }
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }
}

/// Written by hand: the CLI's environment holds the user's whole environment (and maybe a
/// credential), so only the names' count is shown, never a value.
impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("config", &self.config)
            .field("public_addr", &self.public_addr)
            .field("mcp_port", &self.mcp_port)
            .field("registry", &self.registry)
            .field("slots", &self.slots)
            .field("lockout", &self.lockout)
            .field("child_env", &format_args!("({} variables)", self.child_env.len()))
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn config() -> Config {
        match crate::config::parse(vec!["--state-dir".into(), "unused".into()], &|_| None) {
            Ok(crate::config::Command::Serve(config)) => *config,
            _ => panic!("a config"),
        }
    }

    pub fn state() -> State {
        state_with(config())
    }

    pub fn state_with(config: Config) -> State {
        let (_tx, rx) = watch::channel(false);
        State::new(
            config,
            Parts {
                public_addr: "127.0.0.1:1".parse().unwrap(),
                mcp_port: 1,
                lockout: Lockout::new(1, std::time::Duration::from_secs(1)),
                child_env: vec![("SECRET_NAME".into(), "hunter2-value".into())],
                shutdown: rx,
                keys: KeyStore::new(vec![], None).unwrap(),
                history: History::default(),
                public: Switch::unsaved(true),
            },
        )
    }

    #[test]
    fn debug_shows_no_environment_value() {
        let shown = format!("{:?}", state());
        assert!(!shown.contains("hunter2-value") && !shown.contains("SECRET_NAME"), "{shown}");
        assert!(shown.contains("1 variables"));
    }
}
