//! The admin channel: how `kweb-bridge tui`, `status` and `usage` talk to a running bridge.
//!
//! It is reachable only from the bridge's own machine and user: on Unix a socket
//! `<state-dir>/admin.sock` (the directory mode 700, the socket mode 600); on Windows a listener
//! on 127.0.0.1 with a random port. Either way every request carries a random token from
//! `<state-dir>/admin.json` (mode 600 on Unix; on Windows the user's own profile directory),
//! compared in constant time. The token is made anew at each start.
//!
//! One JSON object per line each way. Nothing here carries content: the answers hold counts,
//! labels, model and route names, limits and the bridge's own log lines (which hold no content
//! either). It cannot do anything a network client could not do to its own runs, plus the
//! operator's controls (limits, drain, cancel, evict, reload, self-test); it never hands out a
//! key, a secret or the CLI's credential.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Semaphore};

use crate::config::Limits;
use crate::log;
use crate::openai::{ChatRequest, Content, Message, ToolDef};
use crate::run::{self, Event, RunMeta};
use crate::secret::Secret;
use crate::state::State;

/// The longest request line read.
const MAX_LINE: usize = 64 * 1024;
/// Admin connections at once.
const MAX_CONNECTIONS: usize = 8;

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
        let path = info_path(state_dir);
        let meta =
            std::fs::metadata(&path).map_err(|_| "no bridge is running with this state directory".to_string())?;
        crate::keys::check_private(&meta, "the admin file")?;
        if meta.len() > 4096 {
            return Err("the admin file is not the bridge's".into());
        }
        let text = std::fs::read_to_string(&path).map_err(|_| "the admin file cannot be read".to_string())?;
        let v: Value = serde_json::from_str(&text).map_err(|_| "the admin file is not the bridge's".to_string())?;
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
    crate::keys::make_private_dir(&dir).map_err(|_| "the state directory cannot be made".to_string())?;
    let token = Secret::random(32).map_err(|e| e.to_string())?;
    let shared =
        Shared { state: state.clone(), token: token.clone(), slots: Arc::new(Semaphore::new(MAX_CONNECTIONS)) };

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
        crate::keys::write_private(&info_path(&dir), info.to_string().as_bytes())
            .map_err(|_| "the admin file cannot be written".to_string())?;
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

#[derive(Clone)]
struct Shared {
    state: Arc<State>,
    token: Secret,
    slots: Arc<Semaphore>,
}

impl Shared {
    fn spawn<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(&self, stream: S) {
        let Ok(permit) = self.slots.clone().try_acquire_owned() else { return };
        let me = self.clone();
        tokio::spawn(async move {
            me.connection(stream).await;
            drop(permit);
        });
    }

    async fn connection<S: AsyncRead + AsyncWrite + Unpin>(&self, stream: S) {
        let (read, mut write) = tokio::io::split(stream);
        let mut lines = BufReader::new(read.take(64 << 20));
        let mut line = String::new();
        loop {
            line.clear();
            let mut limited = (&mut lines).take(MAX_LINE as u64);
            let read = tokio::time::timeout(Duration::from_secs(300), limited.read_line(&mut line)).await;
            match read {
                Ok(Ok(n)) if n > 0 && line.ends_with('\n') => {}
                _ => return,
            }
            let answer = match serde_json::from_str::<Value>(&line) {
                Ok(request) => {
                    let token = request.get("token").and_then(Value::as_str).unwrap_or("");
                    if self.token.matches(token.as_bytes()) {
                        handle(&self.state, &request).await
                    } else {
                        tokio::time::sleep(crate::auth::REFUSAL_DELAY).await;
                        json!({"ok": false, "error": "unauthorized"})
                    }
                }
                Err(_) => json!({"ok": false, "error": "not JSON"}),
            };
            if write.write_all(format!("{answer}\n").as_bytes()).await.is_err() {
                return;
            }
            if answer.get("error").and_then(Value::as_str) == Some("unauthorized") {
                return;
            }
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
    match request.get("cmd").and_then(Value::as_str) {
        Some("status") => ok(status(state)),
        Some("usage") => {
            let days = request.get("days").and_then(Value::as_u64).unwrap_or(14).min(400) as usize;
            let history = state.history.lock().unwrap_or_else(|e| e.into_inner()).summary(days);
            ok(json!({"usage": history}))
        }
        Some("logs") => {
            let after = request.get("after").and_then(Value::as_u64).unwrap_or(0);
            let lines: Vec<Value> = log::tail(after, 500).into_iter().map(|(n, t)| json!([n, t])).collect();
            ok(json!({"lines": lines}))
        }
        Some("set") => match (arg("name"), arg("value")) {
            (Some(name), Some(value)) => match set_limit(state, name, value) {
                Ok(()) => {
                    log::line(format_args!("admin: {name} set to {value}"));
                    ok(json!({}))
                }
                Err(e) => err(&e),
            },
            _ => err("set needs name and value"),
        },
        Some("drain") => {
            let on = request.get("on").and_then(Value::as_bool).unwrap_or(true);
            state.draining.store(on, Ordering::SeqCst);
            log::line(format_args!("admin: draining {}", if on { "on" } else { "off" }));
            ok(json!({"draining": on}))
        }
        Some("cancel") => match arg("run") {
            Some(id) if state.registry.cancel(id) => {
                log::line(format_args!("admin: a run was cancelled"));
                ok(json!({}))
            }
            _ => err("no single run has this id"),
        },
        Some("evict") => {
            let n = state.registry.evict_parked(arg("run"));
            if n > 0 {
                log::line(format_args!("admin: {n} waiting runs ended"));
            }
            ok(json!({"evicted": n}))
        }
        Some("reload") => match state.keys.reload(true) {
            Ok(changed) => ok(json!({"changed": changed})),
            Err(e) => err(&e),
        },
        Some("health") => ok(health(state).await),
        Some("selftest") => ok(self_test(state, arg("kind").unwrap_or("text")).await),
        _ => err("unknown command"),
    }
}

/// The limits that can be changed while the bridge runs.
pub const LIVE_LIMITS: [&str; 11] = [
    "max-runs",
    "max-messages",
    "max-tools",
    "max-calls",
    "max-rounds",
    "max-images",
    "output-tokens",
    "ignore-max-tokens-from",
    "followup-timeout",
    "run-timeout",
    "heartbeat",
];

/// Changes one limit (checked as on the command line). A lower `max-runs` takes its slots back
/// as runs end; a running run keeps the limits it started with.
pub fn set_limit(state: &State, name: &str, value: &str) -> Result<(), String> {
    if !LIVE_LIMITS.contains(&name) {
        return Err(format!("{name} cannot be changed while running (live: {})", LIVE_LIMITS.join(", ")));
    }
    let mut limits: Limits = (*state.limits()).clone();
    let old_runs = limits.max_runs;
    crate::config::apply_limit(&mut limits, &format!("--{name}"), value.into())?;
    let new_runs = limits.max_runs;
    state.set_limits(limits);
    if new_runs > old_runs {
        state.slots.add_permits(new_runs - old_runs);
    } else if new_runs < old_runs {
        let slots = state.slots.clone();
        let fewer = u32::try_from(old_runs - new_runs).unwrap_or(u32::MAX);
        tokio::spawn(async move {
            if let Ok(permits) = slots.acquire_many_owned(fewer).await {
                permits.forget();
            }
        });
    }
    Ok(())
}

fn limits_json(l: &Limits) -> Value {
    json!({
        "max-runs": l.max_runs, "max-body": l.max_body, "max-messages": l.max_messages,
        "max-tools": l.max_tools, "max-schema": l.max_schema, "max-system": l.max_system,
        "max-calls": l.max_calls, "max-rounds": l.max_rounds, "max-images": l.max_images,
        "max-image-bytes": l.max_image_bytes, "output-tokens": l.output_tokens,
        "ignore-max-tokens-from": l.ignore_max_tokens_from,
        "followup-timeout": l.followup_timeout.as_secs(), "run-timeout": l.run_timeout.as_secs(),
        "auth-failures": l.auth_failures, "lockout": l.lockout.as_secs(), "heartbeat": l.heartbeat.as_secs(),
    })
}

/// What the status shows: no content, no key, no secret.
pub fn status(state: &State) -> Value {
    let limits = state.limits();
    let runs: Vec<Value> = state
        .registry
        .snapshot()
        .into_iter()
        .map(|r| {
            json!({"id": r.id, "age_secs": r.age_secs, "parked_secs": r.parked_secs, "model": r.model,
                "route": r.meta.route, "protocol": r.meta.protocol, "key": r.meta.label})
        })
        .collect();
    let parked = runs.iter().filter(|r| !r["parked_secs"].is_null()).count();
    let file = state.keys.file();
    let now = crate::keys::now();
    let named = file.keys.iter().filter(|k| k.revoked.is_none() && k.expires.is_none_or(|e| now < e)).count();
    let config = &state.config;
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
        "listen": format!("http://{}/v1", state.public_addr),
        "routes": ["/v1/chat/completions", "/v1/responses", "/v1/completions", "/v1/messages",
            "/v1/messages/count_tokens", "/v1/models", "/health", "/healthz"],
        "models": config.models,
        "keys": {
            "required": state.keys.required(),
            "unnamed": state.keys.plain_count(),
            "named_live": named,
            "file": state.keys.path().map(|p| p.to_string_lossy().into_owned()),
        },
        "state_dir": config.state_dir.to_string_lossy(),
        "draining": state.is_draining(),
        "slots": {"max": limits.max_runs, "free": state.slots.available_permits()},
        "runs": runs,
        "parked": parked,
        "locked_addresses": state.lockout.locked_count(),
        "stats": state.stats.json(),
        "limits": limits_json(&limits),
        "live_limits": LIVE_LIMITS,
        "config": {
            "host": config.host.to_string(), "port": config.port, "allow_public": config.allow_public,
            "cors_origins": config.cors_origins, "effort": config.effort,
            "trusted_proxies": config.trusted_proxies.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
            "claude": config.claude.to_string_lossy(),
            "credential": match &config.credential {
                Some(crate::config::Credential::ApiKey(_)) => "ANTHROPIC_API_KEY given to the bridge",
                Some(crate::config::Credential::OauthToken(_)) => "CLAUDE_CODE_OAUTH_TOKEN given to the bridge",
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

/// A small real run through the bridge's own machinery: `text` asks haiku for one word; `tools`
/// offers a tool and checks that the model's call comes back through the MCP endpoint (which
/// needs the CLI's tool use id). Only pass or fail and the time are returned, never the answer.
async fn self_test(state: &Arc<State>, kind: &str) -> Value {
    let started = Instant::now();
    let model = if state.config.models.iter().any(|m| m == "haiku") { "haiku" } else { "default" };
    let mut req = ChatRequest::new(model, Vec::new());
    let tools = kind == "tools";
    let prompt = if tools {
        "Call the tool bridge_check once, with no arguments. Do not answer in text."
    } else {
        "Reply with the single word OK and nothing else."
    };
    let mut content = Content::default();
    content.push_text(prompt);
    req.messages.push(Message::User(content));
    if tools {
        req.tools.push(ToolDef {
            name: "bridge_check".into(),
            description: "Checks the bridge. Call it once.".into(),
            parameters: json!({"type": "object", "properties": {}}),
        });
    }
    let (sink, mut events) = mpsc::channel(64);
    let meta = RunMeta { route: "selftest", protocol: "-", label: "admin".into(), key_id: None };
    if let Err(e) = run::start(state, &req, None, sink, meta).await {
        return json!({"pass": false, "why": format!("the run could not start ({e:?})")});
    }
    let mut text = String::new();
    let outcome = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            match events.recv().await {
                Some(Event::Text(t)) => text.push_str(&t),
                Some(Event::ToolCalls(calls, _)) => {
                    let named = calls.iter().any(|c| c.name == "bridge_check");
                    // The run waits for the result; end it.
                    if let Some(call) = calls.first() {
                        if let Some(handle) = state.registry.by_call(&call.id) {
                            handle.abort();
                        }
                    }
                    return if named {
                        Ok("a tool call came back through the bridge")
                    } else {
                        Err("another tool was called")
                    };
                }
                Some(Event::Done(..)) => {
                    return if tools {
                        Err("the model answered without calling the tool")
                    } else if text.to_ascii_lowercase().contains("ok") {
                        Ok("the model answered")
                    } else {
                        Err("the answer was not the word asked for")
                    };
                }
                Some(Event::Started(_)) => {}
                Some(Event::Error(message)) => return Err(message),
                None => return Err("the run ended without an answer"),
            }
        }
    })
    .await;
    let millis = started.elapsed().as_millis() as u64;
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
        let not_running = "the bridge does not answer (is it running?)";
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
            _ => Err(v.get("error").and_then(Value::as_str).unwrap_or("the bridge refused").to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn status_and_controls_hold_no_secret() {
        let state = Arc::new(crate::state::tests::state());
        let v = handle(&state, &json!({"cmd": "status"})).await;
        assert_eq!(v["ok"], true);
        let text = v.to_string();
        assert!(!text.contains("hunter2-value") && !text.contains("SECRET_NAME"));
        assert_eq!(v["slots"]["max"], 2);
        assert_eq!(v["config"]["credential"], "the CLI's own login of this user");
        // Limits change while running; others are refused; values are checked.
        assert_eq!(handle(&state, &json!({"cmd": "set", "name": "max-runs", "value": "4"})).await["ok"], true);
        assert_eq!(state.limits().max_runs, 4);
        assert_eq!(state.slots.available_permits(), 4);
        assert_eq!(handle(&state, &json!({"cmd": "set", "name": "max-runs", "value": "1"})).await["ok"], true);
        for _ in 0..50 {
            if state.slots.available_permits() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(state.slots.available_permits(), 1);
        let refused = handle(&state, &json!({"cmd": "set", "name": "max-body", "value": "5"})).await;
        assert_eq!(refused["ok"], false);
        let bad = handle(&state, &json!({"cmd": "set", "name": "run-timeout", "value": "0"})).await;
        assert_eq!(bad["ok"], false);
        assert_eq!(handle(&state, &json!({"cmd": "drain", "on": true})).await["draining"], true);
        assert!(state.is_draining());
        assert_eq!(handle(&state, &json!({"cmd": "cancel", "run": "nothing"})).await["ok"], false);
        assert_eq!(handle(&state, &json!({"cmd": "evict"})).await["evicted"], 0);
        assert_eq!(handle(&state, &json!({"cmd": "nope"})).await["ok"], false);
    }
}
