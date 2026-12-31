//! The admin channel: how the panels, `status` and `usage` talk to a running gateway.
//!
//! It is reachable only from the gateway's own machine and user: on Unix a socket
//! `<state-dir>/admin.sock` (made inside the directory, which is the user's own and mode 700
//! before the socket exists; the socket itself mode 600); on Windows a listener on 127.0.0.1
//! with a random port. Either way every request carries a random token from
//! `<state-dir>/admin.json` (mode 600 on Unix; on Windows restricted to the user's account with
//! `icacls` before the token is written into it), compared in constant time. The token is made
//! anew at each start.
//!
//! A connection that has not yet shown the token is bounded apart from the others: it has a few
//! seconds for its first line, a line that is not JSON or carries a wrong token ends it at once,
//! and such connections have their own small number of places, so they cannot take the places of
//! the operator's commands. (On Windows any local process can open the port; on Unix only the
//! user can open the socket.)
//!
//! One JSON object per line each way. Nothing here carries content: the answers hold counts,
//! labels, model and route names, limits and the gateway's own log lines (which hold no content
//! either). It cannot do anything a network client could not do to its own runs, plus the
//! operator's controls (limits, drain, cancel, evict, reload, self-test) and, for a gateway
//! started with `--keys`, the same work on its keys file that `model-gateway keys` does on the
//! file directly (so that it can be done from another machine, see `remote`). It never hands out
//! the CLI's credential, the admin token or a key that exists: the keys file holds only hashes.
//! The one key it ever sends is a new one, once, in the answer to the request that made it.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};

use crate::config::Limits;
use crate::log;
use crate::openai::{ChatRequest, Content, Message, ToolDef};
use crate::run::{self, Event, RunMeta};
use crate::secret::Secret;
use crate::state::State;

/// The longest request line read.
const MAX_LINE: usize = 64 * 1024;
/// Admin connections at once that have shown the token.
const MAX_CONNECTIONS: usize = 8;
/// Connections at once that have not shown it yet.
const MAX_PENDING: usize = 16;
/// How long a connection has for its first line, and how long it may then sit idle.
const FIRST_LINE: Duration = Duration::from_secs(5);
const IDLE: Duration = Duration::from_secs(300);

/// Where a client finds the channel.
#[derive(Debug, Clone)]
pub struct Endpoint {
    pub token: Secret,
    pub socket: Option<PathBuf>,
    pub port: Option<u16>,
}

pub fn info_path(state_dir: &Path) -> PathBuf {
    state_dir.join("admin.json")
}

impl Endpoint {
    pub fn read(state_dir: &Path) -> Result<Endpoint, String> {
        let text = crate::keys::read_private(&info_path(state_dir), "the admin file", 4096)?
            .ok_or("no gateway is running with this state directory")?;
        let v: Value = serde_json::from_str(&text).map_err(|_| "the admin file is not the gateway's".to_string())?;
        let token = v.get("token").and_then(Value::as_str).ok_or("the admin file has no token")?;
        Ok(Endpoint {
            token: Secret::new(token.to_string()),
            socket: v.get("socket").and_then(Value::as_str).map(PathBuf::from),
            port: v.get("port").and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok()),
        })
    }
}

/// Removes the admin file and socket at shutdown.
pub fn remove(state_dir: &Path) {
    let _ = std::fs::remove_file(info_path(state_dir));
    #[cfg(unix)]
    let _ = std::fs::remove_file(state_dir.join("admin.sock"));
}

/// Opens the channel. Returns where it is (for the log) and the task that serves it.
pub async fn listen(state: &Arc<State>) -> Result<(String, impl Future<Output = ()> + Send + 'static), String> {
    let dir = state.config.state_dir.clone();
    // Private, and this user's own, before anything is made in it (the socket most of all).
    crate::keys::private_dir(&dir)?;
    let token = Secret::random(32).map_err(|e| e.to_string())?;
    let shared = Shared {
        state: state.clone(),
        token: token.clone(),
        slots: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        pending: Arc::new(Semaphore::new(MAX_PENDING)),
    };

    #[cfg(unix)]
    {
        let socket = dir.join("admin.sock");
        let _ = std::fs::remove_file(&socket);
        let listener =
            tokio::net::UnixListener::bind(&socket).map_err(|_| "the admin socket cannot be made".to_string())?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
                .map_err(|_| "the admin socket's mode cannot be set".to_string())?;
        }
        let info = json!({"token": token.expose(), "socket": socket.to_string_lossy()});
        crate::keys::write_private(&info_path(&dir), info.to_string().as_bytes())
            .map_err(|_| "the admin file cannot be written".to_string())?;
        let mut stop = state.shutdown.clone();
        let serve = async move {
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        if let Ok((stream, _)) = accepted {
                            shared.spawn(stream);
                        }
                    }
                    _ = stop.changed() => return,
                }
            }
        };
        Ok((socket.to_string_lossy().into_owned(), serve))
    }
    #[cfg(not(unix))]
    {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|_| "the admin listener cannot be opened".to_string())?;
        let port = listener.local_addr().map_err(|_| "the admin listener has no address".to_string())?.port();
        let info = json!({"token": token.expose(), "port": port});
        let restricted = write_info(&dir, info.to_string().as_bytes())
            .await
            .map_err(|_| "the admin file cannot be written".to_string())?;
        if !restricted {
            log::line(format_args!(
                "WARNING: the admin file could not be restricted to your account (icacls); whoever can read \
                 the state directory can control the gateway"
            ));
        }
        let mut stop = state.shutdown.clone();
        let serve = async move {
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        if let Ok((stream, peer)) = accepted {
                            if peer.ip().is_loopback() {
                                shared.spawn(stream);
                            }
                        }
                    }
                    _ = stop.changed() => return,
                }
            }
        };
        Ok((format!("127.0.0.1:{port}"), serve))
    }
}

/// Writes the admin file on Windows: the file is made empty, restricted to this user's account
/// (its inherited permissions removed, full control for the user's own SID, with `icacls`), and
/// only then filled and renamed into place, so the token never sits in a file others may read.
/// False: the restriction failed and the file relies on the directory's permissions. There is
/// no way to set an ACL from safe Rust without another crate, hence the system's own tool.
#[cfg(windows)]
async fn write_info(dir: &Path, bytes: &[u8]) -> std::io::Result<bool> {
    use std::io::Write;
    let tmp = dir.join(format!(".admin.json.{}.tmp", crate::secret::random_hex(6).unwrap_or_default()));
    std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let restricted = restrict_to_me(&tmp).await;
    let result = (|| {
        let mut file = std::fs::OpenOptions::new().write(true).truncate(true).open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, info_path(dir))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map(|()| restricted)
}

/// Gives a file to this user's account alone. The account is named by its SID, read from
/// `whoami`, so no name has to be quoted or guessed.
#[cfg(windows)]
async fn restrict_to_me(path: &Path) -> bool {
    let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("C:\\Windows"));
    let tool = |name: &str| {
        let mut command = tokio::process::Command::new(root.join("System32").join(name));
        command
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .creation_flags(0x0800_0000);
        command
    };
    let limit = Duration::from_secs(15);
    let who = tokio::time::timeout(limit, tool("whoami.exe").args(["/user", "/fo", "csv", "/nh"]).output()).await;
    let Ok(Ok(who)) = who else { return false };
    let Some(sid) = sid_of(&String::from_utf8_lossy(&who.stdout)) else { return false };
    let mut icacls = tool("icacls.exe");
    icacls.arg(path).args(["/inheritance:r", "/grant:r", &format!("*{sid}:(F)")]).stdout(std::process::Stdio::null());
    matches!(tokio::time::timeout(limit, icacls.status()).await, Ok(Ok(status)) if status.success())
}

/// The SID in `whoami /user /fo csv /nh` output: `"machine\\user","S-1-5-21-..."`.
#[cfg(any(windows, test))]
pub(crate) fn sid_of(csv: &str) -> Option<String> {
    let sid = csv.trim().rsplit('"').find(|part| part.starts_with("S-1-"))?;
    let plain = sid.len() <= 184 && sid.bytes().all(|b| b.is_ascii_digit() || b == b'-' || b == b'S');
    plain.then(|| sid.to_string())
}

/// Whether a directory lies inside the user's profile (where files are the user's own by
/// inheritance). Compared without regard to case, on the paths as the system resolves them.
#[cfg(any(windows, test))]
pub fn inside_profile(dir: &Path, env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    let Some(profile) = env("USERPROFILE").filter(|p| !p.is_empty()).map(PathBuf::from) else { return false };
    let plain = |p: &Path| {
        let resolved = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let text = resolved.to_string_lossy().replace('/', "\\").to_lowercase();
        text.trim_end_matches('\\').to_string()
    };
    let (dir, profile) = (plain(dir), plain(&profile));
    dir == profile || dir.starts_with(&format!("{profile}\\"))
}

#[derive(Clone)]
struct Shared {
    state: Arc<State>,
    token: Secret,
    /// Places for connections that have shown the token.
    slots: Arc<Semaphore>,
    /// Places for connections that have not yet.
    pending: Arc<Semaphore>,
}

impl Shared {
    fn spawn<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(&self, stream: S) {
        let Ok(pending) = self.pending.clone().try_acquire_owned() else { return };
        let me = self.clone();
        tokio::spawn(async move { me.connection(stream, pending).await });
    }

    async fn connection<S: AsyncRead + AsyncWrite + Unpin>(&self, stream: S, pending: OwnedSemaphorePermit) {
        let (read, mut write) = tokio::io::split(stream);
        let mut lines = BufReader::new(read.take(64 << 20));
        let mut line = String::new();
        // Until the token was shown the connection holds a pending place; then one of the others.
        let mut pending = Some(pending);
        let mut slot = None;
        loop {
            line.clear();
            let wait = if slot.is_some() { IDLE } else { FIRST_LINE };
            let mut limited = (&mut lines).take(MAX_LINE as u64);
            match tokio::time::timeout(wait, limited.read_line(&mut line)).await {
                Ok(Ok(n)) if n > 0 && line.ends_with('\n') => {}
                _ => return,
            }
            // Anything that is not a request with the token ends the connection at once: no
            // delay is needed for a random 256-bit token, and a delay would only hold the place.
            let refusal = match serde_json::from_str::<Value>(&line) {
                Ok(request) if request.is_object() => {
                    let token = request.get("token").and_then(Value::as_str).unwrap_or("");
                    if self.token.matches(token.as_bytes()) {
                        if slot.is_none() {
                            match self.slots.clone().try_acquire_owned() {
                                Ok(place) => {
                                    slot = Some(place);
                                    pending = None;
                                }
                                Err(_) => {
                                    let _ = write
                                        .write_all(b"{\"ok\":false,\"error\":\"too many admin connections\"}\n")
                                        .await;
                                    return;
                                }
                            }
                        }
                        let answer = handle(&self.state, &request).await;
                        if write.write_all(format!("{answer}\n").as_bytes()).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    "unauthorized"
                }
                _ => "not JSON",
            };
            let _ = write.write_all(format!("{}\n", json!({"ok": false, "error": refusal})).as_bytes()).await;
            drop(pending);
            return;
        }
    }
}

fn ok(v: Value) -> Value {
    let mut v = v;
    v["ok"] = json!(true);
    v
}

fn err(message: &str) -> Value {
    json!({"ok": false, "error": message})
}

/// Answers one request.
pub async fn handle(state: &Arc<State>, request: &Value) -> Value {
    let arg = |name: &str| request.get(name).and_then(Value::as_str);
    // A run is named by a string or not at all; anything else is a mistake, never "all runs".
    let run = match request.get("run") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if id.len() <= 64 => Some(id.as_str()),
        Some(_) => return err("run must be a run id"),
    };
    match request.get("cmd").and_then(Value::as_str) {
        Some("status") => ok(status(state)),
        Some("discovery") => {
            let gateway = state.clone();
            let action = arg("action").unwrap_or_default().to_owned();
            let provider = arg("provider").unwrap_or_default().to_owned();
            let model = arg("model").unwrap_or_default().to_owned();
            match tokio::task::spawn_blocking(move || gateway.discovery.change(&action, &provider, &model)).await {
                Ok(Ok(())) => ok(json!({})),
                Ok(Err(message)) => err(message),
                Err(_) => err("could not update model discovery"),
            }
        }
        Some("usage") => {
            let days = request.get("days").and_then(Value::as_u64).unwrap_or(14).clamp(1, 400) as usize;
            let now = crate::keys::now();
            let history = state.history.lock().unwrap_or_else(|e| e.into_inner()).summary(days, now);
            ok(json!({"usage": history}))
        }
        Some("logs") => {
            let after = request.get("after").and_then(Value::as_u64).unwrap_or(0);
            let lines: Vec<Value> = log::tail(after, 500).into_iter().map(|(n, t)| json!([n, t])).collect();
            ok(json!({"lines": lines}))
        }
        Some("set") => match (arg("name"), arg("value")) {
            (Some(name), Some(value)) if value.len() > 32 => err(&format!("the value for {name} is too long")),
            (Some(name), Some(value)) => {
                let save = match request.get("save") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(save)) => *save,
                    Some(_) => return err("save is true or false"),
                };
                match set_limit(state, name, value) {
                    Ok(()) => {
                        log::line(format_args!("admin: {name} set to {value}"));
                        // Saved only when asked and when there is a file; the change is made either way.
                        let saved = if save && state.config.config_file.is_some() {
                            match save_live_blocking(state).await {
                                Ok(file) => json!(file),
                                Err(e) => return ok(json!({"saved": null, "save_error": e})),
                            }
                        } else {
                            Value::Null
                        };
                        ok(json!({"saved": saved}))
                    }
                    Err(e) => err(&e),
                }
            }
            _ => err("set needs name and value"),
        },
        Some("limits") => ok(limits_view(state)),
        Some("account_names") => {
            let state = state.clone();
            let request = request.clone();
            match tokio::task::spawn_blocking(move || {
                let get = |k: &str| request[k].as_str().unwrap_or_default();
                state.account_names.set(&state.routing(), get("account"), get("old"), get("value"))
            })
            .await
            {
                Ok(Ok(())) => ok(json!({})),
                Ok(Err(e)) => err(&e),
                Err(_) => err("Could not save model names"),
            }
        }
        Some("save_limits") => match save_live_blocking(state).await {
            Ok(file) => ok(json!({"saved": file})),
            Err(e) => err(&e),
        },
        Some("drain") => {
            let on = request.get("on").and_then(Value::as_bool).unwrap_or(true);
            state.draining.store(on, Ordering::SeqCst);
            state.registry.recheck();
            log::line(format_args!("admin: draining {}", if on { "on" } else { "off" }));
            ok(json!({"draining": on}))
        }
        Some("cancel") => match run {
            Some(id) if state.registry.cancel(id) => {
                log::line(format_args!("admin: a run was cancelled"));
                ok(json!({}))
            }
            _ => err("no single run has this id"),
        },
        Some("evict") => {
            let n = state.registry.evict_parked(run);
            if n > 0 {
                log::line(format_args!("admin: {n} waiting or idle runs ended"));
            }
            ok(json!({"evicted": n}))
        }
        Some("public") => ok(json!({"public": public_json(state)})),
        Some("recent") => ok(recent_json(state)),
        Some("set_public") => {
            // Both must be said as what they are: a switch is not set by a word that looks like one.
            let Some(on) = request.get("on").and_then(Value::as_bool) else {
                return err("set_public needs on: true or false");
            };
            let cancel = match request.get("cancel_public") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(cancel)) => *cancel,
                Some(_) => return err("cancel_public is true or false"),
            };
            if let Err(e) = state.public.set(on) {
                return err(&e);
            }
            // Only when it is switched off, and only the runs that came in public.
            let cancelled = if !on && cancel { state.registry.cancel_public() } else { 0 };
            state.registry.recheck();
            log::line(format_args!(
                "admin: public access switched {}{}",
                if on { "ON" } else { "OFF" },
                if cancelled > 0 { format!(", {cancelled} public runs cancelled") } else { String::new() }
            ));
            ok(json!({"public": public_json(state), "cancelled": cancelled}))
        }
        Some(cmd @ ("keys" | "key_new" | "key_revoke" | "key_rotate" | "key_prune" | "key_set" | "key_set_mode")) => {
            keys_command(state, cmd, request).await
        }
        Some("reload") => match state.reload_keys(true) {
            Ok(changed) => ok(json!({"changed": changed})),
            Err(e) => err(&e),
        },
        Some("health") => ok(health(state).await),
        Some("selftest") => ok(self_test(state, arg("kind").unwrap_or("text")).await),
        _ => err("unknown command"),
    }
}

/// What a keys command is told by a gateway that has no keys file.
pub const NO_KEYS_FILE: &str = "the gateway was started without --keys and has no keys file to work on";

/// The keys commands, on the file the gateway was started with: list (never a hash or a salt),
/// make, revoke, rotate, prune. Each change is made under the file's lock like every other
/// (see `keys::update`) and is in force when the answer goes out. A new key is in the answer to
/// the request that made it and nowhere else.
async fn keys_command(state: &Arc<State>, cmd: &str, request: &Value) -> Value {
    let Some(path) = state.keys.path().map(Path::to_path_buf) else { return err(NO_KEYS_FILE) };
    let text =
        |name: &str| request.get(name).and_then(Value::as_str).filter(|t| t.len() <= 512).unwrap_or("").to_string();
    let (cmd, line, name) = (cmd.to_string(), text("line"), text("name"));
    let expires_days = request.get("expires_days").and_then(Value::as_u64);
    let request = request.clone();
    let file = path.to_string_lossy().into_owned();
    // The file's lock may be waited for, and the file is read and written: not on the runtime's threads.
    let done = tokio::task::spawn_blocking(move || -> Result<(Value, Option<String>), String> {
        use crate::keys::{update, KeyFile};
        match cmd.as_str() {
            "keys" => {
                let keys: Vec<Value> = KeyFile::load(&path)?.keys.iter().map(crate::ctl::key_json).collect();
                Ok((json!({"keys": keys, "file": file}), None))
            }
            "key_new" => {
                let (key, label) = crate::ctl::new_key(&path, &line)?;
                Ok((json!({"key": key.expose(), "label": label}), Some(format!("a key was made ({label})"))))
            }
            "key_revoke" => {
                let record = update(&path, |f| f.revoke(&name))?;
                let said = format!("a key was revoked ({})", record.label);
                Ok((json!({"label": record.label, "id": record.id}), Some(said)))
            }
            "key_set" | "key_set_mode" => {
                let limits = crate::keys::KeyLimits::from_json(&request)?;
                let record = update(&path, |f| f.set_limits(&name, &limits))?;
                let said = format!("a key's limits were changed ({})", record.label);
                Ok((crate::ctl::key_json(&record), Some(said)))
            }
            "key_rotate" => {
                if expires_days.is_some_and(|d| !(1..=3650).contains(&d)) {
                    return Err("--expires is 1 to 3650 days".into());
                }
                let expires = expires_days.map(|d| crate::keys::now() + d * 86_400);
                let (key, record) = update(&path, |f| f.rotate(&name, expires))?;
                let said = format!("a key was rotated ({})", record.label);
                Ok((json!({"key": key.expose(), "label": record.label, "expires": record.expires}), Some(said)))
            }
            _ => {
                let removed = update(&path, |f| Ok(f.prune()))?;
                Ok((json!({"removed": removed, "file": file}), Some(format!("{removed} revoked keys were removed"))))
            }
        }
    })
    .await;
    match done {
        Ok(Ok((answer, said))) => {
            if let Some(said) = said {
                log::line(format_args!("admin: {said}"));
                // In force before the answer: a revoked key's next request is refused.
                let _ = state.reload_keys(true);
            }
            ok(answer)
        }
        Ok(Err(e)) => err(&e),
        Err(_) => err("the keys file could not be worked on"),
    }
}

/// The limits that can be changed while the gateway runs.
pub const LIVE_LIMITS: [&str; 20] = [
    "max-runs",
    "max-body",
    "max-messages",
    "max-tools",
    "max-schema",
    "max-system",
    "max-calls",
    "max-rounds",
    "max-images",
    "output-tokens",
    "ignore-max-tokens-from",
    "followup-timeout",
    "session-idle-timeout",
    "codex-session-idle-timeout",
    "agy-session-idle-timeout",
    "run-timeout",
    "heartbeat",
    "client-note",
    "thinking",
    "claude-mode",
];

/// Changes one limit (checked as on the command line). A lower `max-runs` takes its slots back
/// as runs end (see `State::resize_slots`); a running run keeps the limits it started with.
pub fn set_limit(state: &State, name: &str, value: &str) -> Result<(), String> {
    if !LIVE_LIMITS.contains(&name) {
        return Err(format!("{name} cannot be changed while running (live: {})", LIVE_LIMITS.join(", ")));
    }
    // One change at a time: two at once would each start from the limits as they were, and the
    // later one to write would undo the other (and leave the slots at neither number).
    let _one = state.changing_limits();
    let mut limits: Limits = (*state.limits()).clone();
    let old_runs = limits.max_runs;
    let old_budget = crate::server::body_budget_kib(limits.max_body, old_runs);
    crate::config::apply_limit(&mut limits, &format!("--{name}"), value.into())?;
    let new_runs = limits.max_runs;
    let new_budget = crate::server::body_budget_kib(limits.max_body, new_runs);
    state.set_limits(limits);
    state.resize_slots(old_runs, new_runs);
    // The body budget follows both the individual body limit and the number of runs.
    resize(&state.body_budget, old_budget, new_budget);
    // A key without a limit of its own may have as many runs as `max-runs` gives it.
    state.registry.recheck();
    Ok(())
}

/// What a gateway started without `--config` says when asked to save its limits.
pub const NO_CONFIG_FILE: &str = "the gateway was started without --config, so there is no file to save the limits in: a change lasts until it stops (see https://github.com/Kaan88/claude-workers/blob/main/gateway/docs/gateway.md#limits-that-outlast-a-restart)";

/// Writes the live limits as they are now into the gateway's config file (`--config`), every
/// other line of it kept (see `limits::save`). The file's name.
pub fn save_live(state: &State) -> Result<String, String> {
    let path = state.config.config_file.clone().ok_or(NO_CONFIG_FILE)?;
    // Under the same lock as a change, so the file never holds half of two changes.
    let _one = state.changing_limits();
    crate::limits::save(&path, &crate::limits::live_pairs(&state.limits()))?;
    let file = path.to_string_lossy().into_owned();
    log::line(format_args!("admin: the live limits were saved to {file}"));
    Ok(file)
}

async fn save_live_blocking(state: &Arc<State>) -> Result<String, String> {
    let state = state.clone();
    tokio::task::spawn_blocking(move || save_live(&state))
        .await
        .unwrap_or_else(|_| Err("the limits could not be saved".into()))
}

/// Every limit: its value now, whether it changes while the gateway runs, what it is, and
/// whether the command line names it (then it wins over the config file at a restart).
pub fn limits_view(state: &State) -> Value {
    let limits = state.limits();
    let given = &state.config.limits_on_command_line;
    let list: Vec<Value> = crate::limits::SPECS
        .iter()
        .map(|s| {
            json!({"name": s.name, "value": crate::limits::value_of(&limits, s.name),
                "live": LIVE_LIMITS.contains(&s.name), "kind": s.kind, "unit": s.unit, "min": s.min, "max": s.max,
                "options": s.options, "help": s.help, "on_command_line": given.iter().any(|g| g == s.name)})
        })
        .collect();
    json!({"account_names":state.account_names.view(&state.config),"limits": list, "config_file": state.config.config_file.as_ref().map(|f| f.to_string_lossy())})
}

/// Brings the body budget from `old` permits in all to `new`: more are added at once; fewer are
/// taken back as they come free (whoever holds one keeps it until done, which for a request
/// body is a moment).
fn resize(semaphore: &Arc<Semaphore>, old: usize, new: usize) {
    if new > old {
        semaphore.add_permits(new - old);
    } else if new < old {
        let semaphore = semaphore.clone();
        let fewer = u32::try_from(old - new).unwrap_or(u32::MAX);
        tokio::spawn(async move {
            if let Ok(permits) = semaphore.acquire_many_owned(fewer).await {
                permits.forget();
            }
        });
    }
}

fn limits_json(l: &Limits) -> Value {
    json!({
        "max-runs": l.max_runs, "max-body": l.max_body, "max-messages": l.max_messages,
        "max-tools": l.max_tools, "max-schema": l.max_schema, "max-system": l.max_system,
        "max-calls": l.max_calls, "max-rounds": l.max_rounds, "max-images": l.max_images,
        "max-image-bytes": l.max_image_bytes, "output-tokens": l.output_tokens,
        "ignore-max-tokens-from": l.ignore_max_tokens_from, "client-note": l.client_note,
        "thinking": l.thinking.as_str(),
        "claude-mode": l.claude_mode.as_str(),
        "followup-timeout": l.followup_timeout.as_secs(), "run-timeout": l.run_timeout.as_secs(),
        "session-idle-timeout": l.claude_idle_timeout.as_secs(),
        "codex-session-idle-timeout": l.codex_idle_timeout.as_secs(),
        "agy-session-idle-timeout": l.agy_idle_timeout.as_secs(),
        "auth-failures": l.auth_failures, "lockout": l.lockout.as_secs(), "heartbeat": l.heartbeat.as_secs(),
    })
}

/// The public-access switch as the status shows it. `configured`: there is a trusted proxy, so
/// there are public requests at all; without one the switch has no effect.
pub fn public_json(state: &State) -> Value {
    let proxies: Vec<String> = state.config.trusted_proxies.iter().map(|p| p.to_string()).collect();
    json!({
        "on": state.public.is_on(),
        "configured": !proxies.is_empty(),
        "trusted_proxies": proxies,
        "refused": state.public.refused(),
        "runs": state.registry.public_count(),
    })
}

/// The client addresses of the last public requests (see `recent`), the most recent first,
/// each with whether it is locked out now.
pub fn recent_json(state: &State) -> Value {
    let locked = |ip: std::net::IpAddr| state.lockout.is_locked(ip);
    json!({"recent": state.recent.json(&locked), "max": crate::recent::MAX, "now": crate::keys::now(),
        "configured": !state.config.trusted_proxies.is_empty()})
}

/// What the status shows: no content, no key, no secret.
pub fn status(state: &State) -> Value {
    let limits = state.limits();
    let runs: Vec<Value> = state
        .registry
        .snapshot()
        .into_iter()
        .map(|r| {
            // The request that started the run, in counts and flags (never its content).
            let s = r.meta.shape;
            json!({"id": r.id, "age_secs": r.age_secs, "parked_secs": r.parked_secs, "idle": r.idle,
                "model": r.model,
                "route": r.meta.route, "protocol": r.meta.protocol, "key": r.meta.label, "public": r.meta.public,
                "tools": s.tools, "images": s.images, "stream": s.stream, "msgs": s.msgs, "sys": s.sys,
                "fmt": s.fmt})
        })
        .collect();
    // Waiting for tool results or idle; `idle` says how many of them are the latter.
    let parked = runs.iter().filter(|r| !r["parked_secs"].is_null()).count();
    let idle = runs.iter().filter(|r| r["idle"] == true).count();
    let file = state.keys.file();
    let now = crate::keys::now();
    let named = file.keys.iter().filter(|k| k.revoked.is_none() && k.expires.is_none_or(|e| now < e)).count();
    let config = state.routing();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
        "listen": format!("http://{}/v1", state.public_addr),
        "routes": ["/v1/chat/completions", "/v1/responses", "/v1/completions", "/v1/messages",
            "/v1/messages/count_tokens", "/v1/complete", "/v1/images/generations", "/v1/images/edits",
            "/v1/images/variations", "/v1/models", "/health", "/healthz"],
        "models": config.models,
        "discovery": state.discovery.view(),
        "keys": {
            "required": state.keys.required(),
            "unnamed": state.keys.plain_count(),
            "named_live": named,
            "file": state.keys.path().map(|p| p.to_string_lossy().into_owned()),
        },
        "state_dir": config.state_dir.to_string_lossy(),
        "draining": state.is_draining(),
        "public": public_json(state),
        "slots": {"max": limits.max_runs, "free": state.slots.available_permits(), "in_use": state.stats.occupied(),
            "per_key_default": crate::keys::default_key_runs(limits.max_runs)},
        "runs": runs,
        "parked": parked,
        "idle": idle,
        "locked_addresses": state.lockout.locked_count() + state.proxy_ceiling.locked_count(),
        "stats": state.stats.json(),
        "diagnostics": state.stats.diagnostics(state.registry.restarts()),
        "limits": limits_json(&limits),
        "live_limits": LIVE_LIMITS,
        "config": {
            "host": config.host.to_string(), "port": config.port, "allow_public": config.allow_public,
            "cors_origins": config.cors_origins, "effort": config.effort,
            "trusted_proxies": config.trusted_proxies.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
            "claude": config.claude.to_string_lossy(),
            "codex": config.codex.as_ref().map(|c| c.to_string_lossy()),
            "codex_models": config.codex_models,
            "agy": config.agy.as_ref().map(|c| c.to_string_lossy()),
            "agy_models": config.agy_models,
            "claude_aliases": config.claude_aliases,
            "credential": match &config.credential {
                Some(crate::config::Credential::ApiKey(_)) => "ANTHROPIC_API_KEY given to the gateway",
                Some(crate::config::Credential::OauthToken(_)) => "CLAUDE_CODE_OAUTH_TOKEN given to the gateway",
                None => "the CLI's own login of this user",
            },
        },
    })
}

/// The CLI's version (its first line, at most 100 characters) and how it is signed in.
async fn health(state: &State) -> Value {
    let mut command = tokio::process::Command::new(&state.config.claude);
    command
        .arg("--version")
        .env_clear()
        .envs(state.child_env.iter().cloned())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let version = match tokio::time::timeout(Duration::from_secs(20), command.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            let first: String = text.lines().next().unwrap_or("").chars().take(100).collect();
            json!(first)
        }
        Ok(Ok(_)) => json!("the CLI did not say its version"),
        Ok(Err(_)) => json!("the CLI cannot be started"),
        Err(_) => json!("the CLI did not answer in time"),
    };
    json!({"cli": state.config.claude.to_string_lossy(), "cli_version": version,
        "login": status(state)["config"]["credential"].clone()})
}

/// A small real run through the gateway's own machinery: `text` asks haiku for one word; `tools`
/// offers a tool and checks that the model's call comes back through the MCP endpoint (which
/// needs the CLI's tool use id). Only pass or fail and the time are returned, never the answer.
async fn self_test(state: &Arc<State>, kind: &str) -> Value {
    let started = Instant::now();
    let model = if state.config.models.iter().any(|m| m == "haiku") { "haiku" } else { "default" };
    let mut req = ChatRequest::new(model, Vec::new());
    let tools = kind == "tools";
    let prompt = if tools {
        "Call the tool gateway_check once, with no arguments. Do not answer in text."
    } else {
        "Reply with the single word OK and nothing else."
    };
    let mut content = Content::default();
    content.push_text(prompt);
    req.messages.push(Message::User(content));
    if tools {
        req.tools.push(ToolDef {
            name: "gateway_check".into(),
            description: "Checks the gateway. Call it once.".into(),
            parameters: json!({"type": "object", "properties": {}}),
        });
    }
    let (sink, mut events) = mpsc::channel(64);
    let meta = RunMeta {
        route: "selftest",
        protocol: "-",
        label: "admin".into(),
        key_id: None,
        public: false,
        shape: req.shape(),
    };
    let options = run::StartOptions { operator: true, ..Default::default() };
    // Under a key of its own that nobody has: a run that needs a slot may end a waiting run of
    // its own key to get one, and without a key the self-test would count as every client of a
    // gateway that asks for none and end one of their waiting runs. With no slot free it fails.
    let Ok(own_key) = Secret::random(32) else {
        return json!({"pass": false, "why": "the run could not start (Internal)"});
    };
    if let Err(e) = run::start(state, &req, Some(own_key), sink, meta, None, options).await {
        return json!({"pass": false, "why": format!("the run could not start ({e:?})")});
    }
    // The self-test is a real run and is counted as one, under the label `admin`.
    let mut counts = crate::usage::Counts { requests: 1, runs: 1, ..Default::default() };
    let mut text = String::new();
    let outcome = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            match events.recv().await {
                Some(Event::Text(t)) => text.push_str(&t),
                Some(Event::ToolCalls(calls, usage)) => {
                    counts.tokens(&usage.take());
                    let named = calls.iter().any(|c| c.name == "gateway_check");
                    // The run waits for the result; end it.
                    if let Some(call) = calls.first() {
                        if let Some(handle) = state.registry.by_call(&call.id) {
                            state.registry.abort(&handle);
                        }
                    }
                    return if named {
                        Ok("a tool call came back through the gateway")
                    } else {
                        Err("another tool was called".into())
                    };
                }
                Some(Event::Done(usage, _)) => {
                    counts.tokens(&usage.take());
                    return if tools {
                        Err("the model answered without calling the tool".into())
                    } else if text.to_ascii_lowercase().contains("ok") {
                        Ok("the model answered")
                    } else {
                        Err("the answer was not the word asked for".into())
                    };
                }
                Some(
                    Event::Started(_)
                    | Event::Thinking(_)
                    | Event::ThinkingDone
                    | Event::Images(_)
                    | Event::ImageReport(_)
                    | Event::SafetyStop(_),
                ) => {}
                Some(Event::Error(error)) => return Err(error.message),
                None => return Err(std::borrow::Cow::Borrowed("the run ended without an answer")),
            }
        }
    })
    .await;
    let millis = started.elapsed().as_millis() as u64;
    counts.millis = millis;
    counts.errors = u64::from(!matches!(outcome, Ok(Ok(_))));
    state.record_usage("admin", model, "selftest", &counts);
    match outcome {
        Ok(Ok(why)) => json!({"pass": true, "why": why, "millis": millis, "model": model}),
        Ok(Err(why)) => json!({"pass": false, "why": why, "millis": millis, "model": model}),
        Err(_) => json!({"pass": false, "why": "no answer within 120 s", "millis": millis, "model": model}),
    }
}

/// A client of the channel.
pub struct Client {
    endpoint: Endpoint,
}

impl Client {
    pub fn new(state_dir: &Path) -> Result<Client, String> {
        Ok(Client { endpoint: Endpoint::read(state_dir)? })
    }

    /// Sends one request and reads the answer (blocking; for the CLI commands and the TUI).
    pub fn call(&self, mut request: Value) -> Result<Value, String> {
        use std::io::{BufRead, Read, Write};
        request["token"] = json!(self.endpoint.token.expose());
        let line = format!("{request}\n");
        let timeout = Duration::from_secs(150);
        let mut answer = String::new();
        let not_running = "the gateway does not answer (is it running?)";
        #[cfg(unix)]
        {
            let path = self.endpoint.socket.as_ref().ok_or("the admin file names no socket")?;
            let mut stream = std::os::unix::net::UnixStream::connect(path).map_err(|_| not_running.to_string())?;
            let _ = stream.set_read_timeout(Some(timeout));
            stream.write_all(line.as_bytes()).map_err(|_| not_running.to_string())?;
            std::io::BufReader::new(stream.take(16 << 20))
                .read_line(&mut answer)
                .map_err(|_| not_running.to_string())?;
        }
        #[cfg(not(unix))]
        {
            let port = self.endpoint.port.ok_or("the admin file names no port")?;
            let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).map_err(|_| not_running.to_string())?;
            let _ = stream.set_read_timeout(Some(timeout));
            stream.write_all(line.as_bytes()).map_err(|_| not_running.to_string())?;
            std::io::BufReader::new(stream.take(16 << 20))
                .read_line(&mut answer)
                .map_err(|_| not_running.to_string())?;
        }
        let v: Value = serde_json::from_str(&answer).map_err(|_| not_running.to_string())?;
        match v.get("ok").and_then(Value::as_bool) {
            Some(true) => Ok(v),
            _ => Err(v.get("error").and_then(Value::as_str).unwrap_or("the gateway refused").to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picture_client_limits_defaults_allow_larger_histories_without_more_runs() {
        let limits = Limits::default();
        assert_eq!(limits.max_images, 100);
        assert_eq!(limits.max_body, 64 << 20);
        assert_eq!(limits.followup_timeout, Duration::from_secs(3600));
        assert_eq!(limits.max_runs, 8);
    }

    #[tokio::test]
    async fn picture_client_limits_body_can_be_edited_and_saved() {
        let state = Arc::new(crate::state::tests::state());
        let before = state.limits();
        let limits = limits_view(&state);
        let setting = limits["limits"].as_array().unwrap().iter().find(|l| l["name"] == "max-body").unwrap();
        assert_eq!(setting["live"], true, "the panel needs an input field");
        let size = before.max_body + 1024;
        let change = handle(&state, &json!({"cmd":"set","name":"max-body","value":size.to_string()})).await;
        assert_eq!(change["ok"], true, "{change}");
        assert_eq!(state.limits().max_body, size);
        assert_eq!(state.body_budget.available_permits(), crate::server::body_budget_kib(size, before.max_runs));
        assert!(crate::limits::live_pairs(&state.limits()).contains(&("max-body".into(), size.to_string())));
    }

    #[test]
    fn picture_client_limits_busy_names_gateway_capacity() {
        assert!(crate::openai::Refusal::Busy.text().contains("gateway's own capacity limit"));
    }

    #[tokio::test]
    async fn status_and_controls_hold_no_secret() {
        let state = Arc::new(crate::state::tests::state());
        let v = handle(&state, &json!({"cmd": "status"})).await;
        assert_eq!(v["ok"], true);
        let text = v.to_string();
        assert!(!text.contains("hunter2-value") && !text.contains("SECRET_NAME"));
        assert_eq!(v["slots"]["max"], 8);
        assert_eq!(v["slots"]["per_key_default"], 4);
        assert_eq!(v["config"]["credential"], "the CLI's own login of this user");
        // Limits change while running; others are refused; values are checked.
        let per_run = state.limits().max_body.div_ceil(1024);
        assert_eq!(state.body_budget.available_permits(), 9 * per_run);
        assert_eq!(handle(&state, &json!({"cmd": "set", "name": "max-runs", "value": "12"})).await["ok"], true);
        assert_eq!(state.limits().max_runs, 12);
        assert_eq!(state.slots.available_permits(), 12);
        assert_eq!(state.body_budget.available_permits(), 13 * per_run, "the body budget follows the runs");
        assert_eq!(handle(&state, &json!({"cmd": "set", "name": "max-runs", "value": "1"})).await["ok"], true);
        assert_eq!(state.slots.available_permits(), 1, "free slots are taken back at once");
        for _ in 0..50 {
            if state.body_budget.available_permits() == 2 * per_run {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(state.body_budget.available_permits(), 2 * per_run);
        assert_eq!(status(&state)["slots"]["per_key_default"], 1);
        // The size limits a long agent session runs into are live too, and checked as at the start.
        assert_eq!(status(&state)["limits"]["max-system"], 1 << 20);
        for (name, value) in [("max-system", "2097152"), ("max-schema", "131072")] {
            assert_eq!(
                handle(&state, &json!({"cmd": "set", "name": name, "value": value})).await["ok"],
                true,
                "{name}"
            );
            assert_eq!(status(&state)["limits"][name].to_string(), value);
            assert!(status(&state)["live_limits"].as_array().unwrap().iter().any(|l| l == name));
        }
        assert_eq!((state.limits().max_system, state.limits().max_schema), (2 << 20, 128 << 10));
        let huge = handle(&state, &json!({"cmd": "set", "name": "max-system", "value": "67108865"})).await;
        assert!(huge["error"].as_str().unwrap().contains("at most"), "{huge}");
        assert_eq!(handle(&state, &json!({"cmd": "set", "name": "max-system", "value": "0"})).await["ok"], false);
        assert_eq!(state.limits().max_system, 2 << 20, "a refused value changes nothing");
        let refused = handle(&state, &json!({"cmd": "set", "name": "max-body", "value": "0"})).await;
        assert_eq!(refused["ok"], false);
        let bad = handle(&state, &json!({"cmd": "set", "name": "run-timeout", "value": "0"})).await;
        assert_eq!(bad["ok"], false);
        assert_eq!(handle(&state, &json!({"cmd": "drain", "on": true})).await["draining"], true);
        assert!(state.is_draining());
        assert_eq!(handle(&state, &json!({"cmd": "cancel", "run": "nothing"})).await["ok"], false);
        assert_eq!(handle(&state, &json!({"cmd": "evict"})).await["evicted"], 0);
        // A run that is named by something that is no id is a mistake, never "every run".
        for bad in [json!(7), json!(true), json!(["a"]), json!({"id": "a"})] {
            assert_eq!(handle(&state, &json!({"cmd": "evict", "run": bad})).await["error"], "run must be a run id");
            assert_eq!(handle(&state, &json!({"cmd": "cancel", "run": bad})).await["ok"], false);
        }
        let long = "9".repeat(40);
        assert_eq!(handle(&state, &json!({"cmd": "set", "name": "max-runs", "value": long})).await["ok"], false);
        assert_eq!(handle(&state, &json!({"cmd": "nope"})).await["ok"], false);
    }

    /// `max-runs` lowered under running runs: their slots are taken back as they end, nothing
    /// waits in the slots' queue meanwhile, and when all have ended the slots that are free are
    /// exactly the new number, which is what the shutdown waits for.
    #[tokio::test]
    async fn slots_of_a_lowered_max_runs_are_taken_back_as_the_runs_end() {
        let state = Arc::new(crate::state::tests::state());
        let slot = || crate::state::Slot::new(&state, state.slots.clone().try_acquire_owned().expect("a free slot"));
        let set = |runs: usize| set_limit(&state, "max-runs", &runs.to_string()).unwrap();
        let mut runs = vec![slot(), slot(), slot()];
        // 8 slots, 3 held; down to 2: the 5 free ones go at once, one more is owed.
        set(2);
        assert_eq!((state.slots.available_permits(), state.slots_owed()), (0, true));
        let snapshot = status(&state);
        assert_eq!(snapshot["slots"]["in_use"], 3);
        assert_eq!(snapshot["diagnostics"]["peak_slots"], 3);
        // A request that waits for a slot now is first in line: nothing of the change is.
        let waiter = tokio::spawn({
            let slots = state.slots.clone();
            async move { slots.acquire_owned().await.map(|permit| permit.forget()).is_ok() }
        });
        tokio::task::yield_now().await;
        runs.pop();
        assert_eq!((state.slots.available_permits(), state.slots_owed()), (0, false), "the owed slot is gone");
        assert!(!waiter.is_finished());
        runs.pop();
        assert!(waiter.await.unwrap(), "the next slot that came free went to the request");
        state.slots.add_permits(1);
        runs.pop();
        assert_eq!(state.slots.available_permits(), 2);
        let snapshot = status(&state);
        assert_eq!(snapshot["slots"]["in_use"], 0);
        assert_eq!(snapshot["diagnostics"]["peak_slots"], 3);
        let all = tokio::time::timeout(Duration::from_millis(100), state.slots.acquire_many(2)).await;
        assert!(all.is_ok(), "every slot there is can be taken at once: a shutdown does not wait");
        drop(all);
        // Raised again while slots are owed: the runs that hold them keep them.
        let runs = vec![slot(), slot()];
        set(1);
        assert_eq!((state.slots.available_permits(), state.slots_owed()), (0, true));
        set(4);
        assert_eq!((state.slots.available_permits(), state.slots_owed()), (2, false));
        drop(runs);
        assert_eq!(state.slots.available_permits(), 4);
        assert_eq!(status(&state)["slots"], json!({"max": 4, "free": 4, "in_use": 0, "per_key_default": 2}));
    }

    #[tokio::test]
    async fn live_claude_mode_accepts_cli_login() {
        let mut config = crate::state::tests::config();
        config.credential = None;
        let state = crate::state::tests::state_with(config);
        set_limit(&state, "claude-mode", "cli").unwrap();
        assert_eq!(state.limits().claude_mode, crate::config::ClaudeMode::Cli);
    }

    /// Limits changed from several connections at once: no change is lost, and the slots and
    /// the body budget end at the `max-runs` that was set last.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn limits_changed_at_once_do_not_undo_each_other() {
        let state = Arc::new(crate::state::tests::state());
        for round in 0..20 {
            let changes: Vec<_> =
                [("max-runs", 3 + round % 5), ("max-tools", 40 + round), ("max-runs", 9), ("max-calls", 7)]
                    .into_iter()
                    .map(|(name, value)| {
                        let state = state.clone();
                        tokio::task::spawn_blocking(move || set_limit(&state, name, &value.to_string()).unwrap())
                    })
                    .collect();
            for change in changes {
                change.await.unwrap();
            }
            let limits = state.limits();
            assert_eq!((limits.max_tools, limits.max_calls), (40 + round, 7), "round {round}");
            assert!([3 + round % 5, 9].contains(&limits.max_runs));
            assert_eq!(state.slots.available_permits(), limits.max_runs, "round {round}");
            let budget = crate::server::body_budget_kib(limits.max_body, limits.max_runs);
            for _ in 0..200 {
                if state.body_budget.available_permits() == budget {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(state.body_budget.available_permits(), budget, "round {round}");
        }
    }

    #[tokio::test]
    async fn the_public_switch_is_read_and_set_through_the_channel() {
        let mut config = crate::state::tests::config();
        let state = Arc::new(crate::state::tests::state_with(config.clone()));
        // No trusted proxy: said so, and the switch can still be set (it has no effect).
        let v = handle(&state, &json!({"cmd": "public"})).await;
        assert_eq!(
            v["public"],
            json!({"on": true, "configured": false, "trusted_proxies": [], "refused": 0, "runs": 0})
        );
        assert_eq!(status(&state)["public"]["configured"], false);
        // With proxies.
        config.trusted_proxies = vec!["172.21.0.2".parse().unwrap(), "::1".parse().unwrap()];
        let state = Arc::new(crate::state::tests::state_with(config));
        assert_eq!(
            handle(&state, &json!({"cmd": "public"})).await["public"]["trusted_proxies"],
            json!(["172.21.0.2", "::1"])
        );
        state.public.count_refusal();
        let off = handle(&state, &json!({"cmd": "set_public", "on": false, "cancel_public": true})).await;
        assert_eq!(
            (off["ok"].as_bool(), off["public"]["on"].as_bool(), off["cancelled"].as_u64()),
            (Some(true), Some(false), Some(0))
        );
        assert!(!state.public.is_on());
        state.public.count_refusal();
        assert_eq!(status(&state)["public"]["refused"], 1);
        let on = handle(&state, &json!({"cmd": "set_public", "on": true})).await;
        assert_eq!((on["public"]["on"].as_bool(), on["public"]["refused"].as_u64()), (Some(true), Some(0)));
        // What is not plainly on or off changes nothing.
        for bad in [
            json!({"cmd": "set_public"}),
            json!({"cmd": "set_public", "on": "off"}),
            json!({"cmd": "set_public", "on": 0}),
            json!({"cmd": "set_public", "on": false, "cancel_public": "yes"}),
        ] {
            assert_eq!(handle(&state, &bad).await["ok"], false, "{bad}");
            assert!(state.public.is_on(), "{bad}");
        }
    }

    /// One end of an admin connection: what the gateway answers to these lines, and whether it
    /// then closed the connection.
    async fn talk(shared: &Shared, lines: &[String]) -> (Vec<Value>, bool) {
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        shared.spawn(server);
        for line in lines {
            client.write_all(line.as_bytes()).await.unwrap();
        }
        let mut reader = BufReader::new(client);
        let mut answers = Vec::new();
        let mut closed = false;
        for _ in 0..lines.len() + 1 {
            let mut answer = String::new();
            match tokio::time::timeout(Duration::from_millis(500), reader.read_line(&mut answer)).await {
                Ok(Ok(0)) => {
                    closed = true;
                    break;
                }
                Ok(Ok(_)) => answers.push(serde_json::from_str(&answer).unwrap()),
                _ => break,
            }
        }
        (answers, closed)
    }

    fn shared() -> Shared {
        Shared {
            state: Arc::new(crate::state::tests::state()),
            token: Secret::new("the-token".into()),
            slots: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            pending: Arc::new(Semaphore::new(MAX_PENDING)),
        }
    }

    #[tokio::test]
    async fn a_connection_without_the_token_is_ended_at_once() {
        let shared = shared();
        let good = |cmd: &str| format!("{}\n", json!({"token": "the-token", "cmd": cmd}));
        // The token on every line: answered, and the connection stays.
        let (answers, closed) = talk(&shared, &[good("status"), good("nope")]).await;
        assert_eq!((answers.len(), closed), (2, false));
        assert_eq!((answers[0]["ok"].as_bool(), answers[1]["ok"].as_bool()), (Some(true), Some(false)));
        // Not JSON, not an object, a wrong token, a token missing: one answer, then closed, and
        // nothing that follows on the connection is read (the second line is a good one).
        for (bad, error) in [
            ("GET / HTTP/1.1\r\n".to_string(), "not JSON"),
            ("[1, 2]\n".to_string(), "not JSON"),
            (format!("{}\n", json!({"token": "wrong", "cmd": "status"})), "unauthorized"),
            (format!("{}\n", json!({"cmd": "drain"})), "unauthorized"),
        ] {
            let started = Instant::now();
            let (answers, closed) = talk(&shared, &[bad.clone(), good("drain")]).await;
            assert_eq!(answers.len(), 1, "{bad}");
            assert_eq!(answers[0]["error"], error);
            assert!(closed, "{bad}");
            assert!(started.elapsed() < Duration::from_millis(400), "refused without a delay");
        }
        assert!(!shared.state.is_draining(), "nothing after a refusal was carried out");
        // A good line and then a bad one: the bad one still ends it.
        let (answers, closed) = talk(&shared, &[good("status"), "nonsense\n".into()]).await;
        assert_eq!((answers.len(), closed), (2, true));
        // Every place is free again.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(shared.pending.available_permits(), MAX_PENDING);
    }

    #[tokio::test(start_paused = true)]
    async fn silent_connections_do_not_take_the_operators_places() {
        let shared = shared();
        // More silent connections than there are places for them: the extra ones are dropped at
        // once, and none of them holds a place of the authenticated kind.
        let mut silent = Vec::new();
        for _ in 0..MAX_PENDING + 4 {
            let (client, server) = tokio::io::duplex(1024);
            shared.spawn(server);
            silent.push(client);
        }
        tokio::task::yield_now().await;
        assert_eq!(shared.pending.available_permits(), 0);
        assert_eq!(shared.slots.available_permits(), MAX_CONNECTIONS);
        // They have a few seconds for their first line, not minutes.
        tokio::time::sleep(FIRST_LINE + Duration::from_secs(1)).await;
        assert_eq!(shared.pending.available_permits(), MAX_PENDING);
        // An authenticated connection may sit idle much longer, in its own kind of place.
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        shared.spawn(server);
        client.write_all(format!("{}\n", json!({"token": "the-token", "cmd": "nope"})).as_bytes()).await.unwrap();
        let mut answer = String::new();
        BufReader::new(&mut client).read_line(&mut answer).await.unwrap();
        tokio::time::sleep(FIRST_LINE * 4).await;
        assert_eq!(shared.slots.available_permits(), MAX_CONNECTIONS - 1);
        assert_eq!(shared.pending.available_permits(), MAX_PENDING);
        tokio::time::sleep(IDLE).await;
        assert_eq!(shared.slots.available_permits(), MAX_CONNECTIONS);
    }

    #[test]
    fn the_account_and_the_profile_are_read_from_the_system() {
        let csv = "\"desktop-1\\\\some user\",\"S-1-5-21-4260777898-1019102731-179624468-1001\"\r\n";
        assert_eq!(sid_of(csv).as_deref(), Some("S-1-5-21-4260777898-1019102731-179624468-1001"));
        assert_eq!(sid_of("\"x\",\"S-1-5-21\" /grant everyone\""), Some("S-1-5-21".into()));
        assert_eq!(sid_of("\"x\",\"S-1-5-21;calc\""), None);
        assert_eq!(sid_of("nothing here"), None);
        let env = |name: &str| (name == "USERPROFILE").then(|| "C:\\Users\\Me".into());
        assert!(inside_profile(Path::new("c:/users/me/AppData/Local/model-gateway"), &env));
        assert!(inside_profile(Path::new("C:\\Users\\Me"), &env));
        assert!(!inside_profile(Path::new("C:\\Users\\Meredith\\state"), &env));
        assert!(!inside_profile(Path::new("D:\\gateway"), &env));
        assert!(!inside_profile(Path::new("C:\\Users\\Me"), &|_| None));
    }
}
