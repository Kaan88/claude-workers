//! What the panel asks to have done, and what comes back.
//!
//! Every call to the gateway, every piece of work on the keys file and every call to Cloudflare
//! is a [`Job`] that runs on a short-lived thread and comes back as a [`Reply`], so the screen
//! never waits. This is the only part of the panel that touches anything outside it.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::cloudflare::{self, Net, Settings, Snapshot, Transport};
use crate::keys::{self, KeyFile};
use crate::remote::Link;
use crate::secret::Secret;

/// What the screen asks the workers to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    /// One admin request; the tag says where the answer goes.
    Admin(Tag, Value),
    /// Read the keys.
    ListKeys,
    /// Make a key: the label and the options as `keys new` takes them.
    NewKey(String),
    Revoke(String),
    Rotate(String),
    /// Read the usage file (no gateway answers).
    UsageFile(usize),
    /// Read what Cloudflare holds.
    CfRead,
    /// Block or unblock one address at Cloudflare, then read back what it holds.
    CfChange {
        net: Net,
        block: bool,
        overwrite: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tag {
    Status,
    Usage,
    Logs,
    Health,
    SelfTest,
    /// The client addresses of the last public requests.
    Recent,
    /// A control action: its answer goes to the message line.
    Action,
}

/// A key as the panel shows it: never the key itself, nor its hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRow {
    pub id: String,
    pub label: String,
    pub created: u64,
    pub expires: Option<u64>,
    pub revoked: Option<u64>,
    pub max_runs: Option<u64>,
    pub models: Option<Vec<String>>,
    pub routes: Option<Vec<String>>,
}

impl KeyRow {
    /// From what `ctl::key_json` gives.
    pub fn of(k: &Value) -> KeyRow {
        let list = |name: &str| -> Option<Vec<String>> {
            k[name].as_array().map(|l| l.iter().filter_map(Value::as_str).map(str::to_string).collect())
        };
        KeyRow {
            id: k["id"].as_str().unwrap_or("").to_string(),
            label: k["label"].as_str().unwrap_or("").to_string(),
            created: k["created"].as_u64().unwrap_or(0),
            expires: k["expires"].as_u64(),
            revoked: k["revoked"].as_u64(),
            max_runs: k["max_runs"].as_u64(),
            models: list("models"),
            routes: list("routes"),
        }
    }

    pub fn live(&self) -> bool {
        self.revoked.is_none()
    }

    pub fn state(&self) -> String {
        crate::ctl::key_state(self.expires, self.revoked)
    }

    pub fn limits(&self) -> String {
        crate::ctl::key_limits(self.max_runs, self.models.as_deref(), self.routes.as_deref())
    }
}

/// What comes back.
#[derive(Debug)]
pub enum Reply {
    Admin(Tag, Result<Value, String>),
    Keys(Result<Vec<KeyRow>, String>),
    /// A key made or rotated: shown once.
    Made(Result<(Secret, String), String>),
    /// A revoke, or a reload's note.
    Note(String),
    UsageFile(Value),
    /// What Cloudflare holds.
    Cf(Result<Snapshot, String>),
    /// A block or an unblock: what Cloudflare holds after it, read back.
    CfChanged {
        net: Net,
        block: bool,
        result: Result<Snapshot, String>,
    },
}

/// Where the workers find things.
#[derive(Clone)]
pub struct Backend {
    /// The gateway: this machine's, or one reached through ssh.
    pub link: Arc<Link>,
    /// This machine's state directory; none for a gateway on another machine.
    pub state_dir: Option<PathBuf>,
    /// The keys file worked on directly; for a gateway on another machine that gateway works on
    /// its own.
    pub keys_path: PathBuf,
    /// For the Cloudflare calls; none when blocking is not set up.
    pub cloudflare: Option<Settings>,
    pub transport: Arc<dyn Transport>,
}

impl Backend {
    pub fn remote(&self) -> bool {
        self.state_dir.is_none()
    }

    fn reload(&self) -> &'static str {
        match self.link.call(json!({"cmd": "reload"})) {
            Ok(_) => "; the running gateway has read the keys file again",
            Err(_) => "",
        }
    }
}

/// A key and its label out of an answer of the admin channel.
fn made(answer: Result<Value, String>) -> Result<(Secret, String), String> {
    let v = answer?;
    let key = v["key"].as_str().filter(|k| !k.is_empty()).ok_or("the gateway's answer holds no key")?;
    Ok((Secret::new(key.to_string()), v["label"].as_str().unwrap_or("").to_string()))
}

/// Does one job (on its own thread).
pub fn work(b: &Backend, job: Job) -> Reply {
    let not_set_up = || format!("blocking at Cloudflare is not set up: {}", cloudflare::HOW_TO_ENABLE);
    match job {
        Job::Admin(tag, request) => Reply::Admin(tag, b.link.call(request)),
        Job::ListKeys if b.remote() => Reply::Keys(
            b.link
                .call(json!({"cmd": "keys"}))
                .map(|v| v["keys"].as_array().map(|list| list.iter().map(KeyRow::of).collect()).unwrap_or_default()),
        ),
        Job::ListKeys => Reply::Keys(
            KeyFile::load(&b.keys_path).map(|f| f.keys.iter().map(|k| KeyRow::of(&crate::ctl::key_json(k))).collect()),
        ),
        Job::NewKey(line) if b.remote() => Reply::Made(made(b.link.call(json!({"cmd": "key_new", "line": line})))),
        Job::NewKey(line) => {
            let made = crate::ctl::new_key(&b.keys_path, &line);
            if made.is_ok() {
                let _ = b.reload();
            }
            Reply::Made(made)
        }
        Job::Revoke(id) if b.remote() => Reply::Note(match b.link.call(json!({"cmd": "key_revoke", "name": id})) {
            Ok(v) => format!("revoked {}; its next request is refused", v["label"].as_str().unwrap_or("")),
            Err(e) => e,
        }),
        Job::Revoke(id) => {
            let done = keys::update(&b.keys_path, |f| f.revoke(&id));
            Reply::Note(match done {
                Ok(r) => format!("revoked {}{}", r.label, b.reload()),
                Err(e) => e,
            })
        }
        Job::Rotate(id) if b.remote() => Reply::Made(made(b.link.call(json!({"cmd": "key_rotate", "name": id})))),
        Job::Rotate(id) => {
            // A key that has expired is not rotated here (the new one would be dead at once);
            // the refusal says how to give it a new expiry.
            let done = keys::update(&b.keys_path, |f| f.rotate(&id, None)).map(|(secret, r)| (secret, r.label));
            if done.is_ok() {
                let _ = b.reload();
            }
            Reply::Made(done)
        }
        Job::UsageFile(days) => match &b.state_dir {
            Some(dir) => {
                let (history, _) = crate::usage::History::load(&dir.join("usage.json"));
                Reply::UsageFile(history.summary(days, keys::now()))
            }
            None => Reply::UsageFile(Value::Null),
        },
        Job::CfRead => Reply::Cf(match &b.cloudflare {
            Some(settings) => cloudflare::read(b.transport.as_ref(), settings),
            None => Err(not_set_up()),
        }),
        Job::CfChange { net, block, overwrite } => Reply::CfChanged {
            net,
            block,
            result: match &b.cloudflare {
                Some(settings) => cloudflare::change(b.transport.as_ref(), settings, net, block, overwrite),
                None => Err(not_set_up()),
            },
        },
    }
}
