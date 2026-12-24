//! The operator's panel without a screen: one API for every panel there is (the web panel,
//! `model-gateway web`, and a desktop app to come).
//!
//! A [`Gateway`] is a handle on one gateway: this machine's, through its admin channel, or one
//! on another machine, through ssh (see `remote`). Its calls return the plain data of `types`,
//! which serializes as JSON. It also holds the operator's Cloudflare settings, because blocking
//! at Cloudflare is done by the operator's process with the operator's token, never by the
//! serving gateway.
//!
//! Every call blocks until it is done (an admin request, a file, ssh, curl): call it from a
//! thread of your own, never from a screen's event loop. A `Gateway` may be shared between
//! threads.
//!
//! Nothing here asks anybody anything. A call that changes something that cannot simply be
//! undone (revoke, rotate, prune, cancel, end, drain, public access off, a change of the lists at
//! Cloudflare) takes `confirm`: without it nothing is done and the call fails with
//! [`ErrorKind::Confirm`], whose message is the question to put to the operator, in a sentence
//! that says exactly what will happen. Asked and answered yes, the same call with `confirm` does
//! it. A new key is in the answer of the call that made it, once.

pub mod types;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::{json, Value};

pub use crate::access::{App as AccessApp, Changed as AccessChanged, Policy as AccessPolicy, View as AccessView};
pub use crate::cloudflare::List;
use crate::cloudflare::{self, Net, Settings, Snapshot, Transport};
use crate::keys::{self, KeyFile, KeyOptions};
use crate::remote::{Link, Remote};
pub use types::*;

/// What went wrong, as a kind and a sentence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
    /// With [`ErrorKind::Confirm`] from a `..._planned` call: the token of the plan the question
    /// describes. Sent back with the same call, it does exactly that plan, or is refused when the
    /// plan has changed meanwhile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// With [`ErrorKind::Confirm`]: what to look out for, one sentence each, apart from the
    /// question (a panel shows them as warnings).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// Not done: it needs `confirm`. The message is the question to ask.
    Confirm,
    /// The call's own arguments are wrong (an address that is none, a label already taken).
    Invalid,
    /// No gateway runs there.
    NotRunning,
    /// ssh does not get to the gateway's machine.
    Unreachable,
    /// Cloudflare is not set up for this panel; the message says how.
    NotSetUp,
    /// It was tried and failed; the message says why.
    Failed,
}

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Error {
        Error { kind, message: message.into(), plan: None, warnings: Vec::new() }
    }

    fn confirm(question: impl Into<String>) -> Error {
        Error::new(ErrorKind::Confirm, question)
    }

    fn invalid(message: impl Into<String>) -> Error {
        Error::new(ErrorKind::Invalid, message)
    }

    fn failed(message: impl Into<String>) -> Error {
        Error::new(ErrorKind::Failed, message)
    }

    /// An error of the link to the gateway: ssh, no gateway, or the gateway's own refusal.
    fn link(message: String) -> Error {
        let kind = if message.starts_with(crate::remote::PREFIX) {
            ErrorKind::Unreachable
        } else if not_running(&message) {
            ErrorKind::NotRunning
        } else {
            ErrorKind::Failed
        };
        Error::new(kind, message)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

fn not_running(message: &str) -> bool {
    message.contains("no gateway is running") || message.contains("does not answer")
}

pub type Result<T> = std::result::Result<T, Error>;

/// How a call that changes something goes ahead.
#[derive(Debug, Clone, Copy)]
enum Go<'a> {
    /// Ask: nothing is done; the error is the question (with the plan's token).
    Ask,
    /// Do it as it is now (`confirm: true` of the plain calls).
    Do,
    /// Do it only if the plan is still the one with this token.
    Planned(&'a str),
}

impl<'a> Go<'a> {
    fn of(confirm: bool) -> Go<'a> {
        if confirm {
            Go::Do
        } else {
            Go::Ask
        }
    }

    fn plan(token: Option<&'a str>) -> Go<'a> {
        match token {
            Some(token) => Go::Planned(token),
            None => Go::Ask,
        }
    }
}

/// What a change would do: the question, what it depends on, and the warnings.
struct Asked {
    question: String,
    state: String,
    warnings: Vec<String>,
}

impl Asked {
    fn new(question: String, state: String) -> Asked {
        Asked { question, state, warnings: Vec::new() }
    }

    /// The plan's token: the first 16 hex digits of SHA-256 over the question, the state it
    /// depends on and the warnings.
    fn token(&self) -> String {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        for part in [&self.question, &self.state, &self.warnings.join("\n")] {
            h.update(part.as_bytes());
            h.update([0u8]);
        }
        h.finalize().iter().take(8).map(|b| format!("{b:02x}")).collect()
    }
}

/// Whether to go ahead: for `Go::Do` at once; otherwise the plan is made and asked about, or
/// compared with the token the operator was asked with.
fn decide(go: Go, plan: impl FnOnce() -> Result<Asked>) -> Result<()> {
    if let Go::Do = go {
        return Ok(());
    }
    let asked = plan()?;
    let token = asked.token();
    match go {
        Go::Planned(sent) if subtle::ConstantTimeEq::ct_eq(sent.as_bytes(), token.as_bytes()).into() => Ok(()),
        Go::Planned(_) => Err(Error {
            kind: ErrorKind::Confirm,
            message: format!("It changed since you were asked; look again. {}", asked.question),
            plan: Some(token),
            warnings: asked.warnings,
        }),
        _ => Err(Error {
            kind: ErrorKind::Confirm,
            message: asked.question,
            plan: Some(token),
            warnings: asked.warnings,
        }),
    }
}

/// The last thing read from Cloudflare, so that the recent addresses can be marked with what
/// blocks them without a call to Cloudflare each time.
#[derive(Default)]
struct Seen {
    snapshot: Option<Snapshot>,
}

/// A handle on one gateway, and on the operator's Cloudflare settings.
pub struct Gateway {
    link: Link,
    /// This machine's state directory; none for a gateway on another machine.
    state_dir: Option<PathBuf>,
    /// The keys file named for the panel. Without one, a local panel works on the file the
    /// running gateway uses, or on the default file when none runs.
    keys: Option<PathBuf>,
    default_keys: Option<PathBuf>,
    cloudflare: Option<Settings>,
    cloudflare_note: Option<String>,
    transport: Arc<dyn Transport>,
    seen: Mutex<Seen>,
    /// Where an Access application is saved before its policies are changed: the folder of the
    /// operator's config file.
    backup_dir: Option<PathBuf>,
}

impl Gateway {
    /// The gateway of this machine with this state directory; `keys` names the keys file to work
    /// on when it is not the one the running gateway uses.
    pub fn local(state_dir: PathBuf, keys: Option<PathBuf>) -> Gateway {
        let env = |name: &str| std::env::var(name).ok();
        Gateway {
            link: Link::local(&state_dir),
            state_dir: Some(state_dir),
            keys,
            default_keys: crate::config::default_keys_path(&env),
            cloudflare: None,
            cloudflare_note: Some(cloudflare::HOW_TO_ENABLE.to_string()),
            transport: Arc::new(cloudflare::Curl::default()),
            seen: Mutex::default(),
            backup_dir: crate::ctl::default_operator_config(&env).and_then(|f| f.parent().map(PathBuf::from)),
        }
    }

    /// The gateway of another machine, reached through ssh. It works on its own keys file.
    pub fn remote(remote: Remote) -> Gateway {
        let env = |name: &str| std::env::var(name).ok();
        Gateway {
            link: Link::remote(remote),
            state_dir: None,
            keys: None,
            default_keys: None,
            cloudflare: None,
            cloudflare_note: Some(cloudflare::HOW_TO_ENABLE.to_string()),
            transport: Arc::new(cloudflare::Curl::default()),
            seen: Mutex::default(),
            backup_dir: crate::ctl::default_operator_config(&env).and_then(|f| f.parent().map(PathBuf::from)),
        }
    }

    /// The gateway and the Cloudflare settings the operator's options name (the command line
    /// after `operator.conf`, see `ctl::with_config`). Cloudflare set up wrongly is no error
    /// here: the panel works without it and [`Location::cloudflare_note`] says what is wrong.
    pub fn from_opts(
        o: &crate::ctl::Opts,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> std::result::Result<Gateway, String> {
        let gateway = match o.remote_target()? {
            Some(_) if o.keys.is_some() => {
                return Err(
                    "--keys names a file on this machine; with --remote the far gateway works on its own keys file"
                        .into(),
                )
            }
            Some(remote) => Gateway::remote(remote),
            None => Gateway::local(o.state_dir()?, o.keys.clone()),
        };
        let gateway = match &o.operator_dir {
            Some(dir) => gateway.with_backup_dir(dir.clone()),
            None => gateway,
        };
        Ok(match cloudflare::settings(o, env) {
            Ok(settings) => gateway.with_cloudflare(settings, Arc::new(cloudflare::Curl::default())),
            Err(e) => Gateway { cloudflare_note: Some(e), ..gateway },
        })
    }

    /// The Cloudflare settings (none: not set up) and how the calls reach the API.
    pub fn with_cloudflare(self, settings: Option<Settings>, transport: Arc<dyn Transport>) -> Gateway {
        let cloudflare_note = settings.is_none().then(|| cloudflare::HOW_TO_ENABLE.to_string());
        Gateway { cloudflare: settings, cloudflare_note, transport, ..self }
    }

    /// Where an Access application is saved before its policies are changed (by default the
    /// folder of the operator's config file).
    pub fn with_backup_dir(self, dir: PathBuf) -> Gateway {
        Gateway { backup_dir: Some(dir), ..self }
    }

    /// A remote gateway's ssh session is started now, so that a mistake is found at once (a
    /// local gateway has nothing to connect). The far side's version.
    pub fn connect(&self) -> Result<Option<String>> {
        self.link.connect().map_err(Error::link)
    }

    /// Ends a remote gateway's ssh session; the next call starts it again.
    pub fn close(&self) {
        self.link.close();
    }

    pub fn is_remote(&self) -> bool {
        self.state_dir.is_none()
    }

    /// Where the panel points.
    pub fn location(&self) -> Location {
        Location {
            remote: self.link.host().map(str::to_string),
            state_dir: self.state_dir.as_ref().map(|d| d.display().to_string()),
            keys_file: self.keys.as_ref().map(|k| k.display().to_string()),
            cloudflare: self.cloudflare.as_ref().map(|s| CloudflareInfo {
                zone: s.zone.clone(),
                host: s.host.clone(),
                account: s.account.clone(),
                api: s.api.clone(),
            }),
            backup_dir: self.backup_dir.as_ref().map(|d| d.display().to_string()),
            cloudflare_note: self.cloudflare_note.clone(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    fn call(&self, request: Value) -> Result<Value> {
        self.link.call(request).map_err(Error::link)
    }

    /// The gateway's status. It never fails: a gateway that does not answer is a status too.
    pub fn status(&self) -> Status {
        match self.link.call(json!({"cmd": "status"})) {
            Ok(v) => Status { conn: Conn::Up, problem: None, gateway: Some(Running::of(&v)) },
            Err(e) => {
                let conn = if e.starts_with(crate::remote::PREFIX) {
                    Conn::Unreachable
                } else if not_running(&e) {
                    Conn::NotRunning
                } else {
                    Conn::Refused
                };
                Status { conn, problem: Some(e), gateway: None }
            }
        }
    }

    /// Enable hourly checks, pause them, request a scan or approve one exact route.
    pub fn discovery_planned(&self, action: &str, provider: &str, model: &str, plan: Option<&str>) -> Result<()> {
        if action != "refresh" {
            decide(Go::plan(plan), || {
                let v = self.call(json!({"cmd":"status"}))?;
                let d = &v["discovery"];
                let question = match action {
                    "enable" if d["enabled"] == false => "Check configured CLIs for models now and every hour? Current routes stay active. New models, including Claude catalog additions at startup, will need approval.".into(),
                    "pause" if d["enabled"] == true => "Pause hourly model checks? Existing approvals and routes stay active. New models will still require approval.".into(),
                    "approve" if d["enabled"] == true && d["scanning"] == false &&
                        d["candidates"][provider].as_array().is_some_and(|ids|ids.iter().any(|id|id==model)) =>
                        format!("Serve {model} through {provider} now and after restarts? All unrestricted clients gain access immediately. Restricted keys keep their model lists."),
                    _ => return Err(Error::invalid("Discovery changed. Refresh the Gateway overview.")),
                };
                Ok(Asked::new(question, format!("{}:{}:{}", v["pid"], v["listen"], v["state_dir"])))
            })?;
        }
        self.call(json!({"cmd":"discovery","action":action,"provider":provider,"model":model}))?;
        Ok(())
    }

    /// The runs in progress.
    pub fn runs(&self) -> Result<Vec<Run>> {
        let v = self.call(json!({"cmd": "status"}))?;
        Ok(v["runs"].as_array().into_iter().flatten().map(Run::of).collect())
    }

    /// Cancels one run (its client gets an error; a waiting one is ended).
    pub fn cancel_run(&self, id: &str, confirm: bool) -> Result<()> {
        if !confirm {
            return Err(Error::confirm(format!(
                "Cancel run {id}? Its CLI process is ended now and its client gets an error instead of the rest \
                 of the answer."
            )));
        }
        self.cancel_run_go(id, Go::Do)
    }

    /// [`Gateway::cancel_run`] tied to the plan the operator was asked about: `None` asks (the
    /// error carries the plan's token); the token does it if the run is still there.
    pub fn cancel_run_planned(&self, id: &str, plan: Option<&str>) -> Result<()> {
        self.cancel_run_go(id, Go::plan(plan))
    }

    fn cancel_run_go(&self, id: &str, go: Go) -> Result<()> {
        decide(go, || {
            let run =
                self.runs()?.into_iter().find(|r| r.id == id).ok_or_else(|| Error::invalid("no run has this id"))?;
            Ok(Asked::new(
                format!(
                    "Cancel run {id} ({}, key {}, {})? Its CLI process is ended now and its client gets an error \
                     instead of the rest of the answer.",
                    run.model, run.key, run.route
                ),
                format!("{}|{}|{}", run.id, run.key, run.model),
            ))
        })?;
        self.call(json!({"cmd": "cancel", "run": id})).map(|_| ())
    }

    /// Ends the runs that wait for tool results or are idle: one (by id), or all of them. How many.
    pub fn end_waiting(&self, id: Option<&str>, confirm: bool) -> Result<u64> {
        if !confirm {
            return Err(Error::confirm(match id {
                Some(id) => format!(
                    "End run {id}, which waits for its client's tool results or its session's next message? If one \
                     comes after all, the conversation goes on in a fresh run."
                ),
                None => "End every run that waits for tool results or is idle? A client that goes on after all gets \
                         a fresh run."
                    .to_string(),
            }));
        }
        Ok(self.call(json!({"cmd": "evict", "run": id}))?["evicted"].as_u64().unwrap_or(0))
    }

    /// [`Gateway::end_waiting`] tied to the plan: the token holds the runs that were waiting.
    pub fn end_waiting_planned(&self, id: Option<&str>, plan: Option<&str>) -> Result<u64> {
        decide(Go::plan(plan), || {
            let mut waiting: Vec<String> = self
                .runs()?
                .into_iter()
                .filter(|r| r.waiting_secs.is_some() && id.is_none_or(|id| r.id == id))
                .map(|r| r.id)
                .collect();
            waiting.sort();
            if waiting.is_empty() {
                return Err(Error::invalid(match id {
                    Some(_) => "no run with this id is waiting or idle",
                    None => "no run is waiting or idle",
                }));
            }
            let question = match id {
                Some(id) => format!(
                    "End run {id}, which waits for its client's tool results or its session's next message? If one \
                     comes after all, the conversation goes on in a fresh run."
                ),
                None => format!(
                    "End the {} runs that wait for tool results or are idle? A client that goes on after all gets a \
                     fresh run.",
                    waiting.len()
                ),
            };
            Ok(Asked::new(question, waiting.join(" ")))
        })?;
        Ok(self.call(json!({"cmd": "evict", "run": id}))?["evicted"].as_u64().unwrap_or(0))
    }

    /// Drains (new runs are refused with 503, follow-ups of running ones go on) or stops draining.
    pub fn drain(&self, on: bool, confirm: bool) -> Result<bool> {
        self.drain_go(on, Go::of(confirm))
    }

    /// [`Gateway::drain`] tied to the plan (stopping a drain is not asked).
    pub fn drain_planned(&self, on: bool, plan: Option<&str>) -> Result<bool> {
        self.drain_go(on, Go::plan(plan))
    }

    fn drain_go(&self, on: bool, go: Go) -> Result<bool> {
        if on {
            decide(go, || {
                Ok(Asked::new(
                    "Drain the gateway? New runs are refused with 503 until draining is switched off again; the tool \
                     results of runs in progress are still taken."
                        .to_string(),
                    "drain".to_string(),
                ))
            })?;
        }
        Ok(self.call(json!({"cmd": "drain", "on": on}))?["draining"] == true)
    }

    /// The keys file a local panel works on: the one named, else the one the running gateway
    /// uses, else the default.
    fn keys_path(&self) -> Result<PathBuf> {
        if let Some(path) = &self.keys {
            return Ok(path.clone());
        }
        if let Ok(v) = self.link.call(json!({"cmd": "status"})) {
            if let Some(file) = v["keys"]["file"].as_str() {
                return Ok(PathBuf::from(file));
            }
        }
        self.default_keys.clone().ok_or_else(|| Error::invalid("no keys file: give --keys"))
    }

    /// Asks a local running gateway to read the keys file now; what to say about it.
    fn reload(&self) -> &'static str {
        match self.link.call(json!({"cmd": "reload"})) {
            Ok(_) => " The running gateway has read the keys file again.",
            Err(_) => " No gateway answered; a running one reads the keys file again within seconds.",
        }
    }

    /// The named keys.
    pub fn keys(&self) -> Result<KeyList> {
        if self.is_remote() {
            let v = self.call(json!({"cmd": "keys"}))?;
            let keys = v["keys"].as_array().into_iter().flatten().map(Key::of).collect();
            return Ok(KeyList { file: v["file"].as_str().map(str::to_string), from_gateway: true, keys });
        }
        let path = self.keys_path()?;
        let file = KeyFile::load(&path).map_err(Error::failed)?;
        let keys = file.keys.iter().map(|k| Key::of(&crate::ctl::key_json(k))).collect();
        Ok(KeyList { file: Some(path.display().to_string()), from_gateway: false, keys })
    }

    /// Makes a key. The key is in the answer, once.
    pub fn create_key(&self, new: &NewKey) -> Result<MadeKey> {
        let label = new.label.trim();
        if !keys::valid_label(label) {
            return Err(Error::invalid("a label is 1 to 64 letters, digits, spaces, '.', '_', '-' or '@'"));
        }
        if new.expires_days.is_some_and(|d| !(1..=3650).contains(&d)) {
            return Err(Error::invalid("the expiry is 1 to 3650 days"));
        }
        if new.max_runs.is_some_and(|n| !(1..=1024).contains(&n)) {
            return Err(Error::invalid("max runs is 1 to 1024"));
        }
        let clean = |list: &Option<Vec<String>>| -> Option<Vec<String>> {
            list.as_ref().map(|l| l.iter().map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
        };
        let (models, routes) = (clean(&new.models), clean(&new.routes));
        if models.as_ref().is_some_and(|m| m.is_empty() || !m.iter().all(|m| crate::config::valid_model_name(m))) {
            return Err(Error::invalid("models are model names, like haiku or sonnet"));
        }
        if routes.as_ref().is_some_and(|r| r.is_empty() || r.iter().any(|r| !keys::ROUTES.contains(&r.as_str()))) {
            return Err(Error::invalid("routes are chat, responses, completions and messages"));
        }
        if self.is_remote() {
            // The far side takes the label and the options as one line, as `keys new` would.
            if label.split_whitespace().count() != 1 {
                return Err(Error::invalid("a key of a gateway on another machine takes a label without spaces"));
            }
            let mut line = label.to_string();
            if new.claude_mode != keys::KeyMode::Inherit {
                line += &format!(" --claude-mode {}", new.claude_mode.as_str());
            }
            if let Some(d) = new.expires_days {
                line += &format!(" --expires {d}");
            }
            if let Some(n) = new.max_runs {
                line += &format!(" --max-runs {n}");
            }
            if let Some(m) = &models {
                line += &format!(" --models {}", m.join(","));
            }
            if let Some(r) = &routes {
                line += &format!(" --routes {}", r.join(","));
            }
            let v = self.call(json!({"cmd": "key_new", "line": line}))?;
            let key = v["key"]
                .as_str()
                .filter(|k| !k.is_empty())
                .ok_or_else(|| Error::failed("the gateway's answer holds no key"))?;
            let host = self.link.host().unwrap_or("the other machine");
            return Ok(MadeKey {
                key: key.to_string(),
                label: v["label"].as_str().unwrap_or(label).to_string(),
                expires: new.expires_days.map(|d| keys::now() + d * 86_400),
                note: format!(
                    "It is shown only now and kept only as a hash in the keys file of the gateway on {host}, which \
                     uses it from now on."
                ),
            });
        }
        let path = self.keys_path()?;
        let options = KeyOptions {
            claude_mode: new.claude_mode,
            expires: new.expires_days.map(|d| keys::now() + d * 86_400),
            max_runs: new.max_runs.map(|n| n as usize),
            models,
            routes,
        };
        let (secret, record) = keys::update(&path, |f| f.generate(label, options)).map_err(Error::invalid)?;
        Ok(MadeKey {
            key: secret.expose().to_string(),
            label: record.label,
            expires: record.expires,
            note: format!("It is shown only now and kept only as a hash in {}.{}", path.display(), self.reload()),
        })
    }

    /// The live key a name (id or label; an id wins) stands for, as `keys::KeyFile` finds it.
    fn live_key(&self, name: &str) -> Result<Key> {
        let list = self.keys()?.keys;
        let live = || list.iter().filter(|k| k.live);
        live()
            .find(|k| k.id == name)
            .or_else(|| live().find(|k| k.label == name))
            .cloned()
            .ok_or_else(|| Error::invalid("no live key has this label or id"))
    }

    /// Revokes a key, by label or id (an id wins). Its runs go on; its next request is refused.
    pub fn revoke_key(&self, name: &str, confirm: bool) -> Result<KeyChange> {
        if !confirm {
            return Err(Error::confirm(format!(
                "Revoke the key {name}? Every client that uses it is refused from its next request on. Runs it \
                 started go on. This cannot be undone: the client needs a new key."
            )));
        }
        self.revoke_key_now(name)
    }

    /// [`Gateway::revoke_key`] tied to the plan: the token holds the key the name stood for when
    /// the operator was asked.
    pub fn revoke_key_planned(&self, name: &str, plan: Option<&str>) -> Result<KeyChange> {
        decide(Go::plan(plan), || {
            let k = self.live_key(name)?;
            Ok(Asked::new(
                format!(
                    "Revoke the key {} ({})? Every client that uses it is refused from its next request on. Runs it \
                     started go on. This cannot be undone: the client needs a new key.",
                    k.label, k.id
                ),
                format!("{}|{}|{}", k.id, k.label, k.created),
            ))
        })?;
        self.revoke_key_now(name)
    }

    fn revoke_key_now(&self, name: &str) -> Result<KeyChange> {
        if self.is_remote() {
            let v = self.call(json!({"cmd": "key_revoke", "name": name}))?;
            return Ok(KeyChange {
                note: format!(
                    "revoked {} ({}); its runs go on, its next request is refused",
                    v["label"].as_str().unwrap_or(""),
                    v["id"].as_str().unwrap_or("")
                ),
            });
        }
        let path = self.keys_path()?;
        let record = keys::update(&path, |f| f.revoke(name)).map_err(Error::invalid)?;
        Ok(KeyChange {
            note: format!(
                "revoked {} ({}); its runs go on, its next request is refused.{}",
                record.label,
                record.id,
                self.reload()
            ),
        })
    }

    /// A new key for a label, the old one revoked and the limits kept. `expires_days` gives it a
    /// new expiry (needed for a key that has expired). The new key is in the answer, once.
    pub fn rotate_key(&self, name: &str, expires_days: Option<u64>, confirm: bool) -> Result<MadeKey> {
        if expires_days.is_some_and(|d| !(1..=3650).contains(&d)) {
            return Err(Error::invalid("the expiry is 1 to 3650 days"));
        }
        if !confirm {
            return Err(Error::confirm(format!(
                "Rotate the key {name}? A new key is made with the same label and limits and shown once; the old \
                 key is revoked at once, so every client that uses it is refused until it is given the new one."
            )));
        }
        self.rotate_key_now(name, expires_days)
    }

    /// [`Gateway::rotate_key`] tied to the plan: the token holds the key the name stood for.
    pub fn rotate_key_planned(&self, name: &str, expires_days: Option<u64>, plan: Option<&str>) -> Result<MadeKey> {
        if expires_days.is_some_and(|d| !(1..=3650).contains(&d)) {
            return Err(Error::invalid("the expiry is 1 to 3650 days"));
        }
        decide(Go::plan(plan), || {
            let k = self.live_key(name)?;
            Ok(Asked::new(
                format!(
                    "Rotate the key {} ({})? A new key is made with the same label and limits and shown once; the \
                     old key is revoked at once, so every client that uses it is refused until it is given the new \
                     one.{}",
                    k.label,
                    k.id,
                    expires_days.map(|d| format!(" The new key expires in {d} days.")).unwrap_or_default()
                ),
                format!("{}|{}|{}|{expires_days:?}", k.id, k.label, k.created),
            ))
        })?;
        self.rotate_key_now(name, expires_days)
    }

    fn rotate_key_now(&self, name: &str, expires_days: Option<u64>) -> Result<MadeKey> {
        if self.is_remote() {
            let v = self.call(json!({"cmd": "key_rotate", "name": name, "expires_days": expires_days}))?;
            let key = v["key"]
                .as_str()
                .filter(|k| !k.is_empty())
                .ok_or_else(|| Error::failed("the gateway's answer holds no key"))?;
            let host = self.link.host().unwrap_or("the other machine");
            return Ok(MadeKey {
                key: key.to_string(),
                label: v["label"].as_str().unwrap_or(name).to_string(),
                expires: v["expires"].as_u64(),
                note: format!(
                    "The old key is revoked. The new one is shown only now and kept only as a hash in the keys file \
                     of the gateway on {host}."
                ),
            });
        }
        let path = self.keys_path()?;
        let expires = expires_days.map(|d| keys::now() + d * 86_400);
        let (secret, record) = keys::update(&path, |f| f.rotate(name, expires)).map_err(Error::invalid)?;
        Ok(MadeKey {
            key: secret.expose().to_string(),
            label: record.label,
            expires: record.expires,
            note: format!(
                "The old key is revoked. The new one is shown only now and kept only as a hash in {}.{}",
                path.display(),
                self.reload()
            ),
        })
    }

    /// Takes the revoked keys out of the file.
    pub fn prune_keys(&self, confirm: bool) -> Result<KeyChange> {
        if !confirm {
            return Err(Error::confirm(
                "Remove the revoked keys from the keys file? They are refused already; afterwards the list no longer \
                 shows them.",
            ));
        }
        self.prune_keys_now()
    }

    /// [`Gateway::prune_keys`] tied to the plan: the token holds the revoked keys there were.
    pub fn prune_keys_planned(&self, plan: Option<&str>) -> Result<KeyChange> {
        decide(Go::plan(plan), || {
            let revoked: Vec<String> = self.keys()?.keys.into_iter().filter(|k| !k.live).map(|k| k.id).collect();
            if revoked.is_empty() {
                return Err(Error::invalid("no key is revoked: there is nothing to remove"));
            }
            Ok(Asked::new(
                format!(
                    "Remove the {} revoked keys from the keys file? They are refused already; afterwards the list no \
                     longer shows them.",
                    revoked.len()
                ),
                revoked.join(" "),
            ))
        })?;
        self.prune_keys_now()
    }

    fn prune_keys_now(&self) -> Result<KeyChange> {
        if self.is_remote() {
            let v = self.call(json!({"cmd": "key_prune"}))?;
            return Ok(KeyChange { note: format!("removed {} revoked keys", v["removed"].as_u64().unwrap_or(0)) });
        }
        let path = self.keys_path()?;
        let removed = keys::update(&path, |f| Ok(f.prune())).map_err(Error::failed)?;
        Ok(KeyChange { note: format!("removed {removed} revoked keys from {}.{}", path.display(), self.reload()) })
    }

    /// The usage of today and the `days - 1` days before it (UTC), 1 to 400. When no gateway
    /// answers, a local panel reads the usage file.
    pub fn usage(&self, days: u64) -> Result<Usage> {
        let days = days.clamp(1, 400);
        match self.link.call(json!({"cmd": "usage", "days": days})) {
            Ok(v) => Ok(Usage::of(&v["usage"], true)),
            Err(e) => match &self.state_dir {
                Some(dir) if not_running(&e) => {
                    let (history, _) = crate::usage::History::load(&dir.join("usage.json"));
                    Ok(Usage::of(&history.summary(days as usize, keys::now()), false))
                }
                _ => Err(Error::link(e)),
            },
        }
    }

    /// The tunnel switch.
    pub fn public(&self) -> Result<Public> {
        Ok(Public::of(&self.call(json!({"cmd": "public"}))?["public"]))
    }

    /// Switches public access. Both ways ask first (on exposes the gateway through the tunnel
    /// again); `cancel_public` also ends the runs that came in through the tunnel.
    pub fn set_public(&self, on: bool, cancel_public: bool, confirm: bool) -> Result<PublicChange> {
        self.set_public_go(on, cancel_public, Go::of(confirm))
    }

    /// [`Gateway::set_public`] tied to the plan the operator was asked about.
    pub fn set_public_planned(&self, on: bool, cancel_public: bool, plan: Option<&str>) -> Result<PublicChange> {
        self.set_public_go(on, cancel_public, Go::plan(plan))
    }

    fn set_public_go(&self, on: bool, cancel_public: bool, go: Go) -> Result<PublicChange> {
        if on && cancel_public {
            return Err(Error::invalid("cancelling the public runs goes with switching public access off"));
        }
        decide(go, || {
            let p = self.public()?;
            if !p.configured {
                return Err(Error::invalid(format!(
                    "{}: nothing is public, so the switch has no effect",
                    crate::public::NOT_CONFIGURED
                )));
            }
            let proxies = p.trusted_proxies.join(", ");
            let question = if on {
                format!(
                    "Switch public access on? Requests that come through the tunnel (through {proxies}) are let in \
                     again: the gateway can be reached from the internet, as far as Cloudflare Access, the lists at \
                     Cloudflare and its keys let anyone through."
                )
            } else {
                let runs = match (p.runs, cancel_public) {
                    (0, _) => String::new(),
                    (n, true) => format!(" The {n} runs that came in through the tunnel are cancelled now."),
                    (n, false) => format!(
                        " The {n} runs that came in through the tunnel are not ended: they finish, or wait for tool \
                         results that can no longer come."
                    ),
                };
                format!(
                    "Switch public access off? Every request that comes through the tunnel (through {proxies}) is \
                     refused with 503 until it is switched on again; the LAN and this machine are not touched, and \
                     the tunnel itself keeps running.{runs}"
                )
            };
            Ok(Asked::new(question, format!("{on}|{cancel_public}|{}|{proxies}", p.on)))
        })?;
        let v = self.call(json!({"cmd": "set_public", "on": on, "cancel_public": cancel_public}))?;
        let public = Public::of(&v["public"]);
        let cancelled = v["cancelled"].as_u64().unwrap_or(0);
        let note = if on {
            "public access ON: public requests are let in again".to_string()
        } else {
            format!("public access OFF: public requests are refused; {cancelled} public runs cancelled")
        };
        Ok(PublicChange { public, cancelled, note })
    }

    /// Who came through the tunnel lately, each address marked with what blocks it at Cloudflare
    /// as last read there (by [`Gateway::firewall`] or a change); this call does not ask Cloudflare.
    pub fn recent(&self) -> Result<Recent> {
        let v = self.link.call(json!({"cmd": "recent"})).map_err(|e| {
            if e == "unknown command" {
                Error::failed("this gateway is older than the panel and does not report recent addresses")
            } else {
                Error::link(e)
            }
        })?;
        let snapshot = self.seen.lock().unwrap_or_else(|e| e.into_inner()).snapshot.clone();
        let covering = |address: &str, nets: &[Net]| -> Option<String> {
            let net = Net::parse(address).ok()?;
            nets.iter().find(|b| b.contains(&net)).map(ToString::to_string)
        };
        let nets = |list: List| snapshot.as_ref().map(|s| s.nets(list).to_vec()).unwrap_or_default();
        let (blocked, allowed) = (nets(List::Block), nets(List::Allow));
        let visitors: Vec<Visitor> = v["recent"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| {
                let address = r["address"].as_str().unwrap_or("").to_string();
                let allowed_by = covering(&address, &allowed);
                Visitor {
                    blocked_by: covering(&address, &blocked),
                    outside_allow_list: !allowed.is_empty() && allowed_by.is_none(),
                    allowed_by,
                    count: r["count"].as_u64().unwrap_or(0),
                    denied: r["denied"].as_u64().unwrap_or(0),
                    first: r["first"].as_u64().unwrap_or(0),
                    last: r["last"].as_u64().unwrap_or(0),
                    key: r["key"].as_str().unwrap_or("").to_string(),
                    locked: r["locked"] == true,
                    proxy: r["proxy"] == true,
                    address,
                }
            })
            .collect();
        let configured = v["configured"] == true;
        let note = if !configured {
            Some(format!("{}: no request is public, so there are no addresses to show", crate::public::NOT_CONFIGURED))
        } else if visitors.is_empty() {
            Some("no public request has come through the trusted proxy since the gateway started".to_string())
        } else {
            None
        };
        Ok(Recent {
            configured,
            max: v["max"].as_u64().unwrap_or(0),
            now: v["now"].as_u64().unwrap_or(0),
            visitors,
            note,
        })
    }

    /// The gateway's log lines after line `after` (0: its last ones), at most 500.
    pub fn log(&self, after: u64) -> Result<LogLines> {
        let v = self.call(json!({"cmd": "logs", "after": after}))?;
        let lines = v["lines"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| Some(LogLine { n: l[0].as_u64()?, text: l[1].as_str()?.to_string() }))
            .collect();
        Ok(LogLines { lines })
    }

    // ---- limits ----

    /// The gateway's limits: each one's value now, whether it changes while the gateway runs,
    /// what it is, and the config file a change can be saved to.
    pub fn limits(&self) -> Result<LimitsView> {
        match self.link.call(json!({"cmd": "limits"})) {
            Ok(v) => Ok(limits_of(&v)),
            Err(e) if e == "unknown command" => {
                // A gateway older than the panel: the limits from its status, nothing to save to.
                let v = self.call(json!({"cmd": "status"}))?;
                let live: Vec<&str> =
                    v["live_limits"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                let limits = crate::limits::SPECS
                    .iter()
                    .filter(|s| !v["limits"][s.name].is_null())
                    .map(|s| info_of(s, crate::limits::text_of(&v["limits"][s.name]), live.contains(&s.name), false))
                    .collect();
                Ok(LimitsView {
                    limits,
                    config_file: None,
                    note: Some(
                        "this gateway is older than the panel: its live limits can be changed, but not saved to last \
                         a restart"
                            .into(),
                    ),
                })
            }
            Err(e) => Err(Error::link(e)),
        }
    }

    /// Changes one live limit of the running gateway, tied to the plan the operator was asked
    /// about (the question says the old value and the new, and that runs in progress keep theirs).
    /// `save`: also write the live limits into the gateway's config file, so the change outlasts a
    /// restart (the question says where, and warns when the command line would win over the file
    /// or there is no file).
    pub fn set_limit_planned(&self, name: &str, value: &str, save: bool, plan: Option<&str>) -> Result<LimitChange> {
        let value = value.trim();
        if let Some(account) = name.strip_prefix(crate::account_names::PREFIX) {
            crate::account_names::validate(value).map_err(Error::invalid)?;
            let mut old = String::new();
            decide(Go::plan(plan), || {
                old = self
                    .limits()?
                    .limits
                    .into_iter()
                    .find(|l| l.name == name)
                    .ok_or_else(|| Error::invalid("Unknown Claude account"))?
                    .value;
                Ok(Asked {
                    question: format!("Change Claude model names for {account} from {old} to {value}? This saves immediately. Clients using the previous names must refresh their models."),
                    state: format!("{name}|{old}|{value}"),
                    warnings: vec![],
                })
            })?;
            self.call(json!({"cmd":"account_names","account":account,"old":old,"value":value}))?;
            return Ok(LimitChange {
                name: name.into(),
                value: value.into(),
                saved_to: None,
                note: format!("Saved model names for {account}. Refresh your client's models."),
            });
        }
        crate::limits::check(name, value).map_err(Error::invalid)?;
        decide(Go::plan(plan), || {
            let view = self.limits()?;
            let info = view
                .limits
                .iter()
                .find(|l| l.name == name)
                .ok_or_else(|| Error::invalid(format!("{name} is not a limit")))?;
            if !info.live {
                return Err(Error::invalid(format!(
                    "{name} cannot be changed while the gateway runs: it takes effect when it starts again"
                )));
            }
            if info.value == value && !save {
                return Err(Error::invalid(format!("{name} is {} already", shown(info, value))));
            }
            let mut question = if info.value == value {
                format!("Keep {name} at {}?", shown(info, value))
            } else {
                format!(
                    "Change {name} from {} to {}? Runs in progress keep the limits they started with; new runs get the \
                     new one.",
                    shown(info, &info.value),
                    shown(info, value)
                )
            };
            let mut warnings = Vec::new();
            match (&view.config_file, save) {
                (Some(file), true) => {
                    question +=
                        &format!(" The live limits are saved to {file} too, so the change lasts after a restart.");
                    if info.on_command_line {
                        warnings.push(format!(
                            "--{name} is also on the gateway's command line, which wins over {file} when it starts: \
                             take it out of the service (see README, \"Limits that outlast a restart\"), or the change \
                             is lost at a restart."
                        ));
                    }
                }
                (None, true) => warnings.push(format!(
                    "The gateway was started without --config: there is no file to save {name} in, so the change \
                     lasts until the gateway stops (see README, \"Limits that outlast a restart\")."
                )),
                (_, false) => question += " It lasts until the gateway stops.",
            }
            let state = format!("{name}|{}|{value}|{save}|{:?}|{}", info.value, view.config_file, info.on_command_line);
            Ok(Asked { question, state, warnings })
        })?;
        let v = self.call(json!({"cmd": "set", "name": name, "value": value, "save": save}))?;
        let saved_to = v["saved"].as_str().map(str::to_string);
        let mut note = format!("{name} is {value} now");
        match (&saved_to, v["save_error"].as_str()) {
            (Some(file), _) => note += &format!(" and saved to {file}"),
            (None, Some(e)) => note += &format!(", but it was not saved: {e}"),
            (None, None) if save => note += ", until the gateway stops (it has no config file to save it in)",
            _ => {}
        }
        Ok(LimitChange { name: name.to_string(), value: value.to_string(), saved_to, note })
    }

    /// Writes the gateway's live limits as they are now into its config file, tied to the plan.
    pub fn save_limits_planned(&self, plan: Option<&str>) -> Result<LimitChange> {
        decide(Go::plan(plan), || {
            let view = self.limits()?;
            let Some(file) = &view.config_file else {
                return Err(Error::invalid(crate::admin::NO_CONFIG_FILE));
            };
            let live: Vec<&LimitInfo> =
                view.limits.iter().filter(|l| l.live && l.kind != crate::limits::Kind::Pattern).collect();
            let question = format!(
                "Save the gateway's {} live limits as they are now to {file}? Every other line of the file is kept; \
                 when the gateway starts again it reads them from there.",
                live.len()
            );
            let given: Vec<String> =
                live.iter().filter(|l| l.on_command_line).map(|l| format!("--{}", l.name)).collect();
            let warnings = if given.is_empty() {
                Vec::new()
            } else {
                vec![format!(
                    "{} also on the gateway's command line, which wins over {file} when it starts: take {} out of \
                     the service (see README, \"Limits that outlast a restart\").",
                    given.join(", ") + if given.len() == 1 { " is" } else { " are" },
                    if given.len() == 1 { "it" } else { "them" }
                )]
            };
            let state = live.iter().map(|l| format!("{}={}", l.name, l.value)).collect::<Vec<_>>().join(" ");
            Ok(Asked { question, state: format!("{file}|{state}"), warnings })
        })?;
        let v = self.call(json!({"cmd": "save_limits"}))?;
        let file = v["saved"].as_str().unwrap_or("").to_string();
        Ok(LimitChange {
            name: String::new(),
            value: String::new(),
            note: format!("the live limits were saved to {file}"),
            saved_to: Some(file),
        })
    }

    /// Gives a key other limits of its own (runs at once, models, routes, expiry), tied to the
    /// plan: the question says what changes, from the key's next request on.
    pub fn update_key_planned(&self, edit: &KeyEdit, plan: Option<&str>) -> Result<KeyChange> {
        let limits = key_limits_of(edit)?;
        let mut target: Option<Key> = None;
        decide(Go::plan(plan), || {
            let k = self.live_key(&edit.name)?;
            let words = |max_runs: Option<u64>, models: Option<&[String]>, routes: Option<&[String]>| {
                let w = crate::ctl::key_limits(max_runs, models, routes);
                if w.is_empty() {
                    "none of its own".to_string()
                } else {
                    w
                }
            };
            let before = words(k.max_runs, k.models.as_deref(), k.routes.as_deref());
            let after = words(edit.max_runs, limits.models.as_deref(), limits.routes.as_deref());
            let mut changes = Vec::new();
            if let Some(mode) = limits.claude_mode.filter(|m| *m != k.claude_mode) {
                changes.push(format!("Claude mode from {} to {}", k.claude_mode.as_str(), mode.as_str()));
            }
            if before != after {
                changes.push(format!("its own limits from \"{before}\" to \"{after}\""));
            }
            match (edit.never_expires, edit.expires_days) {
                (true, _) if k.expires.is_some() => changes.push("it never expires".to_string()),
                (false, Some(d)) => changes.push(format!("it expires in {d} days")),
                _ => {}
            }
            if changes.is_empty() {
                return Err(Error::invalid("nothing would change"));
            }
            let question = format!(
                "Change the key {} ({}): {}? It applies from the key's next request; runs it started keep their \
                 limits.",
                k.label,
                k.id,
                changes.join("; ")
            );
            let state = format!("{}|{}|{}|{before}|{after}|{:?}|{:?}", k.id, k.label, k.created, k.expires, edit);
            target = Some(k);
            Ok(Asked::new(question, state))
        })?;
        let id = match target {
            Some(k) => k.id,
            None => self.live_key(&edit.name)?.id,
        };
        if self.is_remote() {
            let expires = match (edit.never_expires, edit.expires_days) {
                (true, _) => json!("never"),
                (false, Some(d)) => json!(d),
                (false, None) => json!("keep"),
            };
            // An older gateway must reject an override instead of silently ignoring it.
            let cmd = if limits.claude_mode.is_some() { "key_set_mode" } else { "key_set" };
            let v = self
                .call(json!({"cmd": cmd,"claude_mode":limits.claude_mode, "name": id, "max_runs": limits.max_runs,
                "models": limits.models, "routes": limits.routes, "expires": expires}))?;
            return Ok(KeyChange {
                note: format!(
                    "changed the limits of {} ({}); its next request is held to them",
                    v["label"].as_str().unwrap_or(""),
                    v["id"].as_str().unwrap_or("")
                ),
            });
        }
        let path = self.keys_path()?;
        let record = keys::update(&path, |f| f.set_limits(&id, &limits)).map_err(Error::invalid)?;
        Ok(KeyChange {
            note: format!(
                "changed the limits of {} ({}); its next request is held to them.{}",
                record.label,
                record.id,
                self.reload()
            ),
        })
    }

    fn settings(&self) -> Result<&Settings> {
        self.cloudflare.as_ref().ok_or_else(|| {
            Error::new(
                ErrorKind::NotSetUp,
                format!(
                    "Cloudflare is not set up: {}",
                    self.cloudflare_note.as_deref().unwrap_or(cloudflare::HOW_TO_ENABLE)
                ),
            )
        })
    }

    fn remember(&self, snapshot: &Snapshot) {
        self.seen.lock().unwrap_or_else(|e| e.into_inner()).snapshot = Some(snapshot.clone());
    }

    fn firewall_of(&self, settings: &Settings, snapshot: &Snapshot, note: Option<String>) -> Firewall {
        self.remember(snapshot);
        Firewall {
            zone: settings.zone.clone(),
            host: settings.host.clone(),
            block: RuleView::of(&snapshot.block),
            allow: RuleView::of(&snapshot.allow),
            other_rules: snapshot.others,
            note,
        }
    }

    /// What Cloudflare holds of the gateway's (its block list and its allow list), read from there.
    pub fn firewall(&self) -> Result<Firewall> {
        let settings = self.settings()?;
        let snapshot = cloudflare::read(self.transport.as_ref(), settings).map_err(Error::failed)?;
        Ok(self.firewall_of(settings, &snapshot, None))
    }

    /// Adds (`add`) an address or a CIDR to one of the gateway's lists at Cloudflare, or takes it
    /// out: [`List::Block`] blocks it, [`List::Allow`] lets it through where every address that
    /// is not on that list is refused. Without `confirm` the error's message is exactly what will
    /// change. `overwrite`: a rule that was changed by hand is replaced (only when adding). What
    /// comes back is what Cloudflare holds afterwards, read from it.
    pub fn change_list(
        &self,
        list: List,
        address: &str,
        add: bool,
        overwrite: bool,
        confirm: bool,
    ) -> Result<Firewall> {
        self.change_list_go(list, address, add, overwrite, Go::of(confirm))
    }

    /// [`Gateway::change_list`] tied to the plan: the token holds what Cloudflare held when the
    /// operator was asked, so a change made meanwhile is said instead of overridden. The
    /// warnings are apart from the question.
    pub fn change_list_planned(
        &self,
        list: List,
        address: &str,
        add: bool,
        overwrite: bool,
        plan: Option<&str>,
    ) -> Result<Firewall> {
        self.change_list_go(list, address, add, overwrite, Go::plan(plan))
    }

    fn change_list_go(&self, list: List, address: &str, add: bool, overwrite: bool, go: Go) -> Result<Firewall> {
        if overwrite && !add {
            return Err(Error::invalid("taking an address out never replaces a rule that was changed by hand"));
        }
        let net = Net::parse(address).map_err(Error::invalid)?;
        let settings = self.settings()?;
        let before = cloudflare::read(self.transport.as_ref(), settings).map_err(Error::failed)?;
        self.remember(&before);
        let after = cloudflare::plan(&before, list, net, add, overwrite, &settings.host).map_err(Error::invalid)?;
        decide(go, || {
            let question = cloudflare::sentence(&before, list, net, add, &after, settings);
            let mut warnings = Vec::new();
            let host = &settings.host;
            match (list, add, before.nets(list).is_empty(), after.is_empty()) {
                (List::Allow, true, true, _) => warnings.push(format!(
                    "Every address that is not on the allow list will be refused at Cloudflare for {host}, \
                     whatever Cloudflare Access says."
                )),
                (List::Allow, false, _, true) => warnings.push(format!(
                    "{host} will be open to every address again, as far as Cloudflare Access, the block list and \
                     the keys let it."
                )),
                _ => {}
            }
            let state = format!("{:?}|{:?}|{}", before.block, before.allow, before.others);
            Ok(Asked { question, state, warnings })
        })?;
        let now = cloudflare::change(self.transport.as_ref(), settings, list, net, add, overwrite).map_err(|e| {
            if let Ok(fresh) = cloudflare::read(self.transport.as_ref(), settings) {
                self.remember(&fresh);
            }
            Error::failed(e)
        })?;
        let count = now.nets(list).len();
        let addresses = if count == 1 { "1 address".to_string() } else { format!("{count} addresses") };
        let note = match (list, add) {
            (List::Block, true) => format!("blocked {net} at Cloudflare, which now blocks {addresses}"),
            (List::Block, false) => format!("unblocked {net} at Cloudflare, which now blocks {addresses}"),
            (List::Allow, true) => format!("allowed {net} at Cloudflare, which now lets {addresses} through"),
            (List::Allow, false) if count == 0 => {
                format!("took {net} out of the allowed addresses: there is no allow list any more")
            }
            (List::Allow, false) => {
                format!("took {net} out of the allowed addresses at Cloudflare, which now lets {addresses} through")
            }
        };
        Ok(self.firewall_of(settings, &now, Some(note)))
    }

    fn access_settings(&self) -> Result<&Settings> {
        let settings = self.settings()?;
        if settings.account.is_none() {
            return Err(Error::new(
                ErrorKind::NotSetUp,
                format!("Cloudflare Access is not set up: {}", crate::access::HOW_TO_ENABLE),
            ));
        }
        Ok(settings)
    }

    /// What Cloudflare Access holds for the gateway's hostname: the applications that cover it,
    /// with their policies, and the account's reusable policies to choose from.
    pub fn access(&self) -> Result<AccessView> {
        let settings = self.access_settings()?;
        crate::access::read(self.transport.as_ref(), settings).map_err(Error::failed)
    }

    /// Gives an Access application of the gateway's hostname exactly these reusable policies
    /// (names or ids), in this order of precedence. `app` names the application (name or id); it
    /// may be left out when only one covers the hostname. Without `confirm` the error's message
    /// says exactly what will change, with a warning when none of the policies lets anyone in or
    /// one of them includes everyone. Only the application's list of policies is written; it is
    /// saved to a backup file first. What comes back is what Cloudflare holds afterwards.
    pub fn set_access_policies(&self, app: Option<&str>, policies: &[String], confirm: bool) -> Result<AccessChanged> {
        let settings = self.access_settings()?;
        let backups = self
            .backup_dir
            .clone()
            .ok_or_else(|| Error::failed("there is no folder of the operator's config file to keep the backup in"))?;
        let plan =
            crate::access::plan(self.transport.as_ref(), settings, app, policies, &backups).map_err(|e| match e {
                crate::access::NotPlanned::Choice(m) => Error::invalid(m),
                crate::access::NotPlanned::Failed(m) => Error::failed(m),
            })?;
        if !confirm {
            let mut question = plan.question.clone();
            for w in &plan.warnings {
                question += &format!(" WARNING: {w}");
            }
            return Err(Error::confirm(question));
        }
        crate::access::apply(self.transport.as_ref(), settings, &plan, &backups).map_err(Error::failed)
    }

    /// [`Gateway::set_access_policies`] tied to the plan: the token holds the application as it
    /// was when the operator was asked (its policies and when it last changed) and the choice;
    /// the warnings are apart from the question.
    pub fn set_access_policies_planned(
        &self,
        app: Option<&str>,
        policies: &[String],
        plan: Option<&str>,
    ) -> Result<AccessChanged> {
        let settings = self.access_settings()?;
        let backups = self
            .backup_dir
            .clone()
            .ok_or_else(|| Error::failed("there is no folder of the operator's config file to keep the backup in"))?;
        let planned =
            crate::access::plan(self.transport.as_ref(), settings, app, policies, &backups).map_err(|e| match e {
                crate::access::NotPlanned::Choice(m) => Error::invalid(m),
                crate::access::NotPlanned::Failed(m) => Error::failed(m),
            })?;
        decide(Go::plan(plan), || {
            let ids: Vec<&str> = planned.chosen.iter().map(|p| p.id.as_str()).collect();
            Ok(Asked {
                question: planned.question.clone(),
                state: format!("{}|{}|{}", planned.raw, planned.app.id, ids.join(" ")),
                warnings: planned.warnings.clone(),
            })
        })?;
        crate::access::apply(self.transport.as_ref(), settings, &planned, &backups).map_err(Error::failed)
    }
}

/// A limit's value with its unit, for a question.
fn shown(info: &LimitInfo, value: &str) -> String {
    match info.kind {
        crate::limits::Kind::Seconds => match value.parse::<u64>() {
            Ok(n) => format!("{value} s ({})", crate::ctl::duration(n)),
            Err(_) => value.to_string(),
        },
        crate::limits::Kind::Number if !info.unit.is_empty() => format!("{value} {}", info.unit),
        _ => value.to_string(),
    }
}

fn info_of(spec: &crate::limits::Spec, value: String, live: bool, on_command_line: bool) -> LimitInfo {
    LimitInfo {
        name: spec.name.to_string(),
        value,
        live,
        kind: spec.kind,
        unit: spec.unit.to_string(),
        min: spec.min,
        max: spec.max,
        options: spec.options.iter().map(|o| o.to_string()).collect(),
        help: spec.help.to_string(),
        on_command_line,
    }
}

/// The limits the gateway's `limits` answer holds: the gateway's values and which are live, with
/// this panel's account of what each one is.
fn limits_of(v: &Value) -> LimitsView {
    let mut limits: Vec<_> = v["limits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| {
            let spec = crate::limits::spec(l["name"].as_str()?)?;
            Some(info_of(
                spec,
                l["value"].as_str().unwrap_or("").to_string(),
                l["live"] == true,
                l["on_command_line"] == true,
            ))
        })
        .collect();
    if let Some(accounts) = v["account_names"].as_object() {
        for (name, value) in accounts {
            limits.push(LimitInfo {
                name: format!("{}{name}", crate::account_names::PREFIX),
                value: value.as_str().unwrap_or("off").to_owned(),
                live: true,
                kind: crate::limits::Kind::Pattern,
                unit: String::new(),
                min: 0,
                max: 32,
                options: vec![],
                help: crate::account_names::HELP.into(),
                on_command_line: false,
            });
        }
    }
    LimitsView { limits, config_file: v["config_file"].as_str().map(str::to_string), note: None }
}

/// A key edit checked and made into the keys file's terms.
fn key_limits_of(edit: &KeyEdit) -> Result<keys::KeyLimits> {
    if edit.max_runs.is_some_and(|n| !(1..=1024).contains(&n)) {
        return Err(Error::invalid("runs at once is 1 to 1024, or none of its own"));
    }
    if edit.expires_days.is_some_and(|d| !(1..=3650).contains(&d)) {
        return Err(Error::invalid("the expiry is 1 to 3650 days"));
    }
    if edit.never_expires && edit.expires_days.is_some() {
        return Err(Error::invalid("a key either never expires or expires in a number of days"));
    }
    let clean = |list: &Option<Vec<String>>| -> Option<Vec<String>> {
        list.as_ref().map(|l| l.iter().map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
    };
    let (models, routes) = (clean(&edit.models), clean(&edit.routes));
    if models.as_ref().is_some_and(|m| m.is_empty() || !m.iter().all(|m| crate::config::valid_model_name(m))) {
        return Err(Error::invalid("models are model names, like haiku or sonnet"));
    }
    if routes.as_ref().is_some_and(|r| r.is_empty() || r.iter().any(|r| !keys::ROUTES.contains(&r.as_str()))) {
        return Err(Error::invalid("routes are chat, responses, completions and messages"));
    }
    let expires = match (edit.never_expires, edit.expires_days) {
        (true, _) => keys::Expiry::Never,
        (false, Some(d)) => keys::Expiry::At(keys::now() + d * 86_400),
        (false, None) => keys::Expiry::Keep,
    };
    Ok(keys::KeyLimits {
        claude_mode: edit.claude_mode,
        max_runs: edit.max_runs.map(|n| n as usize),
        models,
        routes,
        expires,
    })
}

#[cfg(test)]
mod tests;
