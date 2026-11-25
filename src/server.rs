//! The app-facing listener (`/v1/chat/completions`, `/v1/messages`, `/v1/models`, `/health`),
//! starting both listeners, and shutting down.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper::body::Incoming;
use hyper::header::{HeaderValue, CONTENT_LENGTH, WWW_AUTHENTICATE};
use hyper::{Method, Request, Response};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch, Semaphore};

use crate::anthropic;
use crate::auth::{self, Lockout};
use crate::cli;
use crate::config::Config;
use crate::http::{self, Body};
use crate::log;
use crate::openai::{self, Chunks, OutCall, Refusal};
use crate::run::{self, Continuation, Event, Finish, Registry, StartError};
use crate::secret::{random_hex, Secret};
use crate::state::State;
use crate::stream::Usage;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Health,
    Models,
    Model,
    Chat,
    Messages,
    Other,
}

impl Route {
    fn of(path: &str) -> Route {
        match path.trim_end_matches('/') {
            "/health" => Route::Health,
            "/v1/models" => Route::Models,
            "/v1/chat/completions" => Route::Chat,
            "/v1/messages" => Route::Messages,
            p if p.strip_prefix("/v1/models/").is_some_and(|id| !id.is_empty() && !id.contains('/')) => Route::Model,
            _ => Route::Other,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Route::Health => "/health",
            Route::Models => "/v1/models",
            Route::Model => "/v1/models/(id)",
            Route::Chat => "/v1/chat/completions",
            Route::Messages => "/v1/messages",
            Route::Other => "(other)",
        }
    }

    /// Errors on the Messages route take Anthropic's form; all others OpenAI's.
    fn protocol(self) -> Protocol {
        if self == Route::Messages {
            Protocol::Anthropic
        } else {
            Protocol::OpenAi
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Protocol {
    OpenAi,
    Anthropic,
}

fn error_response(
    protocol: Protocol,
    status: u16,
    message: &str,
    kind: &str,
    code: &str,
    param: Option<&str>,
) -> Response<Body> {
    let body = match protocol {
        Protocol::OpenAi => openai::error_body(message, kind, code, param),
        Protocol::Anthropic => anthropic::error_body(message, kind),
    };
    http::json(status, body)
}

fn refuse(protocol: Protocol, refusal: Refusal) -> Response<Body> {
    let (status, message, kind) = (refusal.status(), refusal.message(), refusal.kind());
    let mut resp = error_response(protocol, status, message, kind, refusal.code(), refusal.param());
    if refusal == Refusal::Unauthorized {
        resp.headers_mut().insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    resp
}

pub async fn handle(state: Arc<State>, peer: SocketAddr, req: Request<Incoming>) -> Response<Body> {
    let start = Instant::now();
    let method = http::method_name(req.method());
    let route = Route::of(req.uri().path());
    let resp = dispatch(&state, peer.ip(), route, req).await;
    http::logged(resp, "api", method, route.label(), start)
}

async fn dispatch(state: &Arc<State>, ip: IpAddr, route: Route, req: Request<Incoming>) -> Response<Body> {
    let protocol = route.protocol();
    // The health check needs no key and says nothing but that the bridge answers.
    if route == Route::Health {
        return match *req.method() {
            Method::GET | Method::HEAD => http::response(204, None, Body::empty()),
            _ => http::response(405, None, Body::empty()),
        };
    }
    let presented = auth::presented(req.headers()).map(|t| Secret::new(String::from_utf8_lossy(t).into_owned()));
    let keys = &state.config.keys;
    if !keys.is_empty() {
        let good = presented.as_ref().is_some_and(|p| auth::any_matches(keys, p.expose().as_bytes()));
        if state.lockout.is_locked(ip) || !good {
            state.lockout.failure(ip);
            tokio::time::sleep(auth::REFUSAL_DELAY).await;
            return refuse(protocol, Refusal::Unauthorized);
        }
        state.lockout.success(ip);
    }
    match (route, req.method()) {
        (Route::Models, &Method::GET) => http::json(200, openai::models_body(&state.config.models)),
        (Route::Model, &Method::GET) => {
            let id = req.uri().path().trim_end_matches('/').rsplit('/').next().unwrap_or("");
            match state.config.models.iter().find(|m| m.as_str() == id) {
                Some(model) => http::json(200, openai::model_body(model)),
                None => refuse(protocol, Refusal::NotFound),
            }
        }
        (Route::Chat | Route::Messages, &Method::POST) => {
            let key = if keys.is_empty() { None } else { presented };
            chat(state, req, key, protocol).await
        }
        (Route::Models | Route::Model | Route::Chat | Route::Messages, _) => {
            refuse(protocol, Refusal::MethodNotAllowed)
        }
        (Route::Health | Route::Other, _) => refuse(protocol, Refusal::NotFound),
    }
}

async fn read_body(req: Request<Incoming>, max: usize) -> Result<Bytes, Refusal> {
    let declared = req.headers().get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > max as u64) {
        return Err(Refusal::TooLarge);
    }
    match tokio::time::timeout(Duration::from_secs(30), Limited::new(req.into_body(), max).collect()).await {
        Ok(Ok(collected)) => Ok(collected.to_bytes()),
        Ok(Err(e)) if e.is::<LengthLimitError>() => Err(Refusal::TooLarge),
        _ => Err(Refusal::Unreadable),
    }
}

async fn chat(state: &Arc<State>, req: Request<Incoming>, key: Option<Secret>, protocol: Protocol) -> Response<Body> {
    let body = match read_body(req, state.config.limits.max_body).await {
        Ok(body) => body,
        Err(refusal) => return refuse(protocol, refusal),
    };
    let (limits, models) = (&state.config.limits, &state.config.models);
    let parsed = match protocol {
        Protocol::OpenAi => openai::parse_request(&body, limits, models),
        Protocol::Anthropic => anthropic::parse_request(&body, limits, models),
    };
    let chat = match parsed {
        Ok(chat) => chat,
        Err(refusal) => return refuse(protocol, refusal),
    };
    drop(body);
    let (sink, events) = mpsc::channel(64);
    match run::continuation(&state.registry, &chat.trailing_results(), &chat.model, key.as_ref()) {
        Continuation::Fresh => match run::start(state, &chat, key, sink).await {
            Ok(()) => {}
            Err(StartError::Busy) => return refuse(protocol, Refusal::Busy),
            Err(StartError::Cli) => return refuse(protocol, Refusal::CliStart),
            Err(StartError::Internal) => return refuse(protocol, Refusal::Internal),
        },
        Continuation::Continue(handle, results) => {
            if !run::resume(&handle, results, sink).await {
                return refuse(protocol, Refusal::RunEnded);
            }
        }
        Continuation::Refuse => return refuse(protocol, Refusal::Mismatch),
    }
    let json = chat.format.is_some();
    let suffix = random_hex(12).unwrap_or_default();
    let created = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let writer = match protocol {
        Protocol::OpenAi => Writer::OpenAi {
            chunks: Chunks { id: format!("chatcmpl-{suffix}"), model: chat.model.clone(), created },
            usage: chat.include_usage,
        },
        Protocol::Anthropic => Writer::Anthropic(anthropic::Events::new(format!("msg_{suffix}"), chat.model.clone())),
    };
    if chat.stream {
        stream(writer, events, state.config.limits.heartbeat)
    } else {
        whole(writer, events, json).await
    }
}

/// Writes one answer in its protocol's form.
enum Writer {
    OpenAi { chunks: Chunks, usage: bool },
    Anthropic(anthropic::Events),
}

impl Writer {
    fn start(&self) -> Bytes {
        match self {
            Writer::OpenAi { chunks, .. } => chunks.role(),
            Writer::Anthropic(events) => events.start(),
        }
    }

    fn heartbeat(&self) -> Bytes {
        match self {
            Writer::OpenAi { .. } => Bytes::from_static(openai::HEARTBEAT),
            Writer::Anthropic(_) => anthropic::ping(),
        }
    }

    fn text(&mut self, text: &str) -> Vec<Bytes> {
        match self {
            Writer::OpenAi { chunks, .. } => vec![chunks.text(text)],
            Writer::Anthropic(events) => events.text(text),
        }
    }

    /// The last pieces of a stream: the calls (if any), the end and the usage.
    fn end(&mut self, calls: &[OutCall], usage: &Usage, finish: &Finish) -> Vec<Bytes> {
        match self {
            Writer::OpenAi { chunks, usage: with_usage } => {
                let mut out: Vec<Bytes> = calls.iter().enumerate().map(|(i, c)| chunks.tool_call(i, c)).collect();
                out.push(chunks.finish(if calls.is_empty() { finish.openai() } else { "tool_calls" }));
                if *with_usage {
                    out.push(chunks.usage(usage));
                }
                out.push(Bytes::from_static(openai::DONE));
                out
            }
            Writer::Anthropic(events) if calls.is_empty() => events.done(usage, finish),
            Writer::Anthropic(events) => events.tool_calls(calls, usage),
        }
    }

    fn error(&self, message: &str) -> Vec<Bytes> {
        match self {
            Writer::OpenAi { .. } => vec![openai::error_event(message), Bytes::from_static(openai::DONE)],
            Writer::Anthropic(_) => vec![anthropic::error_event(message)],
        }
    }

    fn whole(&self, text: &str, calls: &[OutCall], usage: &Usage, finish: &Finish) -> Response<Body> {
        let value = match self {
            Writer::OpenAi { chunks, .. } => {
                openai::completion(&chunks.id, &chunks.model, chunks.created, text, calls, usage, finish.openai())
            }
            Writer::Anthropic(events) => anthropic::message(&events.id, &events.model, text, calls, usage, finish),
        };
        http::json(200, value.to_string())
    }

    fn whole_error(&self, message: &str) -> Response<Body> {
        let protocol = match self {
            Writer::OpenAi { .. } => Protocol::OpenAi,
            Writer::Anthropic(_) => Protocol::Anthropic,
        };
        error_response(protocol, 502, message, "api_error", "server_error", None)
    }
}

/// The bridge's words when an answer asked to be JSON is not.
pub const NOT_JSON: &str = "the model's answer is not valid JSON";

/// Collects a run's events into one answer. If the client goes away meanwhile, hyper drops this
/// future with `events`, and the run sees its response gone and ends. `json`: the client asked
/// for a JSON answer; a whole answer is checked (and a code fence around it taken off).
async fn whole(writer: Writer, mut events: mpsc::Receiver<Event>, json: bool) -> Response<Body> {
    let mut text = String::new();
    loop {
        match events.recv().await {
            Some(Event::Text(t)) => text.push_str(&t),
            Some(Event::ToolCalls(calls, usage)) => return writer.whole(&text, &calls, &usage, &Finish::Stop),
            Some(Event::Done(usage, finish)) if json && finish == Finish::Stop => {
                return match openai::json_answer(&text) {
                    Some(answer) => writer.whole(&answer, &[], &usage, &finish),
                    None => writer.whole_error(NOT_JSON),
                };
            }
            Some(Event::Done(usage, finish)) => return writer.whole(&text, &[], &usage, &finish),
            Some(Event::Error(message)) => return writer.whole_error(message),
            None => return writer.whole_error(run::CLI_ENDED),
        }
    }
}

/// Streams a run's events as server-sent events. When the client goes away, the body's channel
/// closes, this task ends and drops `events`, and the run sees that and ends too.
fn stream(mut writer: Writer, mut events: mpsc::Receiver<Event>, heartbeat: Duration) -> Response<Body> {
    let (tx, rx) = mpsc::channel::<Bytes>(32);
    tokio::spawn(async move {
        if tx.send(writer.start()).await.is_err() {
            return;
        }
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + heartbeat, heartbeat);
        loop {
            let (out, last): (Vec<Bytes>, bool) = tokio::select! {
                event = events.recv() => match event {
                    Some(Event::Text(t)) => (writer.text(&t), false),
                    Some(Event::ToolCalls(calls, usage)) => (writer.end(&calls, &usage, &Finish::Stop), true),
                    Some(Event::Done(usage, finish)) => (writer.end(&[], &usage, &finish), true),
                    Some(Event::Error(message)) => (writer.error(message), true),
                    None => (writer.error(run::CLI_ENDED), true),
                },
                _ = tick.tick() => (vec![writer.heartbeat()], false),
                _ = tx.closed() => return,
            };
            for bytes in out {
                if tx.send(bytes).await.is_err() {
                    return;
                }
            }
            if last {
                return;
            }
        }
    });
    let mut resp = http::response(200, Some("text/event-stream"), Body::stream(rx));
    resp.headers_mut().insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp
}

/// Runs the bridge until Ctrl+C or SIGTERM.
pub async fn run(config: Config) -> Result<(), String> {
    let public = TcpListener::bind(SocketAddr::new(config.host, config.port))
        .await
        .map_err(|_| format!("cannot listen on {}:{}", config.host, config.port))?;
    let mcp = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), config.mcp_port))
        .await
        .map_err(|_| format!("cannot listen on 127.0.0.1:{} for the tool endpoint", config.mcp_port))?;
    let public_addr = public.local_addr().map_err(|_| "cannot read the listening address".to_string())?;
    let mcp_addr = mcp.local_addr().map_err(|_| "cannot read the tool endpoint address".to_string())?;

    let limits = &config.limits;
    // Another bridge of the same user may be running; its directories are younger than this.
    let stale = cli::sweep_stale((limits.run_timeout * 2).max(Duration::from_secs(3600)));
    if stale > 0 {
        log::line(format_args!("removed {stale} run directories left by an earlier bridge"));
    }
    // The CLI must give up on a tool call later than the bridge does, so that a run always ends
    // through the bridge's own limit.
    let mcp_timeout = limits.followup_timeout + Duration::from_secs(15);
    let child_env = cli::child_env(&|name| std::env::var_os(name), config.credential.as_ref(), mcp_timeout);
    let (stop_tx, stop_rx) = watch::channel(false);
    let max_runs = limits.max_runs;
    let state = Arc::new(State {
        mcp_port: mcp_addr.port(),
        registry: Registry::default(),
        slots: Arc::new(Semaphore::new(max_runs)),
        lockout: Lockout::new(limits.auth_failures, limits.lockout),
        child_env,
        shutdown: stop_rx.clone(),
        config,
    });

    let key_note = match state.config.keys.len() {
        0 => "no key (loopback only)".to_string(),
        1 => "key required".to_string(),
        n => format!("key required, {n} keys"),
    };
    log::line(format_args!(
        "kweb-bridge {} listening on http://{public_addr}/v1 ({key_note})",
        env!("CARGO_PKG_VERSION")
    ));
    log::line(format_args!("tool endpoint on {mcp_addr} (loopback only)"));

    let s = state.clone();
    let api = tokio::spawn(http::serve(public, stop_rx.clone(), move |peer, req| handle(s.clone(), peer, req)));
    let s = state.clone();
    let tools = tokio::spawn(http::serve(mcp, stop_rx, move |peer, req| crate::mcp::handle(s.clone(), peer, req)));

    wait_for_signal().await;
    log::line(format_args!("shutting down"));
    let _ = stop_tx.send(true);
    // Every run holds a slot until its process is gone; taking them all means all are gone.
    let all = u32::try_from(max_runs).unwrap_or(u32::MAX);
    let _ = tokio::time::timeout(Duration::from_secs(15), state.slots.acquire_many(all)).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        let _ = api.await;
        let _ = tools.await;
    })
    .await;
    log::line(format_args!("stopped"));
    Ok(())
}

async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
