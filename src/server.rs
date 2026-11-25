//! The app-facing listener (`/v1/chat/completions`, `/v1/responses`, `/v1/completions`,
//! `/v1/messages`, `/v1/messages/count_tokens`, `/v1/models`, `/health`, `/healthz`), CORS,
//! starting both listeners, and shutting down.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper::body::Incoming;
use hyper::header::{HeaderMap, HeaderValue, CONTENT_LENGTH, ORIGIN, VARY, WWW_AUTHENTICATE};
use hyper::{Method, Request, Response};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch, Semaphore};

use crate::anthropic;
use crate::auth::{self, Lockout};
use crate::cli;
use crate::completions;
use crate::config::Config;
use crate::http::{self, Body};
use crate::log;
use crate::openai::{self, Chunks, OutCall, Refusal};
use crate::responses;
use crate::run::{self, Continuation, Event, Finish, Registry, StartError};
use crate::secret::{random_hex, Secret};
use crate::state::State;
use crate::stream::Usage;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Health,
    Healthz,
    Models,
    Model,
    Chat,
    Responses,
    Completions,
    Messages,
    CountTokens,
    Other,
}

impl Route {
    /// The API routes also answer without the `/v1` prefix, for clients set to the bare address.
    fn of(path: &str) -> Route {
        let path = path.trim_end_matches('/');
        match path {
            "/health" => return Route::Health,
            "/healthz" => return Route::Healthz,
            _ => {}
        }
        let api = path.strip_prefix("/v1").filter(|p| p.is_empty() || p.starts_with('/')).unwrap_or(path);
        match api {
            "/models" => Route::Models,
            "/chat/completions" => Route::Chat,
            "/responses" => Route::Responses,
            "/completions" => Route::Completions,
            "/messages" => Route::Messages,
            "/messages/count_tokens" => Route::CountTokens,
            p if p.strip_prefix("/models/").is_some_and(|id| !id.is_empty() && !id.contains('/')) => Route::Model,
            _ => Route::Other,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Route::Health => "/health",
            Route::Healthz => "/healthz",
            Route::Models => "/v1/models",
            Route::Model => "/v1/models/(id)",
            Route::Chat => "/v1/chat/completions",
            Route::Responses => "/v1/responses",
            Route::Completions => "/v1/completions",
            Route::Messages => "/v1/messages",
            Route::CountTokens => "/v1/messages/count_tokens",
            Route::Other => "(other)",
        }
    }

    /// The Messages routes speak Anthropic's form; the models routes do when the request comes
    /// from an Anthropic client (it sends `anthropic-version` or `x-api-key`); all others
    /// OpenAI's.
    fn protocol(self, headers: &HeaderMap) -> Protocol {
        let anthropic = match self {
            Route::Messages | Route::CountTokens => true,
            Route::Models | Route::Model => {
                headers.contains_key("anthropic-version") || headers.contains_key("x-api-key")
            }
            _ => false,
        };
        if anthropic {
            Protocol::Anthropic(RequestId::new())
        } else {
            Protocol::OpenAi
        }
    }

    fn methods(self) -> &'static str {
        match self {
            Route::Chat | Route::Responses | Route::Completions | Route::Messages | Route::CountTokens => {
                "POST, OPTIONS"
            }
            _ => "GET, HEAD, OPTIONS",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Protocol {
    OpenAi,
    /// With the id the answer carries in its `request-id` header and its error bodies.
    Anthropic(RequestId),
}

/// A request's id as Anthropic's API gives one: `req_` and 24 random hex digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RequestId([u8; 28]);

impl RequestId {
    fn new() -> Self {
        let mut id = *b"req_000000000000000000000000";
        if let Ok(hex) = random_hex(12) {
            id[4..].copy_from_slice(&hex.as_bytes()[..24]);
        }
        RequestId(id)
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or("req_")
    }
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
        Protocol::Anthropic(id) => anthropic::error_body(message, kind, id.as_str()),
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

/// The `Access-Control-Allow-Origin` value for a request's origin: the origin itself when it is
/// listed, `*` when `*` is listed; none otherwise (an unlisted origin is never reflected).
fn allowed_origin(listed: &[String], headers: &HeaderMap) -> Option<HeaderValue> {
    if listed.is_empty() {
        return None;
    }
    let origin = headers.get(ORIGIN)?.to_str().ok()?;
    if listed.iter().any(|o| o == origin) {
        return HeaderValue::from_str(origin).ok();
    }
    listed.iter().any(|o| o == "*").then(|| HeaderValue::from_static("*"))
}

/// The request headers a preflight asks for, when they are plain header names.
fn requested_headers(headers: &HeaderMap) -> HeaderValue {
    const DEFAULT: &str = "authorization, x-api-key, content-type, anthropic-version, anthropic-beta";
    let asked = headers.get("access-control-request-headers").and_then(|v| v.to_str().ok());
    let plain =
        asked.filter(|a| a.len() <= 2048 && a.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_, ".contains(&b)));
    plain.and_then(|a| HeaderValue::from_str(a).ok()).unwrap_or(HeaderValue::from_static(DEFAULT))
}

pub async fn handle(state: Arc<State>, peer: SocketAddr, req: Request<Incoming>) -> Response<Body> {
    let start = Instant::now();
    let method = http::method_name(req.method());
    let route = Route::of(req.uri().path());
    let protocol = route.protocol(req.headers());
    let cors = allowed_origin(&state.config.cors_origins, req.headers());
    let mut resp = if let (Some(origin), &Method::OPTIONS, false) = (&cors, req.method(), route == Route::Other) {
        // A preflight of a listed origin: the browser sends no key with it.
        let mut r = http::response(204, None, Body::empty());
        let h = r.headers_mut();
        h.insert("access-control-allow-origin", origin.clone());
        h.insert("access-control-allow-methods", HeaderValue::from_static(route.methods()));
        h.insert("access-control-allow-headers", requested_headers(req.headers()));
        h.insert("access-control-max-age", HeaderValue::from_static("600"));
        r
    } else {
        let mut r = dispatch(&state, peer.ip(), route, protocol, req).await;
        if let Some(origin) = &cors {
            r.headers_mut().insert("access-control-allow-origin", origin.clone());
        }
        r
    };
    if !state.config.cors_origins.is_empty() {
        resp.headers_mut().append(VARY, HeaderValue::from_static("Origin"));
    }
    if let Protocol::Anthropic(id) = protocol {
        if let Ok(value) = HeaderValue::from_str(id.as_str()) {
            resp.headers_mut().insert("request-id", value);
        }
    }
    http::logged(resp, "api", method, route.label(), start)
}

async fn dispatch(
    state: &Arc<State>,
    ip: IpAddr,
    route: Route,
    protocol: Protocol,
    req: Request<Incoming>,
) -> Response<Body> {
    // The health checks need no key and say nothing but that the bridge answers.
    if matches!(route, Route::Health | Route::Healthz) {
        return match (route, req.method()) {
            (Route::Health, &Method::GET | &Method::HEAD) => http::response(204, None, Body::empty()),
            (_, &Method::GET) => http::response(200, Some("text/plain"), Body::full("ok")),
            (_, &Method::HEAD) => http::response(200, Some("text/plain"), Body::empty()),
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
        (Route::Models, &Method::GET) => {
            // Anthropic's Models API gives 20 a page unless asked; OpenAI's has no pages.
            let default_limit = matches!(protocol, Protocol::Anthropic(_)).then_some(20);
            match openai::models_page(&state.config.models, req.uri().query(), default_limit) {
                Ok(page) => http::json(200, page),
                Err(refusal) => refuse(protocol, refusal),
            }
        }
        (Route::Model, &Method::GET) => {
            let id = req.uri().path().trim_end_matches('/').rsplit('/').next().unwrap_or("");
            match state.config.models.iter().find(|m| m.as_str() == id) {
                Some(model) => http::json(200, openai::model_body(model)),
                None => refuse(protocol, Refusal::NotFound),
            }
        }
        (Route::CountTokens, &Method::POST) => count_tokens(state, req, protocol).await,
        (Route::Chat | Route::Responses | Route::Completions | Route::Messages, &Method::POST) => {
            let key = if keys.is_empty() { None } else { presented };
            chat(state, req, key, route, protocol).await
        }
        (
            Route::Models
            | Route::Model
            | Route::Chat
            | Route::Responses
            | Route::Completions
            | Route::Messages
            | Route::CountTokens,
            _,
        ) => refuse(protocol, Refusal::MethodNotAllowed),
        (Route::Health | Route::Healthz | Route::Other, _) => refuse(protocol, Refusal::NotFound),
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

/// `count_tokens`: the request is read and checked as for `/v1/messages`, nothing runs, and the
/// answer is the bridge's estimate (marked so in a header).
async fn count_tokens(state: &Arc<State>, req: Request<Incoming>, protocol: Protocol) -> Response<Body> {
    let body = match read_body(req, state.config.limits.max_body).await {
        Ok(body) => body,
        Err(refusal) => return refuse(protocol, refusal),
    };
    match anthropic::parse_request(&body, &state.config.limits, &state.config.models) {
        Ok(chat) => {
            let tokens = anthropic::estimate_tokens(&chat);
            let mut resp = http::json(200, serde_json::json!({"input_tokens": tokens}).to_string());
            resp.headers_mut().insert("kweb-token-count", HeaderValue::from_static("estimate"));
            resp
        }
        Err(refusal) => refuse(protocol, refusal),
    }
}

async fn chat(
    state: &Arc<State>,
    req: Request<Incoming>,
    key: Option<Secret>,
    route: Route,
    protocol: Protocol,
) -> Response<Body> {
    let body = match read_body(req, state.config.limits.max_body).await {
        Ok(body) => body,
        Err(refusal) => return refuse(protocol, refusal),
    };
    let (limits, models) = (&state.config.limits, &state.config.models);
    let mut echo = None;
    let parsed = match route {
        Route::Messages => anthropic::parse_request(&body, limits, models),
        Route::Completions => completions::parse_request(&body, limits, models),
        Route::Responses => responses::parse_request(&body, limits, models).map(|(chat, e)| {
            echo = Some(e);
            chat
        }),
        _ => openai::parse_request(&body, limits, models),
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
    let model = chat.model.clone();
    let writer = match route {
        Route::Messages => Writer::Anthropic(anthropic::Events::new(format!("msg_{suffix}"), model)),
        Route::Responses => Writer::Responses(responses::Writer::new(
            format!("resp_{suffix}"),
            model,
            created,
            echo.unwrap_or_default(),
        )),
        Route::Completions => Writer::Completions {
            chunks: completions::Chunks { id: format!("cmpl-{suffix}"), model, created },
            usage: chat.include_usage,
        },
        _ => Writer::OpenAi {
            chunks: Chunks { id: format!("chatcmpl-{suffix}"), model, created },
            usage: chat.include_usage,
        },
    };
    if chat.stream {
        stream(writer, events, state.config.limits.heartbeat)
    } else {
        whole(writer, events, json, protocol).await
    }
}

/// Writes one answer in its protocol's form.
enum Writer {
    OpenAi { chunks: Chunks, usage: bool },
    Completions { chunks: completions::Chunks, usage: bool },
    Responses(responses::Writer),
    Anthropic(anthropic::Events),
}

impl Writer {
    fn start(&mut self) -> Bytes {
        match self {
            Writer::OpenAi { chunks, .. } => chunks.role(),
            // A completion stream has no opening chunk.
            Writer::Completions { .. } => Bytes::from_static(openai::HEARTBEAT),
            Writer::Responses(w) => w.start(),
            Writer::Anthropic(events) => events.start(),
        }
    }

    fn heartbeat(&self) -> Bytes {
        match self {
            Writer::Anthropic(_) => anthropic::ping(),
            _ => Bytes::from_static(openai::HEARTBEAT),
        }
    }

    fn text(&mut self, text: &str) -> Vec<Bytes> {
        match self {
            Writer::OpenAi { chunks, .. } => vec![chunks.text(text)],
            Writer::Completions { chunks, .. } => vec![chunks.text(text)],
            Writer::Responses(w) => w.text(text),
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
            Writer::Completions { chunks, usage: with_usage } => {
                let mut out = vec![chunks.finish(finish)];
                if *with_usage {
                    out.push(chunks.usage(usage));
                }
                out.push(Bytes::from_static(openai::DONE));
                out
            }
            Writer::Responses(w) => w.end(calls, usage, finish),
            Writer::Anthropic(events) if calls.is_empty() => events.done(usage, finish),
            Writer::Anthropic(events) => events.tool_calls(calls, usage),
        }
    }

    fn error(&mut self, message: &str) -> Vec<Bytes> {
        match self {
            Writer::OpenAi { .. } | Writer::Completions { .. } => {
                vec![openai::error_event(message), Bytes::from_static(openai::DONE)]
            }
            Writer::Responses(w) => w.error(message),
            Writer::Anthropic(_) => vec![anthropic::error_event(message)],
        }
    }

    fn whole(&mut self, text: &str, calls: &[OutCall], usage: &Usage, finish: &Finish) -> Response<Body> {
        let value = match self {
            Writer::OpenAi { chunks, .. } => {
                openai::completion(&chunks.id, &chunks.model, chunks.created, text, calls, usage, finish.openai())
            }
            Writer::Completions { chunks, .. } => chunks.whole(text, usage, finish),
            Writer::Responses(w) => w.whole(text, calls, usage, finish),
            Writer::Anthropic(events) => anthropic::message(&events.id, &events.model, text, calls, usage, finish),
        };
        http::json(200, value.to_string())
    }

    fn whole_error(&self, protocol: Protocol, message: &str) -> Response<Body> {
        error_response(protocol, 502, message, "api_error", "server_error", None)
    }
}

/// The bridge's words when an answer asked to be JSON is not.
pub const NOT_JSON: &str = "the model's answer is not valid JSON";

/// Collects a run's events into one answer. If the client goes away meanwhile, hyper drops this
/// future with `events`, and the run sees its response gone and ends. `json`: the client asked
/// for a JSON answer; a whole answer is checked (and a code fence around it taken off).
async fn whole(
    mut writer: Writer,
    mut events: mpsc::Receiver<Event>,
    json: bool,
    protocol: Protocol,
) -> Response<Body> {
    let mut text = String::new();
    loop {
        match events.recv().await {
            Some(Event::Text(t)) => text.push_str(&t),
            Some(Event::ToolCalls(calls, usage)) => return writer.whole(&text, &calls, &usage, &Finish::Stop),
            Some(Event::Done(usage, finish)) if json && finish == Finish::Stop => {
                return match openai::json_answer(&text) {
                    Some(answer) => writer.whole(&answer, &[], &usage, &finish),
                    None => writer.whole_error(protocol, NOT_JSON),
                };
            }
            Some(Event::Done(usage, finish)) => return writer.whole(&text, &[], &usage, &finish),
            Some(Event::Error(message)) => return writer.whole_error(protocol, message),
            None => return writer.whole_error(protocol, run::CLI_ENDED),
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
