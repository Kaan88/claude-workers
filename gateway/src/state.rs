//! What every request handler shares.

use std::collections::HashMap;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::{watch, AcquireError, OwnedSemaphorePermit, Semaphore};

use crate::auth::{Lockout, ProxyCeiling};
use crate::config::{Config, Limits};
use crate::keys::KeyStore;
use crate::public::Switch;
use crate::run::Registry;
use crate::usage::{History, Stats};

pub struct State {
    pub config: Config,
    pub(crate) account_names: crate::account_names::Names,
    pub(crate) discovery: crate::discovery::Catalog,
    pub(crate) thinking_display: crate::thinking_display::ThinkingDisplay,
    /// The address the client-facing listener actually has.
    pub public_addr: SocketAddr,
    /// The port the MCP endpoint actually listens on (loopback only).
    pub mcp_port: u16,
    pub registry: Registry,
    /// One permit per CLI run, parked runs included.
    pub slots: Arc<Semaphore>,
    /// Slots that `max-runs` no longer has and that runs still hold: each is taken back when its
    /// run ends, instead of being given to the next run.
    slot_debt: Mutex<usize>,
    /// The request body bytes held at once, in KiB.
    pub body_budget: Arc<Semaphore>,
    /// The parsing and output memory held by admitted Images API requests.
    pub(crate) image_budget: crate::image_work::Budget,
    /// What each named key holds of that budget now, in KiB, by the key's id.
    pub body_shares: Arc<Mutex<HashMap<String, usize>>>,
    pub lockout: Lockout,
    /// The wrong keys that came through each trusted proxy, whatever client the proxy named.
    pub proxy_ceiling: ProxyCeiling,
    /// The CLI's whole environment, worked out once.
    pub child_env: Vec<(OsString, OsString)>,
    /// The Codex CLI's (a run with tools adds its MCP secret for that one process).
    pub codex_env: Vec<(OsString, OsString)>,
    /// The Antigravity CLI's (`agy`).
    pub agy_env: Vec<(OsString, OsString)>,
    /// Turns true when the gateway shuts down.
    pub shutdown: watch::Receiver<bool>,
    /// The keys that let requests in (reloaded from `--keys` while running).
    pub keys: KeyStore,
    pub stats: Stats,
    pub history: Mutex<History>,
    /// Whether requests that come through a trusted proxy (the tunnel) are let in at all.
    pub public: Switch,
    /// The client addresses of the last public requests (in memory only; see `recent`).
    pub recent: crate::recent::Recent,
    /// The limits in force; some can be changed while running (see `admin`).
    limits: RwLock<Arc<Limits>>,
    /// Held while a limit is changed: reading the limits, changing one and bringing the slots
    /// and the body budget after it is one step, so two changes at once cannot undo each other.
    limits_change: Mutex<()>,
    /// No new runs are started; waiting runs may still be continued.
    pub draining: AtomicBool,
}

/// What `State::new` needs besides the config.
pub struct Parts {
    pub public_addr: SocketAddr,
    pub mcp_port: u16,
    pub lockout: Lockout,
    pub child_env: Vec<(OsString, OsString)>,
    pub codex_env: Vec<(OsString, OsString)>,
    pub agy_env: Vec<(OsString, OsString)>,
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
            slot_debt: Mutex::new(0),
            body_budget: Arc::new(Semaphore::new(body)),
            image_budget: crate::image_work::Budget::new(),
            body_shares: Arc::default(),
            lockout: parts.lockout,
            proxy_ceiling: ProxyCeiling::new(limits.auth_failures, limits.lockout),
            child_env: parts.child_env,
            codex_env: parts.codex_env,
            agy_env: parts.agy_env,
            shutdown: parts.shutdown,
            keys: parts.keys,
            stats: Stats::default(),
            history: Mutex::new(parts.history),
            public: parts.public,
            recent: crate::recent::Recent::default(),
            limits: RwLock::new(Arc::new(limits)),
            limits_change: Mutex::new(()),
            draining: AtomicBool::new(false),
            account_names: crate::account_names::Names::load(&config),
            discovery: crate::discovery::Catalog::new(&config),
            thinking_display: Default::default(),
            config,
        }
    }

    /// Keep the since-start cache ratio on exactly the same accounting path
    /// as persisted usage, including responses dropped by their client.
    pub(crate) fn record_usage(&self, label: &str, model: &str, route: &str, counts: &crate::usage::Counts) {
        self.stats.add_usage(counts);
        let mut history = self.history.lock().unwrap_or_else(|e| e.into_inner());
        history.record(crate::keys::now(), label, model, route, counts);
    }

    pub(crate) fn routing(&self) -> Arc<Config> {
        self.discovery.routing()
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

    /// Reads the keys file again (see `KeyStore::reload`). A key may have more runs since: the
    /// requests that wait look again.
    pub fn reload_keys(&self, force: bool) -> Result<bool, String> {
        let changed = self.keys.reload(force);
        self.registry.recheck();
        changed
    }

    /// For the time a limit is being changed (see `admin::set_limit`): one change at a time.
    pub fn changing_limits(&self) -> std::sync::MutexGuard<'_, ()> {
        self.limits_change.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The most runs a named key may have now, by the keys file and the limits as they are, or
    /// `asked` when the file no longer has the key.
    pub fn key_runs(&self, id: &str, asked: usize) -> usize {
        match self.keys.file().keys.iter().find(|k| k.id == id && k.revoked.is_none()) {
            Some(key) => key.max_runs.unwrap_or_else(|| crate::keys::default_key_runs(self.limits().max_runs)),
            None => asked,
        }
        .max(1)
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// Brings the run slots from `old` in all to `new`. More are there at once. Fewer: the free
    /// ones go at once, and each of the rest when the run that holds it ends (see [`Slot`]).
    /// Nothing waits in the slots' queue for that, so a request that waits for a slot is not
    /// kept behind it, and when every run has ended exactly `new` slots are free.
    pub fn resize_slots(&self, old: usize, new: usize) {
        let mut debt = self.slot_debt.lock().unwrap_or_else(|e| e.into_inner());
        if new > old {
            // First the slots that were still to be taken back: their runs simply keep them.
            let kept = (new - old).min(*debt);
            *debt -= kept;
            self.slots.add_permits(new - old - kept);
        } else {
            let fewer = old - new;
            *debt += fewer - self.slots.forget_permits(fewer);
        }
    }

    /// Whether slots are still to be taken back: then a run that ends frees none.
    pub fn slots_owed(&self) -> bool {
        *self.slot_debt.lock().unwrap_or_else(|e| e.into_inner()) > 0
    }
}

/// A run's slot. Given back when the run is gone, unless `max-runs` was lowered meanwhile and
/// the slot is one of those it no longer has: then it is taken back for good.
pub struct Slot {
    permit: Option<OwnedSemaphorePermit>,
    state: Arc<State>,
}

impl std::fmt::Debug for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Slot")
    }
}

impl Slot {
    pub fn new(state: &Arc<State>, permit: OwnedSemaphorePermit) -> Slot {
        // Count the permit, not the process: a handoff keeps one slot occupied
        // and an admitted run can still hold its slot after being unlisted.
        state.stats.acquire_slot();
        Slot { permit: Some(permit), state: state.clone() }
    }

    /// Hands the slot to a request, or back to all when the request has gone. A slot that is owed
    /// is taken back here and goes to no one, as when a run ends without a successor.
    pub fn hand_to(mut self, request: tokio::sync::oneshot::Sender<Slot>) {
        let state = self.state.clone();
        // Until the slot has changed hands, as when it is dropped.
        let mut debt = state.slot_debt.lock().unwrap_or_else(|e| e.into_inner());
        if *debt > 0 {
            if let Some(permit) = self.permit.take() {
                *debt -= 1;
                permit.forget();
            }
            return;
        }
        let refused = request.send(self).err();
        drop(debt);
        drop(refused);
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.state.stats.release_slot();
        let Some(permit) = self.permit.take() else { return };
        // Under the lock a change of `max-runs` takes, so the two cannot miss each other.
        let mut debt = self.state.slot_debt.lock().unwrap_or_else(|e| e.into_inner());
        if *debt > 0 {
            *debt -= 1;
            permit.forget();
        } else {
            drop(permit);
        }
    }
}

type Queued = std::pin::Pin<Box<dyn std::future::Future<Output = Result<OwnedSemaphorePermit, AcquireError>> + Send>>;

/// A request's place in the queue for a slot. The queue may have given it one that it has not
/// looked at yet: given up, that one goes the way of every slot, and pays what is owed.
pub struct SlotQueue {
    state: Arc<State>,
    permit: Option<Queued>,
}

impl SlotQueue {
    pub fn new(state: &Arc<State>) -> SlotQueue {
        // Without tokio's budget: a permit that is there is always seen, also when this is dropped.
        let queued = tokio::task::unconstrained(state.slots.clone().acquire_owned());
        SlotQueue { state: state.clone(), permit: Some(Box::pin(queued)) }
    }

    /// The slot when it is there; none when there are no slots any more. May be asked again after
    /// it was cancelled.
    pub async fn slot(&mut self) -> Option<Slot> {
        let permit = self.permit.as_mut()?.await;
        self.permit = None;
        permit.ok().map(|permit| Slot::new(&self.state, permit))
    }
}

impl Drop for SlotQueue {
    fn drop(&mut self) {
        let Some(mut queued) = self.permit.take() else { return };
        // Slots only come free under this lock, so none is given to the queue in between.
        let mut debt = self.state.slot_debt.lock().unwrap_or_else(|e| e.into_inner());
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        if let std::task::Poll::Ready(Ok(permit)) = queued.as_mut().poll(&mut context) {
            if *debt > 0 {
                *debt -= 1;
                permit.forget();
            }
        }
        drop(queued);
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
                codex_env: Vec::new(),
                agy_env: Vec::new(),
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
