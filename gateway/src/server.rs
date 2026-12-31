//! The client-facing API and health routes, CORS, starting both listeners, and shutting down.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::header::{
    HeaderMap, HeaderValue, ALLOW, CONTENT_LENGTH, CONTENT_TYPE, HOST, ORIGIN, RETRY_AFTER, VARY, WWW_AUTHENTICATE,
};
use hyper::{Method, Request, Response};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};

use crate::anthropic;
use crate::auth::{self, Lockout};
use crate::cli;
use crate::codex::ModerationStage;
use crate::codex_rollout::{Failure as ImageToolFailure, Report as Rollout};
use crate::completions;
use crate::config::{ClaudeAccount, Config};
use crate::http::{self, Body};
use crate::image::Image;
use crate::image_work;
use crate::images;
use crate::keys::{Auth, Identity, KeyStore};
use crate::log;
use crate::openai::{self, Chunks, FenceFilter, OutCall, Refusal};
use crate::responses;
use crate::run::safety::{SafetyStop, KEY as SAFETY_STOPS};
use crate::run::{self, AnswerBlock, Continuation, Event, Finish, ImageReport, RunMeta, StartError};
use crate::secret::{random_alnum, random_hex, Secret};
use crate::state::{Parts, State};
use crate::stream::Usage;
use crate::usage::History;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// `/`, `/v1` and `/api/hello`: answered without a key, as a connectivity check (Claude
    /// Code sends `HEAD /api/hello` before it starts).
    Root,
    Health,
    Healthz,
    Models,
    Accounts,
    Model,
    Chat,
    Responses,
    Completions,
    Messages,
    CountTokens,
    Complete,
    Images(images::Operation),
    Unavailable(&'static str, Option<&'static str>),
    Other,
}

impl Route {
    /// The API routes also answer without the `/v1` prefix, for clients set to the bare address.
    fn of(path: &str) -> Route {
        let path = path.trim_end_matches('/');
        match path {
            "" | "/api/hello" => return Route::Root,
            "/health" => return Route::Health,
            "/healthz" => return Route::Healthz,
            _ => {}
        }
        let api = path.strip_prefix("/v1").filter(|p| p.is_empty() || p.starts_with('/')).unwrap_or(path);
        match api {
            // `/v1` as well as `/`.
            "" => Route::Root,
            "/models" => Route::Models,
            "/accounts" => Route::Accounts,
            "/chat/completions" => Route::Chat,
            "/responses" => Route::Responses,
            "/completions" => Route::Completions,
            "/messages" => Route::Messages,
            "/messages/count_tokens" => Route::CountTokens,
            "/complete" => Route::Complete,
            "/images/generations" => Route::Images(images::Operation::Generate),
            "/images/edits" => Route::Images(images::Operation::Edit),
            "/images/variations" => Route::Images(images::Operation::Vary),
            "/embeddings" => Route::Unavailable("/v1/embeddings", Some("embeddings are")),
            "/audio/transcriptions" => Route::Unavailable("/v1/audio/transcriptions", Some("audio transcriptions are")),
            "/audio/translations" => Route::Unavailable("/v1/audio/translations", Some("audio translations are")),
            "/audio/speech" => Route::Unavailable("/v1/audio/speech", Some("speech synthesis is")),
            "/moderations" => Route::Unavailable("/v1/moderations", Some("moderations are")),
            p if p == "/realtime" || p.starts_with("/realtime/") => {
                Route::Unavailable("/v1/realtime", Some("realtime sessions are"))
            }
            "/files" => Route::Unavailable("/v1/files", None),
            "/batches" => Route::Unavailable("/v1/batches", None),
            "/messages/batches" => Route::Unavailable("/v1/messages/batches", None),
            p if p.strip_prefix("/models/").is_some_and(|id| !id.is_empty() && !id.contains('/')) => Route::Model,
            _ => Route::Other,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Route::Root => "/",
            Route::Health => "/health",
            Route::Healthz => "/healthz",
            Route::Models => "/v1/models",
            Route::Accounts => "/v1/accounts",
            Route::Model => "/v1/models/(id)",
            Route::Chat => "/v1/chat/completions",
            Route::Responses => "/v1/responses",
            Route::Completions => "/v1/completions",
            Route::Messages => "/v1/messages",
            Route::CountTokens => "/v1/messages/count_tokens",
            Route::Complete => "/v1/complete",
            Route::Images(images::Operation::Generate) => "/v1/images/generations",
            Route::Images(images::Operation::Edit) => "/v1/images/edits",
            Route::Images(images::Operation::Vary) => "/v1/images/variations",
            Route::Unavailable(path, _) => path,
            Route::Other => "(other)",
        }
    }

    /// The Messages and legacy Text Completions routes speak Anthropic's form; the models routes, and the answer to a path
    /// the gateway does not serve, do when the request comes from an Anthropic client (it sends
    /// `anthropic-version` or `x-api-key`); all others OpenAI's.
    fn protocol(self, headers: &HeaderMap) -> Protocol {
        let anthropic = match self {
            Route::Messages | Route::CountTokens | Route::Complete => true,
            Route::Models | Route::Model | Route::Other => {
                headers.contains_key("anthropic-version") || headers.contains_key("x-api-key")
            }
            _ => false,
        };
        if anthropic {
            Protocol::Anthropic(RequestId::new(true))
        } else {
            Protocol::OpenAi(RequestId::new(false))
        }
    }

    /// The route's short name for usage and activity, and for a refusal of the wrong shape.
    fn name(self) -> &'static str {
        match self {
            Route::Messages | Route::CountTokens => "messages",
            Route::Responses => "responses",
            Route::Completions => "completions",
            Route::Complete => "complete",
            Route::Images(_) => "images",
            _ => "chat",
        }
    }

    fn key_scope(self) -> &'static str {
        match self {
            // Chat can already generate images using the same Codex models and tool.
            Route::Images(_) => "chat",
            Route::Complete => "messages",
            _ => self.name(),
        }
    }

    /// One of the API's own routes (not a health or connectivity check, nor an unknown path).
    fn is_api(self) -> bool {
        !matches!(self, Route::Root | Route::Health | Route::Healthz | Route::Other)
    }

    fn methods(self) -> &'static str {
        match self {
            Route::Chat
            | Route::Responses
            | Route::Completions
            | Route::Messages
            | Route::CountTokens
            | Route::Complete
            | Route::Images(_) => "POST, OPTIONS",
            Route::Unavailable(..) => "GET, POST, OPTIONS",
            _ => "GET, HEAD, OPTIONS",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Protocol {
    /// With the id the answer carries in its `x-request-id` header.
    OpenAi(RequestId),
    /// With the id the answer carries in its `request-id` header and its error bodies.
    Anthropic(RequestId),
}

/// A request's id as the two services write theirs: `req_01` and 22 letters and digits
/// (Anthropic's), or `req_` and 32 hex digits (OpenAI's).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RequestId {
    text: [u8; 36],
    len: usize,
}

impl RequestId {
    fn new(anthropic: bool) -> Self {
        let mut text = *b"req_00000000000000000000000000000000";
        let (from, len, random) = match anthropic {
            true => (6, 28, random_alnum(22)),
            false => (4, 36, random_hex(16)),
        };
        if anthropic {
            text[5] = b'1';
        }
        if let Ok(random) = random {
            text[from..len].copy_from_slice(&random.as_bytes()[..len - from]);
        }
        RequestId { text, len }
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.text[..self.len]).unwrap_or("req_")
    }
}

fn error_response(
    protocol: Protocol,
    status: u16,
    message: &str,
    kind: &str,
    code: &str,
    param: Option<&str>,
    retryable: bool,
) -> Response<Body> {
    let body = match protocol {
        Protocol::OpenAi(_) => openai::error_body(message, kind, code, param),
        Protocol::Anthropic(id) => anthropic::error_body(message, kind, id.as_str(), code),
    };
    json_error(status, body, retryable)
}

fn json_error(status: u16, body: impl Into<Bytes>, retryable: bool) -> Response<Body> {
    let mut resp = http::json(status, body);
    // The OpenAI and Anthropic SDKs follow this header over their own guess from the status.
    let retry = HeaderValue::from_static(if retryable { "true" } else { "false" });
    resp.headers_mut().insert("x-should-retry", retry);
    if status == 429 {
        resp.headers_mut().insert(RETRY_AFTER, HeaderValue::from_static("1"));
    }
    resp
}

fn refuse(protocol: Protocol, refusal: Refusal) -> Response<Body> {
    let kind = match protocol {
        Protocol::OpenAi(_) => refusal.openai_kind(),
        Protocol::Anthropic(_) => refusal.kind(),
    };
    let (status, message, retry) = (refusal.status(), refusal.text(), refusal.retryable());
    if refusal.is_limit() {
        // Which limit, and by how much: numbers and the option's name, nothing of the request.
        log::line(format_args!("refused: {message}"));
    }
    let mut resp = error_response(protocol, status, &message, kind, refusal.code(), refusal.param(), retry);
    resp.extensions_mut().insert(ErrorKind(refusal.code()));
    if refusal == Refusal::FollowupBusy {
        resp.headers_mut().insert(RETRY_AFTER, HeaderValue::from_static("5"));
    }
    if refusal == Refusal::Unauthorized {
        resp.headers_mut().insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    resp
}

/// The kind of an error answer, for the live figures (a fixed word).
#[derive(Debug, Clone, Copy)]
struct ErrorKind(&'static str);

/// The key label a request was let in with, for its log line.
#[derive(Debug, Clone)]
struct KeyLabel(String);

/// A 405 with the methods the route takes.
fn not_allowed(protocol: Protocol, route: Route) -> Response<Body> {
    let mut resp = refuse(protocol, Refusal::MethodNotAllowed);
    resp.headers_mut().insert(ALLOW, HeaderValue::from_static(route.methods()));
    resp
}

/// The headers a browser may read from an answer, besides the plain ones.
const EXPOSED: &str = "request-id, x-request-id, retry-after, x-should-retry, x-effort-used";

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

/// Whether a request names this machine as its host: `localhost`, a loopback address or the
/// address the gateway listens on, with or without a port. A web page that reaches the gateway
/// through a name of its own that it pointed at this machine (DNS rebinding) names that name.
fn host_is_ours(headers: &HeaderMap, uri: &hyper::Uri, listening: IpAddr) -> bool {
    let host = match headers.get(HOST) {
        Some(value) => value.to_str().ok(),
        None => uri.authority().map(|a| a.as_str()),
    };
    let Some(host) = host else { return false };
    let name = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => host.rsplit_once(':').map_or(host, |(name, _port)| name),
    };
    let name = name.strip_suffix('.').unwrap_or(name);
    if name.eq_ignore_ascii_case("localhost") {
        return true;
    }
    name.parse::<IpAddr>().map(auth::canonical).is_ok_and(|ip| ip.is_loopback() || ip == auth::canonical(listening))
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
    // A public request is one whose peer is a trusted proxy (the tunnel). With public access
    // switched off it ends here, whatever it asks for: before the health routes, before a
    // preflight, before the path, the key and the body are looked at, and without touching the
    // lockout, the usage or any key. A direct request (the LAN, this machine) goes on.
    let public = auth::is_trusted(peer.ip(), &state.config.trusted_proxies);
    // Who a public request comes from, for the operator's table of recent addresses: what the
    // proxy names, as the lockout reads it, and nothing else of the request.
    let came = public.then(|| Came::of(&state, peer.ip(), req.headers())).flatten();
    // A misconfigured tunnel must not turn into a direct LAN route. Never use
    // untrusted headers to establish client identity or grant proxy privileges.
    let unnamed_tunnel =
        !public && (req.headers().contains_key("cf-connecting-ip") || req.headers().contains_key("cf-ray"));
    if unnamed_tunnel {
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            log::line(format_args!("WARNING: refusing Cloudflare traffic from an undeclared proxy. Verify the connecting peer before adding its address to --trusted-proxy."));
        }
        let resp = proxy_refusal(
            route,
            protocol,
            "Cloudflare traffic requires a configured trusted proxy.",
            "untrusted_proxy",
        );
        return http::logged(resp, "api", method, route.label(), start, None, None);
    }
    if public && !state.public.is_on() {
        state.public.count_refusal();
        if let Some(came) = &came {
            state.recent.record(came.client, crate::keys::now(), crate::recent::OFF, true, came.proxy);
        }
        return http::logged(public_off(route, protocol), "api", method, route.label(), start, None, None);
    }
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
        let mut r = dispatch(&state, peer.ip(), public, route, protocol, req).await;
        if let Some(origin) = &cors {
            r.headers_mut().insert("access-control-allow-origin", origin.clone());
            r.headers_mut().insert("access-control-expose-headers", HeaderValue::from_static(EXPOSED));
        }
        r
    };
    if !state.config.cors_origins.is_empty() {
        resp.headers_mut().append(VARY, HeaderValue::from_static("Origin"));
    }
    let (name, id) = match protocol {
        Protocol::OpenAi(id) => ("x-request-id", id),
        Protocol::Anthropic(id) => ("request-id", id),
    };
    if let Ok(value) = HeaderValue::from_str(id.as_str()) {
        resp.headers_mut().insert(name, value);
    }
    if matches!(protocol, Protocol::OpenAi(_)) && route.is_api() {
        // What OpenAI's answers say of themselves, and its SDKs and proxies log: the API's
        // version (it has had one, of 2020), and how long the answer took to make (of a stream:
        // until its start).
        let took = HeaderValue::from(u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX));
        resp.headers_mut().insert("openai-processing-ms", took);
        resp.headers_mut().insert("openai-version", HeaderValue::from_static("2020-10-01"));
    }
    state.stats.request();
    if resp.status().is_client_error() || resp.status().is_server_error() {
        let kind = resp
            .extensions()
            .get::<ErrorKind>()
            .map_or_else(|| if resp.status().is_server_error() { "server_error" } else { "client_error" }, |e| e.0);
        state.stats.error(kind);
        state.stats.http_failure(kind, route.label(), resp.status().as_u16());
    }
    let label = resp.extensions().get::<KeyLabel>().map(|k| k.0.clone());
    if let Some(came) = &came {
        let key = came.key_word(label.as_deref(), resp.status().as_u16());
        // Not let in: refused for its key (or the lack of one). What a key may not do is the
        // key's business and is in the usage.
        let denied = label.is_none() && resp.status().as_u16() == 401;
        state.recent.record(came.client, crate::keys::now(), key, denied, came.proxy);
    }
    // Numbers and flags of a request that was read (see `openai::Shape`): never its content.
    let facts = resp.extensions().get::<openai::Shape>().map(|shape| shape.to_string());
    http::logged(resp, "api", method, route.label(), start, label, facts)
}

/// A public request as the table of recent addresses sees it, taken before the request is
/// handed on: the client the proxy names, and what was there to see of a key.
struct Came {
    client: IpAddr,
    /// The proxy named no client: the address is the proxy's own.
    proxy: bool,
    /// No key was sent at all.
    no_key: bool,
    /// The address was locked out when the request came.
    locked: bool,
}

impl Came {
    fn of(state: &State, peer: IpAddr, headers: &HeaderMap) -> Option<Came> {
        let config = &state.config;
        let client = auth::client_ip(peer, headers, &config.trusted_proxies, config.client_ip_header)?;
        Some(Came {
            client,
            proxy: client == auth::canonical(peer),
            no_key: auth::presented(headers).is_empty(),
            locked: state.lockout.is_locked(client) || state.proxy_ceiling.is_locked(peer),
        })
    }

    /// What the request showed for a key: the label it was let in with, or a fixed word.
    fn key_word<'a>(&self, label: Option<&'a str>, status: u16) -> &'a str {
        match (label, status) {
            // A gateway that asks for no key lets every request in as `none`.
            (Some("none"), _) => crate::recent::NO_KEY,
            (Some(label), _) => label,
            (None, 401) if self.locked => crate::recent::LOCKED,
            (None, 401) if self.no_key => crate::recent::NO_KEY,
            (None, 401) => crate::recent::WRONG_KEY,
            (None, _) => crate::recent::NOT_ASKED,
        }
    }
}

/// What a public request gets while public access is switched off: a 503 that says only that,
/// in the form of the route's protocol for the API routes and as plain text for everything else
/// (the health routes and unknown paths alike, so nothing is told about what the gateway serves).
/// Not to be tried again (`x-should-retry: false`, no `retry-after`).
fn public_off(route: Route, protocol: Protocol) -> Response<Body> {
    proxy_refusal(route, protocol, crate::public::OFF_MESSAGE, "public_access_off")
}

fn proxy_refusal(route: Route, protocol: Protocol, message: &'static str, code: &'static str) -> Response<Body> {
    match route {
        Route::Root | Route::Health | Route::Healthz | Route::Other => {
            let mut resp = http::response(503, Some("text/plain"), Body::full(message));
            resp.headers_mut().insert("x-should-retry", HeaderValue::from_static("false"));
            resp
        }
        _ => proxy_error(protocol, message, code),
    }
}

fn public_off_error(protocol: Protocol) -> Response<Body> {
    proxy_error(protocol, crate::public::OFF_MESSAGE, "public_access_off")
}

fn proxy_error(protocol: Protocol, message: &'static str, code: &'static str) -> Response<Body> {
    let kind = match protocol {
        Protocol::OpenAi(_) => "server_error",
        Protocol::Anthropic(_) => "api_error",
    };
    error_response(protocol, 503, message, kind, code, None, false)
}

async fn dispatch(
    state: &Arc<State>,
    ip: IpAddr,
    public: bool,
    route: Route,
    protocol: Protocol,
    req: Request<Incoming>,
) -> Response<Body> {
    // The health checks and `/` need no key and say nothing but that the gateway answers.
    if matches!(route, Route::Health | Route::Healthz | Route::Root) {
        return match (route, req.method()) {
            (Route::Health, &Method::GET | &Method::HEAD) => http::response(204, None, Body::empty()),
            (_, &Method::GET) => http::response(200, Some("text/plain"), Body::full("ok")),
            (_, &Method::HEAD) => http::response(200, Some("text/plain"), Body::empty()),
            _ => {
                let mut r = http::response(405, None, Body::empty());
                r.headers_mut().insert(ALLOW, HeaderValue::from_static(route.methods()));
                r
            }
        };
    }
    // An unknown path is not a guess at the key: 404, before the key is looked at.
    if route == Route::Other {
        return refuse(protocol, Refusal::NotFound);
    }
    let mut key = None;
    let mut identity = Identity::anonymous("none");
    let config = &state.config;
    if !state.keys.required() {
        // Without a key the only thing between a web page and a run is that the page is not this
        // machine's user. A browser says which page a request comes from (`Origin`, on every
        // request a page makes to another site), and a page that reaches the gateway by a name
        // of its own names that name in `Host`. Neither is let in.
        if req.headers().contains_key(ORIGIN) && allowed_origin(&config.cors_origins, req.headers()).is_none() {
            return refuse(protocol, Refusal::WebOrigin);
        }
        if !host_is_ours(req.headers(), req.uri(), state.public_addr.ip()) {
            return refuse(protocol, Refusal::ForeignHost);
        }
    }
    if auth::unnamed_proxy_seen(ip, req.headers(), &config.trusted_proxies) {
        // A proxy on this machine that the gateway was not told about. Said once.
        if !config.trusted_proxies.is_empty() {
            log::line(format_args!(
                "WARNING: a request from this machine carries a proxy's client header (X-Forwarded-For or \
                 CF-Connecting-IP), but this machine is not one of the --trusted-proxy addresses: the header is \
                 ignored and the request is a direct one (not public, and never locked out for wrong keys). If a \
                 proxy runs on this machine, name its address with --trusted-proxy too"
            ));
        } else if state.keys.required() {
            log::line(format_args!(
                "WARNING: a request from this machine carries a proxy's client header (X-Forwarded-For or \
                 CF-Connecting-IP), but no --trusted-proxy is set: every client behind that proxy counts as this \
                 machine and is never locked out for wrong keys. Start the gateway with --trusted-proxy 127.0.0.1 \
                 (and --client-ip-header cf-connecting-ip behind cloudflared)"
            ));
        } else {
            log::line(format_args!(
                "WARNING: a request from this machine carries a proxy's client header, and the gateway runs \
                 without a key: whoever reaches that proxy can use the gateway. Give it a key (--key-file or --keys) \
                 and name the proxy with --trusted-proxy"
            ));
        }
    }
    if state.keys.required() {
        let client = auth::client_ip(ip, req.headers(), &config.trusted_proxies, config.client_ip_header);
        let presented = auth::presented(req.headers());
        // The proxy the request came through, by the connection's own address: the client it
        // names is whatever it says, so the wrong keys of one proxy have a ceiling of their own.
        let proxy = public.then_some(ip);
        let locked = client.is_some_and(|c| state.lockout.is_locked(c))
            || proxy.is_some_and(|p| state.proxy_ceiling.is_locked(p));
        // Any presented key that is right lets the request in (a client may send a placeholder
        // in the other header).
        let verdict = state.keys.check(&presented);
        match verdict {
            Auth::Ok(who, at) if !locked => {
                if let Some(c) = client {
                    state.lockout.success(c);
                }
                // The key as sent, for matching follow-ups to their run: the very one that let the
                // request in (named by the check itself, so a reload of the keys in between
                // cannot leave the run without its key).
                key = presented.get(at).map(|k| Secret::new(String::from_utf8_lossy(k).into_owned()));
                identity = who;
            }
            other => {
                // Only a wrong key that was sent counts toward the lockout: not a missing one, and
                // nothing while the address is locked (that would only lengthen it).
                if let (Some(c), false, false) = (client, locked, presented.is_empty()) {
                    if state.lockout.failure(c) {
                        let named = match &other {
                            Auth::Wrong(Some(label)) => format!(" (the last try named key {label})"),
                            _ => String::new(),
                        };
                        log::line(format_args!("an address was locked out after too many wrong keys{named}"));
                    }
                    if proxy.is_some_and(|p| state.proxy_ceiling.failure(p)) {
                        log::line(format_args!(
                            "WARNING: a trusted proxy was locked out: too many wrong keys came through it, whatever \
                             client addresses it named. Every request through it is refused until the lockout ends"
                        ));
                    }
                }
                tokio::time::sleep(auth::REFUSAL_DELAY).await;
                return refuse(protocol, Refusal::Unauthorized);
            }
        }
    }
    let mut resp = authorized(state, req, key, identity.clone(), public, route, protocol).await;
    resp.extensions_mut().insert(KeyLabel(identity.label));
    resp
}

async fn authorized(
    state: &Arc<State>,
    req: Request<Incoming>,
    key: Option<Secret>,
    identity: Identity,
    public: bool,
    route: Route,
    protocol: Protocol,
) -> Response<Body> {
    match (route, req.method()) {
        (Route::Unavailable(_, feature), _) => {
            let message = match feature {
                Some(feature) => format!("{feature} not available: this gateway runs the Claude and Codex CLIs"),
                None => "not available yet".to_owned(),
            };
            let mut response = error_response(protocol, 501, &message, "server_error", "not_supported", None, false);
            response.extensions_mut().insert(ErrorKind("not_supported"));
            response
        }
        (Route::Accounts, &Method::GET | &Method::HEAD) => {
            let mut names = vec!["default"];
            names.extend(
                state
                    .config
                    .claude_accounts
                    .iter()
                    .filter(|a| a.allows(identity.id.as_deref()))
                    .map(|a| a.name.as_str()),
            );
            http::json(200, serde_json::json!({"accounts":names}).to_string())
        }
        (Route::Models, &Method::GET | &Method::HEAD) => {
            // Anthropic's Models API gives 20 a page unless asked; OpenAI's has no pages.
            let default_limit = matches!(protocol, Protocol::Anthropic(_)).then_some(20);
            let routing = state.routing();
            // Resolve cursors and page boundaries only within this key's catalog.
            let aliases = state.account_names.aliases(&routing, &identity);
            let models: Vec<_> =
                routing.models.iter().filter(|id| identity.allows_model(id)).chain(aliases.keys()).cloned().collect();
            match openai::catalog_page(&models, req.uri().query(), default_limit, Some((&routing, &aliases))) {
                Ok(page) => http::json(200, page),
                Err(refusal) => refuse(protocol, refusal),
            }
        }
        (Route::Model, &Method::GET | &Method::HEAD) => {
            // The id as sent: `sonnet%5B1m%5D` is `sonnet[1m]`.
            let raw = req.uri().path().trim_end_matches('/').rsplit('/').next().unwrap_or("");
            let id = openai::percent_decode(raw).unwrap_or_default();
            let routing = state.routing();
            let aliases = state.account_names.aliases(&routing, &identity);
            if aliases.contains_key(&id) || (routing.models.contains(&id) && identity.allows_model(&id)) {
                http::json(200, openai::catalog_model(&id, Some((&routing, &aliases))))
            } else {
                refuse(protocol, Refusal::NotFound)
            }
        }
        (Route::CountTokens, &Method::POST) => count_tokens(state, req, &identity, protocol).await,
        (
            Route::Chat | Route::Responses | Route::Completions | Route::Messages | Route::Complete | Route::Images(_),
            &Method::POST,
        ) => run_request(state, req, key, identity, public, route, protocol).await,
        (Route::Root | Route::Health | Route::Healthz | Route::Other, _) => refuse(protocol, Refusal::NotFound),
        _ => not_allowed(protocol, route),
    }
}

/// How long a request body may send nothing before it is given up.
const BODY_IDLE: Duration = Duration::from_secs(30);

/// The slowest a whole body may arrive, in bytes a second (256 kbit/s).
const BODY_RATE: usize = 32 * 1024;

/// How long a body that reserved `bytes` may take in all: `BODY_IDLE`, and the time those bytes
/// take at `BODY_RATE`. A sender that keeps a connection alive with a byte now and then holds
/// its part of the budget this long and no longer.
fn body_time(bytes: usize) -> Duration {
    BODY_IDLE + Duration::from_secs((bytes / BODY_RATE) as u64)
}

/// A request body, with its share of the bytes all bodies may hold at once.
struct Read {
    bytes: Bytes,
    _budget: OwnedSemaphorePermit,
    _share: Option<KeyShare>,
}

/// What one body of a named key holds of the body budget; given back when dropped.
struct KeyShare {
    shares: Arc<std::sync::Mutex<std::collections::HashMap<String, usize>>>,
    key_id: String,
    kib: usize,
}

impl KeyShare {
    /// Takes `kib` for the key if it then holds at most `most`.
    fn take(state: &State, key_id: &str, kib: usize, most: usize) -> Option<KeyShare> {
        let mut shares = state.body_shares.lock().unwrap_or_else(|e| e.into_inner());
        let held = shares.get(key_id).copied().unwrap_or(0);
        if held.saturating_add(kib) > most {
            return None;
        }
        shares.insert(key_id.to_string(), held + kib);
        Some(KeyShare { shares: state.body_shares.clone(), key_id: key_id.to_string(), kib })
    }
}

impl Drop for KeyShare {
    fn drop(&mut self) {
        let mut shares = self.shares.lock().unwrap_or_else(|e| e.into_inner());
        match shares.get_mut(&self.key_id) {
            Some(held) if *held > self.kib => *held -= self.kib,
            _ => {
                shares.remove(&self.key_id);
            }
        }
    }
}

/// The most a named key's bodies may hold of the body budget at once, in KiB: one largest body
/// for each run the key may have and one more, as the gateway's own budget is made, but never
/// the whole of it: one largest body always stays for the other keys.
fn key_share_kib(identity: &Identity, limits: &crate::config::Limits) -> usize {
    let runs = identity.max_runs.unwrap_or_else(|| crate::keys::default_key_runs(limits.max_runs));
    let bodies = runs.saturating_add(1).min(limits.max_runs.max(1));
    limits.max_body.div_ceil(1024).saturating_mul(bodies)
}

/// Reads a request body of at most `--max-body` bytes. Its declared length (or the most, when
/// it declares none) is reserved from the gateway's budget first, so that many large bodies at
/// once cannot exhaust memory (429 when the budget is spent, or when a named key holds as much
/// of it as one key may). A slow sender is given up after `BODY_IDLE` without a byte, and after
/// `body_time` in all, which grows with the size, so a large body on a slow line still arrives.
async fn read_body(
    state: &State,
    req: Request<Incoming>,
    limits: &crate::config::Limits,
    identity: &Identity,
) -> Result<Read, Refusal> {
    let max = limits.max_body;
    let declared = req.headers().get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > max as u64) {
        return Err(Refusal::TooLarge);
    }
    let reserve = declared.map_or(max, |n| n as usize);
    let kib = reserve.div_ceil(1024).max(1);
    let share = match &identity.id {
        Some(id) => Some(KeyShare::take(state, id, kib, key_share_kib(identity, limits)).ok_or(Refusal::Busy)?),
        None => None,
    };
    let permits = u32::try_from(kib).unwrap_or(u32::MAX);
    let budget = state.body_budget.clone().try_acquire_many_owned(permits).map_err(|_| Refusal::Busy)?;
    let mut body = req.into_body();
    let mut out = Vec::with_capacity(reserve.min(1 << 20));
    let give_up = tokio::time::Instant::now() + body_time(reserve);
    loop {
        let wait = BODY_IDLE.min(give_up.saturating_duration_since(tokio::time::Instant::now()));
        match tokio::time::timeout(wait, body.frame()).await {
            Ok(Some(Ok(frame))) => {
                if let Ok(data) = frame.into_data() {
                    if out.len() + data.len() > max {
                        return Err(Refusal::TooLarge);
                    }
                    out.extend_from_slice(&data);
                }
            }
            Ok(None) => break,
            _ => return Err(Refusal::Unreadable),
        }
    }
    if declared.is_some_and(|n| n != out.len() as u64) {
        return Err(Refusal::Unreadable);
    }
    Ok(Read { bytes: Bytes::from(out), _budget: budget, _share: share })
}

/// The Claude account a request's header asks for.
struct Requested<'a> {
    account: Option<&'a ClaudeAccount>,
    /// The header is there, if only to ask for the default account.
    explicit: bool,
}

impl<'a> Requested<'a> {
    /// The account to use when the model's name stands for one too: the header may not ask for
    /// another.
    fn with_name(self, named: Option<&'a ClaudeAccount>) -> Result<Option<&'a ClaudeAccount>, Refusal> {
        match named {
            Some(named) if self.explicit && self.account.map(|a| &a.name) != Some(&named.name) => {
                Err(Refusal::KeyAccount)
            }
            Some(named) => Ok(Some(named)),
            None => Ok(self.account),
        }
    }
}

fn requested_account<'a>(
    state: &'a State,
    headers: &hyper::HeaderMap,
    identity: &Identity,
) -> Result<Requested<'a>, Refusal> {
    let mut values = headers.get_all("model-gateway-account").iter();
    let account = match (values.next(), values.next()) {
        (None, None) => return Ok(Requested { account: None, explicit: false }),
        (Some(v), None) if v == "default" => None,
        (Some(v), None) => Some(
            state
                .config
                .claude_accounts
                .iter()
                .find(|a| v == a.name.as_str() && a.allows(identity.id.as_deref()))
                .ok_or(Refusal::KeyAccount)?,
        ),
        _ => return Err(Refusal::KeyAccount),
    };
    Ok(Requested { account, explicit: true })
}

/// `count_tokens`: the request is read and checked as for `/v1/messages`, nothing runs, and the
/// answer is the gateway's estimate (marked so in a header).
async fn count_tokens(
    state: &Arc<State>,
    req: Request<Incoming>,
    identity: &Identity,
    protocol: Protocol,
) -> Response<Body> {
    // A part of the Messages route: a key that may not use that route may not use this either.
    if !identity.allows_route(Route::CountTokens.key_scope()) {
        return refuse(protocol, Refusal::KeyRoute);
    }
    let requested = match requested_account(state, req.headers(), identity) {
        Ok(requested) => requested,
        Err(refusal) => return refuse(protocol, refusal),
    };
    let limits = state.limits();
    let body = match read_body(state, req, &limits, identity).await {
        Ok(body) => body,
        Err(refusal) => return refuse(protocol, refusal),
    };
    let routing = state.routing();
    let aliases = state.account_names.aliases(&routing, identity);
    let models = with_aliases(&routing.models, &aliases);
    match anthropic::parse_request(&body.bytes, &limits, &models) {
        Ok(chat) if !aliases.contains_key(&chat.model) && !identity.allows_model(&chat.model) => {
            refuse(protocol, Refusal::KeyModel)
        }
        Ok(chat) => {
            let alias = aliases.get(&chat.model).copied();
            let model = alias.map_or(chat.model.as_str(), |(base, _)| base);
            match requested.with_name(alias.map(|(_, selected)| selected)) {
                Ok(Some(_)) if run::Backend::of(&routing, model) != run::Backend::Claude => {
                    return refuse(protocol, Refusal::KeyAccount)
                }
                Ok(_) => {}
                Err(refusal) => return refuse(protocol, refusal),
            }
            let tokens = anthropic::estimate_tokens(&chat);
            let mut resp = http::json(200, serde_json::json!({"input_tokens": tokens}).to_string());
            resp.headers_mut().insert("model-gateway-token-count", HeaderValue::from_static("estimate"));
            resp
        }
        Err(refusal) => refuse(protocol, refusal.on_route("messages")),
    }
}

fn with_aliases<'a>(
    models: &'a [String],
    aliases: &crate::account_names::Aliases<'_>,
) -> std::borrow::Cow<'a, [String]> {
    if aliases.is_empty() {
        return std::borrow::Cow::Borrowed(models);
    }
    std::borrow::Cow::Owned(models.iter().chain(aliases.keys()).cloned().collect())
}

/// The model of a request that was refused before its model was known, in the usage history.
const NO_MODEL: &str = "-";

/// A request to one of the run routes. Every such request that came with a good key is counted
/// in the usage history, whatever becomes of it: an answer, a refusal (counted as an error, with
/// the model `-` when it was refused before its model was read), or a client that went away.
async fn run_request(
    state: &Arc<State>,
    req: Request<Incoming>,
    key: Option<Secret>,
    identity: Identity,
    public: bool,
    route: Route,
    protocol: Protocol,
) -> Response<Body> {
    let mut meter = Some(Meter::new(state, &identity.label, NO_MODEL, route.name()));
    match answer(state, req, key, (&identity, public), route, protocol, &mut meter).await {
        Ok(response) => response,
        Err(refusal) => {
            // A request refused after it was read still has its numbers in the log.
            let shape = meter.as_ref().and_then(|m| m.shape);
            if let Some(meter) = meter.as_mut() {
                meter.failed();
            }
            let mut response = refuse(protocol, refusal);
            if let Some(shape) = shape {
                response.extensions_mut().insert(shape);
            }
            response
        }
    }
}

/// What a request brings for a run that waits.
#[derive(Default)]
struct Follow {
    /// The tool results it ends with, for finding the run that waits for them.
    results: Vec<openai::ToolOut>,
    /// What the user wrote while that run was working.
    words: Option<openai::Content>,
    /// What a waiting run held that was ended instead of continued.
    room: Option<run::Inherited>,
}

/// The tool results a request ends with, and whether a waiting run was ended instead of
/// continued.
///
/// When something follows the results it is one of three things (`openai::AfterResults`). Notes
/// of the client itself (Claude Code's `<system-reminder>` blocks) go with the results into the
/// run that waits for exactly these results. What the user wrote while the model was working,
/// marked as that by the client, goes into that run too, but as a message of the user's outside
/// the results; so does a parent agent's message, as the parent's. Other words of the user's are
/// a new turn, and so are those for a run that cannot take any (`RunHandle::takes_words`): the waiting run is ended and the request starts a fresh
/// run from the whole conversation, where they are the user's message and not part of a tool's
/// output. When no run waits, nothing is changed
/// either way: the request starts a fresh run as it was sent.
///
/// A request that offers other tools than the waiting run was started with is not continued in
/// it either: a CLI process keeps the tools it began with, and each request says anew which
/// tools the model may call (Claude Code adds the tools its tool search found; a client may take
/// them all away for a last answer). The waiting run is ended and the request starts a fresh
/// run with its own tools. Sessions and all AGY runs also need the original conversation:
/// a client may have replaced the history with a summary while the process was waiting.
///
/// `other_cli`: whether the request goes from the waiting run to or from Antigravity without a
/// session. `continuation` refuses that, whatever else the follow-up changes.
fn results_of(
    state: &State,
    chat: &openai::ChatRequest,
    after: Option<openai::AfterResults>,
    key: Option<&Secret>,
    history_limits: Option<&crate::config::Limits>,
    other_cli: impl Fn(&run::RunHandle) -> bool,
    can_start: impl FnOnce() -> Result<(), StartError>,
) -> Result<Follow, Refusal> {
    let (results, words, new_turn) = match after {
        Some(openai::AfterResults::Reminders(with)) => (with, None, false),
        Some(openai::AfterResults::UserTurn(with)) => (with, None, true),
        Some(openai::AfterResults::Words(with, said)) => (with, Some(said), false),
        None => (chat.trailing_results(), None, false),
    };
    if results.is_empty() {
        return Ok(Follow::default());
    }
    let waiting: Vec<_> = state.registry.waiting_all(&results, key).into_iter().flatten().collect();
    let Some(handle) = waiting.first() else {
        // No live calls: start with the request as supplied, notes and user messages included.
        return Ok(Follow::default());
    };
    let fresh_allowed = !(state.is_draining() || *state.shutdown.borrow());
    // Let continuation reject malformed results before a history edit, other
    // tools or a new user message can turn them into a replay.
    let mut seen = std::collections::HashSet::new();
    if waiting.len() != results.len()
        || waiting.iter().any(|h| !Arc::ptr_eq(handle, h))
        || results.iter().any(|t| !seen.insert(&t.id))
        || other_cli(handle)
    {
        return Ok(Follow { results, words, room: None });
    }
    let restart = if new_turn {
        Some(run::Restart::NewTurn)
    } else if words.is_some() && !handle.takes_words() {
        Some(run::Restart::CannotSteer)
    } else if let Some(limits) = history_limits {
        handle.tool_change(chat, limits, &results)
    } else {
        // A stateless Claude or Codex client may send just the current tool round.
        (fresh_allowed && !handle.tools_match(chat)).then_some(run::Restart::Tools)
    };
    let Some(why) = restart else {
        // Check exactly the text turn/steer would send, before taking the calls or saving a
        // receipt. The client can still supply these results with a shorter message.
        if handle.model == chat.model
            && state.routing().is_codex(&handle.model)
            && words.as_ref().is_some_and(|said| !crate::codex::text_fits(&said.text()))
        {
            return Err(Refusal::CodexInputTooLong);
        }
        return Ok(Follow { results, words, room: None });
    };
    if let Err(error) = can_start() {
        why.log_refused();
        return Err(start_refusal(state, chat, error));
    }
    let ended = run::abandon(&state.registry, &results, key);
    if ended.is_some() {
        why.log(&state.registry, &handle.report());
    }
    Ok(Follow { room: ended, ..Follow::default() })
}

async fn answer(
    state: &Arc<State>,
    req: Request<Incoming>,
    key: Option<Secret>,
    (identity, public): (&Identity, bool),
    route: Route,
    protocol: Protocol,
    meter: &mut Option<Meter>,
) -> Result<Response<Body>, Refusal> {
    let route_name = route.name();
    if !identity.allows_route(route.key_scope()) {
        return Err(Refusal::KeyRoute);
    }
    let limits = state.limits();
    let content_type = req.headers().get(CONTENT_TYPE).cloned();
    let mut ids = req.headers().get_all("model-gateway-session").iter();
    let session = match (ids.next(), ids.next()) {
        (None, None) => None,
        (Some(id), None) if key.is_some() && matches!(route, Route::Chat | Route::Messages) => {
            Some(id.to_str().ok().and_then(run::session_id).ok_or(Refusal::InvalidSession)?)
        }
        _ => return Err(Refusal::InvalidSession),
    };
    let requested = requested_account(state, req.headers(), identity)?;
    let response_usage = req.headers().get("model-gateway-usage").is_some_and(|v| v == "response");
    let body = read_body(state, req, &limits, identity).await?;
    let mut echo = None;
    let mut image_reply = None;
    let routing = state.routing();
    let aliases = state.account_names.aliases(&routing, identity);
    let mut chat = if let Route::Images(operation) = route {
        let request =
            state.image_budget.begin(body.bytes.len(), openai::max_values(limits.max_body).min(body.bytes.len()))?;
        let parsing = request.clone();
        let parse_routing = routing.clone();
        let parse_limits = limits.clone();
        let (chat, reply) = image_work::blocking(move || {
            let _reservation = parsing;
            let content_type = content_type.as_ref().and_then(|v| v.to_str().ok());
            // Keep the body and its read permits in the worker if the client disconnects.
            let body = body;
            images::parse_request(operation, content_type, &body.bytes, &parse_limits, &parse_routing)
        })
        .await??;
        image_reply = Some((reply, request));
        chat
    } else {
        let bytes = &body.bytes;
        let models = &*with_aliases(&routing.models, &aliases);
        let parsed = match route {
            Route::Messages => anthropic::parse_request(bytes, &limits, models),
            Route::Complete => anthropic::parse_completion(bytes, &limits, models),
            Route::Completions => completions::parse_request(bytes, &limits, models),
            Route::Responses => responses::parse_request(bytes, &limits, models).map(|(chat, e)| {
                echo = Some(e);
                chat
            }),
            _ => openai::parse_request(bytes, &limits, models),
        };
        drop(body);
        parsed.map_err(|refusal| refusal.on_route(route_name))?
    };
    let shape = chat.shape();
    let client_model = chat.model.clone();
    let alias = aliases.get(&chat.model).copied();
    if let Some((base, _)) = alias {
        chat.model = base.to_owned();
    }
    // The history counts the model that answers, by whichever name it was asked.
    if let Some(meter) = meter.as_mut() {
        meter.model = chat.model.clone();
        meter.shape = Some(shape);
    }
    let account = requested.with_name(alias.map(|(_, selected)| selected))?;
    if !identity.allows_model(&chat.model) {
        return Err(Refusal::KeyModel);
    }
    let backend = run::Backend::of(&routing, &chat.model);
    if account.is_some() && backend != run::Backend::Claude {
        return Err(Refusal::KeyAccount);
    }
    let meta = RunMeta {
        route: route_name,
        protocol: match protocol {
            Protocol::OpenAi(_) => "openai",
            Protocol::Anthropic(_) => "anthropic",
        },
        label: identity.label.clone(),
        key_id: identity.id.clone(),
        public,
        shape,
    };
    if let Some((reply, request)) = image_reply {
        let meter = meter.as_mut().ok_or(Refusal::Internal)?;
        let lease = state.image_budget.finish_admission(request, reply.count, limits.max_image_bytes)?;
        let mut response =
            image_answer(state, &chat, key, &meta, (identity, protocol), meter, (reply, lease.clone())).await?;
        response.body_mut().hold_image(lease);
        response.extensions_mut().insert(shape);
        return Ok(response);
    }
    let fingerprint = run::followup_id(&chat, &client_model, echo.as_ref());
    if matches!(route, Route::Chat | Route::Messages | Route::Responses) {
        crate::effort::resolve(&routing, &mut chat).map_err(|e| e.on_route(route_name))?;
    } else if chat.effort.is_none() {
        chat.effort.clone_from(&routing.effort);
    }
    let mut used = crate::effort::used(&chat).to_owned();
    let (sink, mut events) = mpsc::channel(64);
    let mut started = false;
    let account_name = account.map(|a| a.name.as_str());
    let scope = run::replay::Scope { session, route: route_name, public };
    let after = chat.after_results();
    let new_turn = matches!(after, Some(openai::AfterResults::UserTurn(_)));
    let retry = |rewinding| match fingerprint {
        Some(id) => state.registry.replay(id, scope, key.as_ref(), account_name, || {
            new_turn
                || rewinding
                || openai::tool_followup_boundary(&chat.messages).is_some_and(|end| {
                    chat.messages[end..].iter().any(|message| {
                        matches!(message, openai::Message::Tool { call_id, .. }
                        if state.registry.waiting(call_id, key.as_ref()).is_some())
                    })
                })
        }),
        None => Ok(None),
    };
    let alnum = |len: usize| random_alnum(len).unwrap_or_default();
    let mut reply = run::replay::ReplyId {
        created: crate::keys::now(),
        id: match route {
            Route::Messages => format!("msg_01{}", alnum(22)),
            Route::Complete => format!("compl_01{}", alnum(22)),
            Route::Responses => format!("resp_{}", random_hex(24).unwrap_or_default()),
            Route::Completions => format!("cmpl-{}", alnum(29)),
            _ => format!("chatcmpl-{}", alnum(29)),
        },
    };
    let replay = 'attach: {
        if let Some(replay) = retry(false)? {
            break 'attach Some(replay);
        }
        for msg in &chat.messages {
            if let openai::Message::Tool { call_id, .. } = msg {
                if state
                    .registry
                    .waiting(call_id, key.as_ref())
                    .is_some_and(|h| h.account.as_deref() != account_name || !h.session_matches(session, &meta))
                {
                    return Err(Refusal::ToolScope);
                }
            }
        }
        // Reserve before possibly abandoning a waiting turn. A competing request
        // must not start another run in the gap between eviction and replacement.
        let _reservation = match (session, key.as_ref()) {
            (Some(id), Some(key)) => match state.registry.reserve_session(id, key, account_name, &meta) {
                Some(reservation) => Some(reservation),
                None => {
                    if let Some(replay) = retry(false)? {
                        break 'attach Some(replay);
                    }
                    return Err(Refusal::SessionBusy);
                }
            },
            _ => None,
        };
        let history_limits = (session.is_some() || backend == run::Backend::Agy).then_some(limits.as_ref());
        // Asked before a waiting run is ended for a request that cannot start.
        let cap = key_cap(state, identity);
        let kept = if backend == run::Backend::Agy {
            run::agy_session::reserve(state, &chat, &limits, session, key.as_ref(), &meta).await
        } else {
            Ok(None)
        };
        let agy_replay_too_long = !matches!(kept, Ok(None));
        // Do not flatten the whole Codex history on every live tool result. Check
        // it only when replacing a waiting run or starting a fresh one.
        let reserve_codex = || {
            if backend == run::Backend::Codex {
                run::reserve_codex(state, &chat, &limits, session, key.as_ref(), &meta, cap)
            } else {
                Ok(None)
            }
        };
        let mut checked = None;
        let named = identity.id.as_deref().zip(cap);
        let other_cli = |h: &run::RunHandle| session.is_none() && h.is_agy() != (backend == run::Backend::Agy);
        let can_start = || {
            let codex = checked.get_or_insert_with(reserve_codex);
            let error = kept.as_ref().err().or_else(|| codex.as_ref().err()).copied();
            run::can_start(state, named, account, (public, error))
        };
        let Follow { results, words, room: room_coming } =
            results_of(state, &chat, after, key.as_ref(), history_limits, other_cli, can_start)?;
        // Neither way to give them to the run that waits is open: it goes on waiting.
        if let (run::Backend::Agy, true, Some(said)) = (backend, kept.is_err(), &words) {
            let waiting = state.registry.waiting_all(&results, key.as_ref()).into_iter().flatten().next();
            if waiting.is_some_and(|h| !run::agy_session::words_fit(&h, &results, said)) {
                return Err(Refusal::AgyInputTooLong);
            }
        }
        let payer = || run::Payer::new(state, &meta, &chat.model);
        let receipt = fingerprint.map(|fingerprint| run::replay::Receipt { fingerprint, scope, reply: reply.clone() });
        match run::continue_request(&state.registry, &results, &chat.model, key.as_ref(), receipt) {
            Continuation::Fresh => {
                // Another request may have claimed the calls since the first lookup.
                if let Some(replay) = retry(room_coming.is_some())? {
                    break 'attach Some(replay);
                }
                let codex_kept = checked.unwrap_or_else(reserve_codex).map_err(|e| start_refusal(state, &chat, e))?;
                let agy_recovery = if backend == run::Backend::Agy && room_coming.is_none() {
                    run::agy_session::recovery::reserve(
                        state,
                        &chat,
                        &limits,
                        key.as_ref(),
                        scope,
                        fingerprint,
                        !agy_replay_too_long,
                    )
                    .await?
                } else {
                    None
                };
                let agy_kept = if agy_recovery.is_some() { Ok(None) } else { kept }.map_err(|e| {
                    if e == StartError::AgyReplayTooLong && openai::tool_followup_boundary(&chat.messages).is_some() {
                        log::line(format_args!(
                            "Antigravity replay refused: no matching run for tool results and history exceeds the input limit"
                        ));
                    }
                    start_refusal(state, &chat, e)
                })?;
                let next = if let (Some(id), Some(key)) = (session, key.as_ref()) {
                    if state.is_draining() || *state.shutdown.borrow() {
                        return Err(Refusal::Draining);
                    }
                    state
                        .registry
                        .next_turn(
                            id,
                            key,
                            account_name,
                            &meta,
                            (&chat, &limits),
                            run::can_start(state, named, account, (public, None)),
                        )
                        .map_err(|e| start_refusal(state, &chat, e))?
                } else {
                    run::Next::New(None)
                };
                let fresh = match next {
                    run::Next::Busy => return Err(Refusal::SessionBusy),
                    run::Next::Reuse(handle, input) => {
                        // Replay only when the actor never accepted the new input. It is ending then.
                        run::send_turn(&state.registry, &handle, input, &chat, payer(), sink.clone())
                            .await
                            .err()
                            .map(Some)
                    }
                    run::Next::New(replaced) => Some(replaced),
                };
                if let Some(replaced) = fresh {
                    let options = run::StartOptions {
                        claude_mode: identity.claude_mode,
                        room_coming: replaced.or(room_coming),
                        response_usage,
                        account: account.cloned(),
                        session,
                        agy_kept,
                        codex_kept,
                        agy_recovery: agy_recovery.map(|claim| {
                            let receipt = fingerprint.map(|fingerprint| run::replay::Receipt {
                                fingerprint,
                                scope,
                                reply: reply.clone(),
                            });
                            (claim, receipt)
                        }),
                        ..Default::default()
                    };
                    drop(start_run(state, &chat, key, sink.clone(), meta, identity, options).await?);
                    started = true;
                }
            }
            Continuation::Continue(handle, results) => {
                // A parked process keeps the effort it was launched with.
                used.clone_from(&handle.effort_used);
                handle.tool_history(&chat, &limits, agy_replay_too_long);
                let words = words.map(|said| {
                    let whole = handle.long_results.as_ref().and_then(|long| {
                        let nonce = random_hex(8).ok()?;
                        Some(chat.prompt(&nonce).1.marked_text(&long.view))
                    });
                    run::Words { said, replay: whole.and_then(|text| crate::agy::user_message_line(&text)) }
                });
                if !run::resume(&handle, results, words, &chat, payer(), sink.clone()).await {
                    return Err(Refusal::RunEnded);
                }
            }
            Continuation::Refuse => {
                if let Some(replay) = retry(false)? {
                    break 'attach Some(replay);
                }
                return Err(Refusal::Mismatch);
            }
        }
        None
    };
    let Some(mut meter) = meter.take() else { return Err(Refusal::Internal) };
    if started {
        meter.counts.runs = 1;
    }
    if let Some((answer, effort)) = replay {
        used = effort;
        reply = answer.reply.clone();
        meter.count_usage = false;
        events = answer.receiver();
    }
    drop(sink);
    let ended = backend.ended();
    let json = chat.format.is_some();
    let model = client_model;
    let run::replay::ReplyId { id, created } = reply;
    let writer = match route {
        Route::Messages => Writer::Anthropic(anthropic::Events::new(id, model, chat.show_thinking)),
        Route::Complete => Writer::AnthropicCompletion(anthropic::Completion { id, model }),
        Route::Responses => {
            Writer::Responses(Box::new(responses::Writer::new(id, model, created, echo.unwrap_or_default())))
        }
        Route::Completions => {
            Writer::Completions { chunks: completions::Chunks { id, model, created }, usage: chat.include_usage }
        }
        _ => Writer::OpenAi {
            chunks: Chunks { id, model, created, with_usage: chat.include_usage },
            usage: chat.include_usage,
            reasoning: Default::default(),
        },
    };
    let mut response = if chat.stream {
        // Twice the run's own wait: the run notices a client that stopped reading first, and
        // this is only the backstop.
        stream(writer, events, (limits.heartbeat, limits.followup_timeout * 2), json, (protocol, ended), meter).await
    } else {
        whole(writer, events, json, fingerprint.is_some(), (protocol, ended), meter).await
    };
    response.headers_mut().insert("x-effort-used", HeaderValue::from_str(&used).map_err(|_| Refusal::Internal)?);
    if backend == run::Backend::Claude {
        if let Ok(v) = HeaderValue::from_str(account_name.unwrap_or("default")) {
            response.headers_mut().insert("model-gateway-account", v);
        }
    }
    response.extensions_mut().insert(shape);
    Ok(response)
}

async fn start_run(
    state: &Arc<State>,
    chat: &openai::ChatRequest,
    key: Option<Secret>,
    sink: mpsc::Sender<Event>,
    meta: RunMeta,
    identity: &Identity,
    options: run::StartOptions,
) -> Result<tokio::task::JoinHandle<()>, Refusal> {
    if state.is_draining() {
        return Err(Refusal::Draining);
    }
    run::start(state, chat, key, sink, meta, key_cap(state, identity), options)
        .await
        .map_err(|e| start_refusal(state, chat, e))
}

/// A named key's own limit, or half the gateway's when it has none (at least one).
fn key_cap(state: &State, identity: &Identity) -> Option<usize> {
    let asked = identity.max_runs.unwrap_or_else(|| crate::keys::default_key_runs(state.limits().max_runs));
    Some(state.key_runs(identity.id.as_ref()?, asked))
}

fn start_refusal(state: &State, chat: &openai::ChatRequest, error: StartError) -> Refusal {
    match error {
        StartError::Busy => Refusal::Busy,
        StartError::Draining => Refusal::Draining,
        StartError::PublicOff => Refusal::PublicOff,
        StartError::AgyInputTooLong => Refusal::AgyInputTooLong,
        StartError::AgyReplayTooLong => Refusal::AgyReplayTooLong,
        StartError::CodexInputTooLong => Refusal::CodexInputTooLong,
        StartError::KeyBusy => Refusal::KeyBusy,
        StartError::Cli => match run::Backend::of(&state.routing(), &chat.model) {
            run::Backend::Claude => Refusal::CliStart,
            run::Backend::Codex => Refusal::CodexStart,
            run::Backend::Agy => Refusal::AgyStart,
        },
        StartError::Internal => Refusal::Internal,
    }
}

async fn image_answer(
    state: &Arc<State>,
    chat: &openai::ChatRequest,
    key: Option<Secret>,
    meta: &RunMeta,
    (identity, protocol): (&Identity, Protocol),
    meter: &mut Meter,
    (reply, lease): (images::Reply, Arc<image_work::Lease>),
) -> Result<Response<Body>, Refusal> {
    let created = crate::keys::now();
    // Image requests bypass the normal chat preflight and have no saved thread.
    run::reserve_codex(state, chat, &state.limits(), None, None, meta, None)
        .map_err(|e| start_refusal(state, chat, e))?;
    let mut images = Vec::with_capacity(reply.count);
    for index in 0..reply.count {
        if meta.public && !state.public.is_on() {
            meter.failed();
            return Ok(public_off_error(protocol));
        }
        let (sink, events) = mpsc::channel(1);
        let options = run::StartOptions { image: Some(lease.clone()), ..Default::default() };
        let run = start_run(state, chat, key.clone(), sink, meta.clone(), identity, options).await?;
        meter.counts.runs += 1;
        match collect_whole(
            events,
            run::Backend::Codex.ended(),
            meter,
            image_work::MAX_DIAGNOSTIC,
            &mut SafetyStops::new(),
        )
        .await
        {
            Ok(answer) if answer.finish.is_none() => {
                meter.failed();
                return Ok(whole_error(protocol, &run::CODEX_ERROR.into()));
            }
            Ok(answer) => match answer.images.into_iter().next() {
                Some(image) => match reply.output.render(image, lease.clone(), state.limits().max_image_bytes).await {
                    Ok(rendered) => images.push(rendered),
                    Err(error) => {
                        meter.failed();
                        let mut response =
                            error_response(protocol, 502, error.message(), "server_error", error.code(), None, false);
                        response.extensions_mut().insert(ErrorKind(error.code()));
                        return Ok(response);
                    }
                },
                None => {
                    meter.failed();
                    return Ok(no_image(protocol, &answer.text, answer.image_report));
                }
            },
            Err((message, text, report)) => {
                meter.failed();
                return Ok(image_run_error(protocol, &message, &text, report));
            }
        }
        if index + 1 < reply.count {
            // A completed answer arrives before cleanup releases the process slot.
            run.await.map_err(|_| Refusal::Internal)?;
        }
    }
    let body = image_work::blocking(move || {
        let _lease = lease;
        reply.body(created, images)
    })
    .await??;
    Ok(http::json(200, body))
}

/// Counts one answer into the usage history when it is done (or dropped): requests, a run when
/// it started one, tokens, errors, time. Nothing of the content.
struct Meter {
    state: Arc<State>,
    label: String,
    model: String,
    route: &'static str,
    start: Instant,
    counts: crate::usage::Counts,
    count_usage: bool,
    /// The request in numbers and flags, once it was read (for the log line of a refusal).
    shape: Option<openai::Shape>,
}

impl Meter {
    fn new(state: &Arc<State>, label: &str, model: &str, route: &'static str) -> Meter {
        let counts = crate::usage::Counts { requests: 1, ..Default::default() };
        Meter {
            state: state.clone(),
            label: label.into(),
            model: model.into(),
            route,
            start: Instant::now(),
            counts,
            count_usage: true,
            shape: None,
        }
    }

    fn usage(&mut self, usage: &Usage) {
        if self.count_usage {
            self.counts.tokens(usage);
        }
    }

    fn failed(&mut self) {
        self.counts.errors = 1;
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        self.counts.millis = self.start.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        self.state.record_usage(&self.label, &self.model, self.route, &self.counts);
    }
}

/// Writes one answer in its protocol's form.
enum Writer {
    OpenAi { chunks: Chunks, usage: bool, reasoning: openai::Reasoning },
    Completions { chunks: completions::Chunks, usage: bool },
    Responses(Box<responses::Writer>),
    Anthropic(anthropic::Events),
    AnthropicCompletion(anthropic::Completion),
}

impl Writer {
    /// The opening of a stream. Anthropic's `message_start` carries the input usage, so it waits
    /// for the CLI's own start of the turn (`usage`), or for anything else to send.
    fn start(&mut self, usage: Option<&Usage>) -> Bytes {
        match self {
            Writer::OpenAi { chunks, .. } => chunks.role(),
            // A completion stream has no opening chunk.
            Writer::Completions { .. } => Bytes::from_static(openai::HEARTBEAT),
            Writer::Responses(w) => w.start(),
            Writer::Anthropic(events) => events.start(usage.unwrap_or(&Usage::default())),
            Writer::AnthropicCompletion(_) => anthropic::ping(),
        }
    }

    fn waits_for_start(&self) -> bool {
        matches!(self, Writer::Anthropic(_))
    }

    fn heartbeat(&self) -> Bytes {
        match self {
            Writer::Anthropic(_) | Writer::AnthropicCompletion(_) => anthropic::ping(),
            _ => Bytes::from_static(openai::HEARTBEAT),
        }
    }

    fn completed_at(&mut self, at: u64) {
        if let Writer::Responses(w) = self {
            w.completed_at = Some(at);
        }
    }

    /// Can a nonempty thinking delta be the first visible output of this response?
    fn shows_thinking(&self) -> bool {
        match self {
            Writer::OpenAi { .. } => true,
            Writer::Anthropic(events) => events.show_thinking,
            Writer::Responses(w) => w.shows_thinking(),
            Writer::Completions { .. } | Writer::AnthropicCompletion(_) => false,
        }
    }

    fn thinking(&mut self, thinking: &str) -> Vec<Bytes> {
        match self {
            Writer::OpenAi { chunks, reasoning, .. } => {
                reasoning.push(thinking).iter().map(|piece| chunks.reasoning(piece)).collect()
            }
            Writer::Responses(w) => w.thinking(thinking),
            Writer::Anthropic(events) => events.thinking(thinking),
            Writer::Completions { .. } | Writer::AnthropicCompletion(_) => Vec::new(),
        }
    }

    /// Whether thinking closes the item or block of the text before it. Chat has one text and keeps
    /// thinking out of it by itself (`openai::Reasoning`).
    fn thinking_ends_text(&self) -> bool {
        matches!(self, Writer::Responses(_) | Writer::Anthropic(_))
    }

    fn close_thinking(&mut self) -> Vec<Bytes> {
        match self {
            Writer::OpenAi { reasoning, .. } => {
                reasoning.block_ended();
                Vec::new()
            }
            Writer::Responses(w) => w.close_thinking(),
            Writer::Anthropic(events) => events.close_thinking(),
            Writer::Completions { .. } | Writer::AnthropicCompletion(_) => Vec::new(),
        }
    }

    fn text(&mut self, text: &str) -> Vec<Bytes> {
        match self {
            Writer::OpenAi { chunks, reasoning, .. } => {
                reasoning.text();
                vec![chunks.text(text)]
            }
            Writer::Completions { chunks, .. } => vec![chunks.text(text)],
            Writer::Responses(w) => w.text(text),
            Writer::Anthropic(events) => events.text(text),
            Writer::AnthropicCompletion(completion) => vec![completion.event(text, None)],
        }
    }

    /// The last pieces of a stream: the calls (if any), the end and the usage.
    fn end(&mut self, calls: &[OutCall], usage: &Usage, finish: &Finish) -> Vec<Bytes> {
        match self {
            Writer::OpenAi { chunks, usage: with_usage, reasoning } => {
                let mut out = Vec::new();
                if !calls.is_empty() {
                    out.extend(reasoning.before_calls().map(|held| chunks.reasoning(&held)));
                }
                out.extend(calls.iter().enumerate().map(|(i, c)| chunks.tool_call(i, c)));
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
            Writer::AnthropicCompletion(completion) => vec![completion.event("", Some(finish))],
        }
    }

    /// The text routes carry generated images as markdown. Responses also has an output item for each.
    fn images(&mut self, images: &[Image]) {
        if let Writer::Responses(w) = self {
            w.images(images);
        }
    }

    fn error(&mut self, error: &run::RunError) -> Vec<Bytes> {
        let failure = error.failure();
        match self {
            Writer::OpenAi { .. } | Writer::Completions { .. } => {
                vec![openai::error_event(error, &failure), Bytes::from_static(openai::DONE)]
            }
            Writer::Responses(w) => w.error(error, failure.code),
            Writer::Anthropic(_) | Writer::AnthropicCompletion(_) => {
                vec![anthropic::error_event(error, failure.anthropic)]
            }
        }
    }

    fn carries_safety_stops(&self) -> bool {
        matches!(self, Writer::OpenAi { .. } | Writer::Responses(_) | Writer::Anthropic(_))
    }

    fn whole_value(
        &mut self,
        text: &str,
        blocks: &[AnswerBlock],
        calls: &[OutCall],
        usage: &Usage,
        finish: &Finish,
    ) -> serde_json::Value {
        match self {
            Writer::OpenAi { chunks, .. } => {
                let finish = finish.openai();
                let mut answer =
                    openai::completion(&chunks.id, &chunks.model, chunks.created, text, calls, usage, finish);
                let reasoning = openai::reasoning_of(blocks);
                if !reasoning.is_empty() {
                    answer["choices"][0]["message"]["reasoning_content"] = reasoning.into();
                }
                answer
            }
            Writer::Completions { chunks, .. } => chunks.whole(text, usage, finish),
            Writer::Responses(w) => w.whole_blocks(text, blocks, calls, usage, finish),
            Writer::Anthropic(events) if events.show_thinking => {
                anthropic::message_blocks(&events.id, &events.model, blocks, calls, usage, finish)
            }
            Writer::Anthropic(events) => anthropic::message(&events.id, &events.model, text, calls, usage, finish),
            Writer::AnthropicCompletion(completion) => completion.body(text, Some(finish)),
        }
    }
}

/// Generated images as the text that ends an answer: markdown with a `data:` URL, one image a
/// paragraph, after a blank line when text came before. Neither chat protocol has an image in
/// an answer, and this is what chat clients show as one.
fn images_markdown(after_text: bool, images: &[Image]) -> String {
    let mut out = String::new();
    for image in images {
        if after_text || !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&image.markdown());
    }
    out
}

/// The answer to a run that failed after it started (a whole answer).
fn whole_error(protocol: Protocol, error: &run::RunError) -> Response<Body> {
    whole_error_with_stops(protocol, error, SafetyStops::new())
}

fn whole_error_with_stops(protocol: Protocol, error: &run::RunError, stops: SafetyStops) -> Response<Body> {
    let failure = error.failure();
    let message = &error.message;
    let mut detail = match protocol {
        Protocol::OpenAi(_) => openai::error_detail(message, failure.openai, failure.code, failure.param),
        Protocol::Anthropic(_) => anthropic::error_detail(message, failure.anthropic, failure.code),
    };
    error.annotate(&mut detail, false);
    let mut body = match protocol {
        Protocol::OpenAi(_) => serde_json::json!({"error": detail}),
        Protocol::Anthropic(id) => anthropic::error_envelope(detail, id.as_str()),
    };
    add_safety_stops(&mut body, stops);
    let retry = matches!(error.throttle, Some(run::Throttle::Capacity)) || run::retryable(message);
    let mut response = json_error(failure.status, body.to_string(), retry);
    if let Some(throttle) = error.throttle {
        response.headers_mut().insert(RETRY_AFTER, HeaderValue::from(throttle.retry_after()));
    }
    response
}

fn no_image(protocol: Protocol, text: &str, report: ImageReport) -> Response<Body> {
    let text = text.trim();
    match report.rollout {
        Rollout::Failed(failure) => return image_tool_error(failure),
        Rollout::Unavailable => {
            if let Some(stage) = report.stdout.moderation(text) {
                return image_policy_error(text, stage);
            }
        }
        Rollout::Available => {}
    }
    let message = if text.is_empty() { "the Codex model ended its turn without generating an image" } else { text };
    let mut response = error_response(protocol, 502, message, "server_error", "no_image_generated", None, false);
    response.extensions_mut().insert(ErrorKind("no_image_generated"));
    response
}

fn image_run_error(protocol: Protocol, error: &run::RunError, text: &str, report: ImageReport) -> Response<Body> {
    if error.throttle.is_some() {
        return whole_error(protocol, error);
    }
    let message = &error.message;
    match report.rollout {
        Rollout::Failed(failure) => image_tool_error(failure),
        Rollout::Unavailable if message == run::IMAGE_CONTENT_POLICY => {
            image_policy_error(text, report.stdout.moderation(text).unwrap_or(ModerationStage::Unknown))
        }
        _ if message == run::IMAGE_CONTENT_POLICY => whole_error(protocol, &run::CODEX_ERROR.into()),
        _ => whole_error(protocol, error),
    }
}

fn image_tool_error(failure: ImageToolFailure) -> Response<Body> {
    let (mut response, kind) = match failure {
        ImageToolFailure::Upstream { status, error } => {
            let kind = if error["code"] == "moderation_blocked" { "moderation_blocked" } else { "image_tool_failed" };
            (json_error(status, serde_json::json!({"error": error}).to_string(), status == 429), kind)
        }
        ImageToolFailure::Tool(message) => {
            let kind = "image_tool_failed";
            let body = openai::error_body(&message, "server_error", kind, None);
            (json_error(502, body, true), kind)
        }
    };
    response.extensions_mut().insert(ErrorKind(kind));
    response
}

fn image_policy_error(text: &str, stage: ModerationStage) -> Response<Body> {
    let text = text.trim();
    let mut message = run::IMAGE_CONTENT_POLICY.to_owned();
    if !text.is_empty() && text.chars().take(241).count() <= 240 {
        message.push(' ');
        message.push_str(&text.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    let code = "moderation_blocked";
    let mut body = serde_json::json!({"error": {
        "type": "invalid_request_error", "code": code, "param": null, "message": message
    }});
    let stage = match stage {
        ModerationStage::Input => Some("input"),
        ModerationStage::Output => Some("output"),
        ModerationStage::Unknown => None,
    };
    if let Some(stage) = stage {
        body["error"]["moderation_details"] = serde_json::json!({"moderation_stage": stage});
    }
    let mut response = json_error(400, body.to_string(), false);
    response.extensions_mut().insert(ErrorKind(code));
    response
}

type SafetyStops = BTreeMap<u64, SafetyStop>;

fn add_safety_stops(value: &mut serde_json::Value, stops: SafetyStops) {
    if !stops.is_empty() {
        value[SAFETY_STOPS] = serde_json::json!(stops.into_values().collect::<Vec<_>>());
    }
}

struct WholeAnswer {
    text: String,
    blocks: Vec<AnswerBlock>,
    images: Vec<Image>,
    image_report: ImageReport,
    calls: Vec<OutCall>,
    usage: Usage,
    finish: Option<Finish>,
    at: u64,
}

/// If the client goes away, hyper drops this future with `events` and the run ends.
async fn collect_whole(
    mut events: mpsc::Receiver<Event>,
    ended: &'static str,
    meter: &mut Meter,
    max_text: usize,
    safety_stops: &mut SafetyStops,
) -> Result<WholeAnswer, (run::RunError, String, ImageReport)> {
    let mut text = String::new();
    let mut blocks = Vec::new();
    let mut thinking_open = false;
    let mut images = Vec::new();
    let mut image_report = ImageReport::default();
    let (calls, usage, finish, at) = loop {
        match events.recv().await {
            Some(Event::Started(_)) => {}
            Some(Event::Thinking(t)) => {
                if !t.is_empty() {
                    match (thinking_open, blocks.last_mut()) {
                        (true, Some(AnswerBlock::Thinking(prev))) => prev.push_str(&t),
                        _ => {
                            thinking_open = true;
                            blocks.push(AnswerBlock::Thinking(t));
                        }
                    }
                }
            }
            Some(Event::ThinkingDone) => thinking_open = false,
            Some(Event::Text(t)) => {
                thinking_open = false;
                let end = t.floor_char_boundary((max_text - text.len()).min(t.len()));
                let piece = &t[..end];
                text.push_str(piece);
                if !piece.is_empty() {
                    match blocks.last_mut() {
                        Some(AnswerBlock::Text(prev)) => prev.push_str(piece),
                        _ => blocks.push(AnswerBlock::Text(piece.to_owned())),
                    }
                }
            }
            Some(Event::SafetyStop(stop)) => {
                safety_stops.insert(stop.id, *stop);
            }
            Some(Event::Images(list)) => images = list,
            Some(Event::ImageReport(report)) => image_report = report,
            Some(Event::ToolCalls(calls, usage)) => {
                let at = usage.at;
                break (calls, usage.take(), None, at);
            }
            Some(Event::Done(usage, finish)) => {
                let at = usage.at;
                break (Vec::new(), usage.take(), Some(finish), at);
            }
            Some(Event::Error(message)) => return Err((message, text, image_report)),
            None => return Err((ended.into(), text, image_report)),
        }
    };
    meter.usage(&usage);
    Ok(WholeAnswer { text, blocks, images, image_report, calls, usage, finish, at })
}

async fn whole(
    mut writer: Writer,
    events: mpsc::Receiver<Event>,
    json: bool,
    followup: bool,
    (protocol, ended): (Protocol, &'static str),
    mut meter: Meter,
) -> Response<Body> {
    let mut safety_stops = SafetyStops::new();
    let WholeAnswer { text, mut blocks, images, calls, usage, finish, at, .. } =
        match collect_whole(events, ended, &mut meter, usize::MAX, &mut safety_stops).await {
            Ok(answer) => answer,
            Err((message, ..)) => {
                meter.failed();
                if !writer.carries_safety_stops() {
                    safety_stops.clear();
                }
                return whole_error_with_stops(protocol, &message, safety_stops);
            }
        };
    let mut answer = match (json, &finish) {
        (true, None) => FenceFilter::whole(&text),
        // A parked final answer to a tool follow-up can also be retried in either format.
        (true, Some(Finish::Stop)) if followup => FenceFilter::whole(&text),
        (true, Some(Finish::Stop)) => openai::json_answer(&text),
        _ => text,
    };
    if json {
        // A client reads JSON from one item. On replayable exchanges, use the stream's
        // thinking boundary too: these writers would otherwise split that item in two.
        let mut fence = (followup && writer.thinking_ends_text()).then(FenceFilter::default);
        let mut any_text = false;
        blocks.retain(|block| match block {
            AnswerBlock::Thinking(_) => !any_text,
            AnswerBlock::Text(text) => {
                if let Some(f) = fence.as_mut().filter(|_| !any_text) {
                    any_text = !f.push(text).is_empty();
                }
                false
            }
        });
        blocks.push(AnswerBlock::Text(answer.clone()));
    }
    writer.completed_at(at);
    if finish.is_some() {
        let md = images_markdown(!answer.is_empty(), &images);
        if !md.is_empty() {
            answer.push_str(&md);
            match blocks.last_mut() {
                Some(AnswerBlock::Text(last)) => last.push_str(&md),
                _ => blocks.push(AnswerBlock::Text(md)),
            }
        }
        writer.images(&images);
    }
    let mut value = writer.whole_value(&answer, &blocks, &calls, &usage, &finish.unwrap_or(Finish::Stop));
    if writer.carries_safety_stops() {
        add_safety_stops(&mut value, safety_stops);
    }
    http::json(200, value.to_string())
}

/// Add metadata to the next existing JSON event, not a new event that a typed client
/// may have to decode. All three writers use one compact JSON object on the data line.
fn put_safety_stops(bytes: Bytes, pending: &mut SafetyStops) -> Bytes {
    if pending.is_empty() {
        return bytes;
    }
    let Ok(frame) = std::str::from_utf8(&bytes) else { return bytes };
    let Some((head, rest)) = frame.split_once("data: {") else { return bytes };
    let stops = std::mem::take(pending).into_values().collect::<Vec<_>>();
    let stops = serde_json::json!(stops);
    Bytes::from(format!("{head}data: {{\"{SAFETY_STOPS}\":{stops},{rest}"))
}

/// Streams a run's events as server-sent events. When the client goes away, the body's channel
/// closes, this task ends and drops `events`, and the run sees that and ends too. A client that
/// stops reading for `stall` is treated as gone (the run must not keep its slot for it). `json`:
/// a code fence around the answer is taken off as it streams.
async fn stream(
    mut writer: Writer,
    mut events: mpsc::Receiver<Event>,
    (heartbeat, stall): (Duration, Duration),
    json: bool,
    (protocol, ended): (Protocol, &'static str),
    mut meter: Meter,
) -> Response<Body> {
    // The CLI can announce a turn before the provider accepts it. Wait for visible
    // output, a terminal event or the first heartbeat before choosing the HTTP status.
    let mut initial_usage = None;
    let mut fence = json.then(FenceFilter::default);
    let mut safety_stops = SafetyStops::new();
    let mut first = match tokio::time::timeout(heartbeat, async {
        loop {
            match events.recv().await {
                Some(Event::Started(usage)) => initial_usage = Some(usage),
                Some(Event::ImageReport(_) | Event::ThinkingDone) => {}
                Some(Event::SafetyStop(stop)) => {
                    if writer.carries_safety_stops() {
                        safety_stops.insert(stop.id, *stop);
                    }
                }
                Some(Event::Thinking(t)) if t.is_empty() || !writer.shows_thinking() => {}
                Some(Event::Images(images)) if images.is_empty() => {}
                Some(Event::Text(t)) => {
                    let t = match fence.as_mut() {
                        Some(f) => f.push(&t),
                        None => t,
                    };
                    if !t.is_empty() {
                        break Some(Event::Text(t));
                    }
                }
                event => break event,
            }
        }
    })
    .await
    {
        Ok(Some(Event::Error(error))) if error.throttle.is_some() => {
            meter.failed();
            return whole_error_with_stops(protocol, &error, safety_stops);
        }
        other => other.ok(),
    };
    let (tx, rx) = mpsc::channel::<Bytes>(32);
    tokio::spawn(async move {
        let send = |bytes: Bytes| {
            let tx = tx.clone();
            async move { matches!(tokio::time::timeout(stall, tx.send(bytes)).await, Ok(Ok(()))) }
        };
        let mut started = initial_usage.is_some() || !writer.waits_for_start();
        if started && !send(writer.start(initial_usage.as_ref())).await {
            return;
        }
        if !started && first.is_none() && !send(Bytes::from_static(openai::HEARTBEAT)).await {
            return;
        }
        // Whether the answer has text so far (generated images follow it after a blank line).
        let mut any_text = false;
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + heartbeat, heartbeat);
        loop {
            let mut out = Vec::new();
            let prefiltered = first.is_some();
            let event = if prefiltered {
                first.take()
            } else {
                tokio::select! {
                    event = events.recv() => Some(event),
                    _ = tick.tick() => None,
                    _ = tx.closed() => return,
                }
            };
            let Some(event) = event else {
                // Before Anthropic's message_start, a comment line: no event may come first.
                let beat = if started { writer.heartbeat() } else { Bytes::from_static(openai::HEARTBEAT) };
                if !send(beat).await {
                    return;
                }
                continue;
            };
            if let Some(Event::Started(usage)) = &event {
                if !started {
                    started = true;
                    out.push(writer.start(Some(usage)));
                }
            } else if !started {
                started = true;
                out.push(writer.start(None));
            }
            let last = match event {
                Some(Event::Started(_) | Event::ImageReport(_)) => false,
                Some(Event::SafetyStop(stop)) => {
                    if writer.carries_safety_stops() {
                        safety_stops.insert(stop.id, *stop);
                    }
                    false
                }
                Some(Event::Thinking(t)) => {
                    // What the fence filter holds back stays there: the text has to be the one the
                    // session remembers (`conversation::Sent`). JSON stays in one piece too: what is
                    // thought after it began is left out.
                    if !(json && any_text && writer.thinking_ends_text()) {
                        out.extend(writer.thinking(&t));
                    }
                    false
                }
                Some(Event::ThinkingDone) => {
                    out.extend(writer.close_thinking());
                    false
                }
                Some(Event::Text(t)) => {
                    let t = match fence.as_mut() {
                        Some(f) if !prefiltered => f.push(&t),
                        _ => t,
                    };
                    if !t.is_empty() {
                        any_text = true;
                        out.extend(writer.text(&t));
                    }
                    false
                }
                Some(Event::Images(images)) => {
                    // They end the text: what the fence filter held back goes first.
                    let rest = fence.as_mut().map(FenceFilter::flush).unwrap_or_default();
                    if !rest.is_empty() {
                        any_text = true;
                        out.extend(writer.text(&rest));
                    }
                    out.extend(writer.text(&images_markdown(any_text, &images)));
                    writer.images(&images);
                    false
                }
                end => {
                    let rest = fence.as_mut().map(FenceFilter::flush).unwrap_or_default();
                    if !rest.is_empty() {
                        out.extend(writer.text(&rest));
                    }
                    out.extend(match end {
                        Some(Event::ToolCalls(calls, usage)) => {
                            writer.completed_at(usage.at);
                            let usage = usage.take();
                            meter.usage(&usage);
                            writer.end(&calls, &usage, &Finish::Stop)
                        }
                        Some(Event::Done(usage, finish)) => {
                            writer.completed_at(usage.at);
                            let usage = usage.take();
                            meter.usage(&usage);
                            writer.end(&[], &usage, &finish)
                        }
                        Some(Event::Error(message)) => {
                            meter.failed();
                            writer.error(&message)
                        }
                        _ => {
                            meter.failed();
                            writer.error(&ended.into())
                        }
                    });
                    true
                }
            };
            for bytes in out {
                if !send(put_safety_stops(bytes, &mut safety_stops)).await {
                    return;
                }
            }
            if last {
                return;
            }
        }
    });
    let mut resp = http::response(200, Some("text/event-stream; charset=utf-8"), Body::stream(rx));
    resp.headers_mut().insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp
}

/// The request bytes all bodies may hold at once, in KiB: one largest body per run and one more.
pub fn body_budget_kib(max_body: usize, max_runs: usize) -> usize {
    (max_body.div_ceil(1024)).saturating_mul(max_runs.saturating_add(1)).min(Semaphore::MAX_PERMITS)
}

/// The connections one address may have open on the client-facing listener at once: half of the
/// places there are. A connection that says nothing keeps its place for the 10 s a request's
/// head may take, so without a share one address that keeps opening them holds every place and
/// nobody else gets in. Leave eight places for other peers when a trusted proxy is busy.
fn address_share(ip: IpAddr, trusted: &[IpAddr]) -> usize {
    if auth::is_trusted(ip, trusted) {
        http::MAX_CONNECTIONS - 8
    } else if auth::canonical(ip).is_loopback() {
        http::MAX_CONNECTIONS
    } else {
        http::MAX_CONNECTIONS / 2
    }
}

/// The connections the tool endpoint takes at once. Every `tools/call` a run holds while it
/// waits for the client keeps its connection, so each run that may exist needs room for all the
/// calls it may hold, and a few more for the CLI's start (`initialize`, `tools/list`); on top,
/// some for connections that have not yet shown a run's secret. With fewer places the waiting
/// calls of some runs would keep the CLI of another from reaching the endpoint at all.
pub fn mcp_places(limits: &crate::config::Limits) -> usize {
    const START: usize = 4;
    const STRANGERS: usize = 64;
    run::held_calls(limits.max_calls).saturating_add(START).saturating_mul(limits.max_runs).saturating_add(STRANGERS)
}

/// Runs the gateway until Ctrl+C or SIGTERM.
pub async fn run(mut config: Config) -> Result<(), String> {
    let public = TcpListener::bind(SocketAddr::new(config.host, config.port))
        .await
        .map_err(|_| format!("cannot listen on {}:{}", config.host, config.port))?;
    let mcp = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), config.mcp_port))
        .await
        .map_err(|_| format!("cannot listen on 127.0.0.1:{} for the tool endpoint", config.mcp_port))?;
    let public_addr = public.local_addr().map_err(|_| "cannot read the listening address".to_string())?;
    let mcp_addr = mcp.local_addr().map_err(|_| "cannot read the tool endpoint address".to_string())?;

    // Another gateway of the same user may be running: its runs' directories are locked and are
    // left alone whatever their age. The age is for directories without a lock (an older version's).
    let stale = cli::sweep_stale((config.limits.run_timeout * 2).max(Duration::from_secs(3600)));
    if stale > 0 {
        log::line(format_args!("removed {stale} run directories left by an earlier gateway"));
    }
    // As the limit is at the start; each run sets it again from the limit as it is then.
    let mcp_timeout = cli::mcp_tool_timeout(config.limits.followup_timeout);
    let child_env = cli::child_env(&|name| std::env::var_os(name), config.credential.as_ref(), mcp_timeout);
    let codex_env = crate::codex::child_env(&|name| std::env::var_os(name));
    let agy_env = crate::agy::child_env(&|name| std::env::var_os(name));
    let (stop_tx, stop_rx) = watch::channel(false);
    let keys = KeyStore::new(config.keys.clone(), config.keys_path.clone())?;
    // The state directory is this gateway's alone: private (on Unix: its owner's, mode 700), and
    // held by one gateway at a time, so that two cannot take each other's admin channel or write
    // over each other's usage file. The lock goes when the process ends, however it ends.
    let dir_note = crate::keys::private_dir(&config.state_dir)?;
    let _instance = crate::keys::lock_file(&config.state_dir.join("gateway.lock"), None)
        .map_err(|_| "cannot make the lock file in the state directory (see --state-dir)".to_string())?
        .ok_or("another gateway is running with this state directory; give each gateway its own --state-dir")?;
    if let Some(note) = dir_note {
        log::line(format_args!("{note}"));
    }
    #[cfg(windows)]
    if !crate::admin::inside_profile(&config.state_dir, &|name| std::env::var_os(name)) {
        log::line(format_args!(
            "WARNING: the state directory is outside your user profile, so other users of this machine may be \
             able to read it. The admin file is restricted to your account when it is written; the usage file is \
             not. Prefer a --state-dir under your own profile"
        ));
    }
    // On Unix a key file or keys file that others can read is refused when it is read. Windows
    // has no mode to look at: the keys file, the gateway's own, is given to this account alone
    // here (as each time it is written), and of a key file outside the profile, which is the
    // user's own file, the gateway only says what it cannot know.
    #[cfg(windows)]
    {
        let env = |name: &str| std::env::var_os(name);
        if config.key_file.as_deref().is_some_and(|file| !crate::admin::inside_profile(file, &env)) {
            log::line(format_args!(
                "WARNING: the key file is outside your user profile, so other users of this machine may be able to \
                 read the key in it. Keep it under your own profile, or give it to your account alone (icacls <file> \
                 /inheritance:r /grant:r <your account>:F)"
            ));
        }
        if let Some(file) = config.keys_path.clone().filter(|file| file.is_file()) {
            let outside = !crate::admin::inside_profile(&file, &env);
            let restrict = tokio::task::spawn_blocking(move || crate::keys::restrict_to_me(&file, false));
            let restricted = matches!(tokio::time::timeout(Duration::from_secs(15), restrict).await, Ok(Ok(true)));
            if !restricted && outside {
                log::line(format_args!(
                    "WARNING: the keys file is outside your user profile and could not be restricted to your account \
                     (icacls), so other users of this machine may be able to read or change it. Prefer a --keys file \
                     under your own profile"
                ));
            }
        }
    }
    let explicit = config.models.clone();
    let policy = crate::discovery::restore(&mut config)?;
    let mut unconfirmed = Default::default();
    if config.claude_catalog || policy.is_some() {
        use crate::claude_catalog::{load, save_windows, Round};
        // Only the windows nobody knows yet hold up the start; the others are checked beside it.
        unconfirmed = load(&mut config, &child_env, policy.is_none(), Round::Start).await;
        save_windows(&config);
    }
    crate::codex::load_limits(&mut config, &codex_env).await;
    let limits = &config.limits;
    let usage_path = config.state_dir.join("usage.json");
    let (history, note) = History::load(&usage_path);
    if let Some(note) = note {
        log::line(format_args!("{note}"));
    }
    let lockout = Lockout::new(limits.auth_failures, limits.lockout);
    // The public-access switch as it was left; a file that cannot be read leaves it off.
    let (switch, public_broken) = crate::public::Switch::open(&config.state_dir);
    if public_broken {
        log::line(format_args!(
            "WARNING: the public-access file in the state directory cannot be read; public access is OFF until it \
             is switched on again (model-gateway public on)"
        ));
    }
    let parts = Parts {
        public_addr,
        mcp_port: mcp_addr.port(),
        lockout,
        child_env,
        codex_env,
        agy_env,
        shutdown: stop_rx.clone(),
        keys,
        history,
        public: switch,
    };
    let state = Arc::new(State::new(config, parts));
    state.thinking_display.begin(&state.config.claude, &state.child_env);
    crate::discovery::start(&state, policy, explicit, unconfirmed);

    let key_note = match (state.config.keys.len(), state.keys.path().is_some()) {
        (0, false) => "no key (loopback only)".to_string(),
        (0, true) => "named keys".to_string(),
        (1, false) => "key required".to_string(),
        (n, false) => format!("key required, {n} keys"),
        (n, true) => format!("key required, {n} unnamed keys and named keys"),
    };
    // The admin channel first: whoever waits for the "listening" line (a script, a test) can
    // ask for the status as soon as it has read it.
    match crate::admin::listen(&state).await {
        Ok((where_, admin)) => {
            log::line(format_args!("admin channel at {where_}"));
            tokio::spawn(admin);
        }
        Err(message) => log::line(format_args!("no admin channel: {message}")),
    }
    log::line(format_args!("tool endpoint on {mcp_addr} (loopback only)"));
    if state.config.trusted_proxies.is_empty() {
        if !state.public.is_on() {
            log::line(format_args!("public access is switched off, but {}", crate::public::NOT_CONFIGURED));
        }
    } else {
        let now = if state.public.is_on() { "ON" } else { "OFF: requests through the trusted proxy are refused" };
        log::line(format_args!("public access (requests through a trusted proxy) is {now}"));
    }
    log::line(format_args!(
        "model-gateway {} listening on http://{public_addr}/v1 ({key_note})",
        env!("CARGO_PKG_VERSION")
    ));
    tokio::spawn(housekeeping(state.clone(), usage_path.clone(), stop_rx.clone()));
    let (stop_agy, agy_done) = tokio::sync::oneshot::channel();
    let mut agy_cleanup = tokio::spawn(run::agy_session::maintenance(state.clone(), agy_done));

    let s = state.clone();
    let api = tokio::spawn(http::serve(
        public,
        stop_rx.clone(),
        {
            let trusted = state.config.trusted_proxies.clone();
            move |ip| (http::MAX_CONNECTIONS, address_share(ip, &trusted))
        },
        move |peer, req| handle(s.clone(), peer, req),
    ));
    let s = state.clone();
    // The limits as they are now, and never fewer places than there were: a run keeps the limits
    // it started with, so the calls it holds are not counted by a limit that was lowered since.
    let (limits_of, most) = (state.clone(), std::sync::atomic::AtomicUsize::new(0));
    // Every peer of the tool endpoint is this machine: there is no share of one address.
    let mcp_room = move |_| {
        let now = mcp_places(&limits_of.limits());
        let all = most.fetch_max(now, std::sync::atomic::Ordering::Relaxed).max(now);
        (all, all)
    };
    let tools =
        tokio::spawn(http::serve(mcp, stop_rx, mcp_room, move |peer, req| crate::mcp::handle(s.clone(), peer, req)));

    wait_for_signal().await;
    log::line(format_args!("shutting down"));
    let _ = stop_tx.send(true);
    // Every run holds a slot until its process is gone; taking them all means all are gone. All
    // is `max-runs` as it is now: slots of a higher number it once was are not given back when
    // their runs end (see `State::resize_slots`), so waiting for those would wait out the time.
    let all = u32::try_from(state.limits().max_runs).unwrap_or(u32::MAX);
    let _ = tokio::time::timeout(Duration::from_secs(15), state.slots.acquire_many(all)).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        let _ = api.await;
        let _ = tools.await;
    })
    .await;
    state.registry.expire_saved(true).await;
    let _ = stop_agy.send(());
    if tokio::time::timeout(Duration::from_secs(10), &mut agy_cleanup).await.is_err() {
        agy_cleanup.abort();
        log::line(format_args!("Antigravity cleanup timed out at shutdown; some gateway conversations may remain"));
    }
    save_usage(&state, &usage_path);
    crate::admin::remove(&state.config.state_dir);
    log::line(format_args!("stopped"));
    Ok(())
}

/// Writes the usage history (atomically, mode 600).
fn save_usage(state: &State, path: &std::path::Path) {
    let history = state.history.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if history.save(path).is_err() {
        log::line(format_args!("the usage file cannot be written"));
    }
}

/// Every few seconds: reads the keys file again when it changed; every minute: writes the usage.
async fn housekeeping(state: Arc<State>, usage_path: std::path::PathBuf, mut stop: watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(crate::keys::RELOAD_EVERY);
    let mut last_save = Instant::now();
    let mut reported = false;
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = stop.changed() => return,
        }
        state.registry.expire_saved(false).await;
        match state.reload_keys(false) {
            Ok(true) => {
                reported = false;
                log::line(format_args!("the keys file was read again"));
            }
            Ok(false) => {}
            Err(message) if !reported => {
                reported = true;
                log::line(format_args!("{message}; the keys stay as they were"));
            }
            Err(_) => {}
        }
        if last_save.elapsed() >= Duration::from_secs(60) {
            last_save = Instant::now();
            let state = state.clone();
            let path = usage_path.clone();
            let _ = tokio::task::spawn_blocking(move || save_usage(&state, &path)).await;
        }
    }
}

pub(crate) async fn wait_for_signal() {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_image_run_interrupted_by_shutdown_uses_the_shared_503() {
        let protocol = Protocol::OpenAi(RequestId::new(false));
        let response = image_run_error(
            protocol,
            &run::SHUTTING_DOWN.into(),
            "The safety filter blocked the image.",
            Default::default(),
        );
        assert_eq!(response.status(), 503);
        assert_eq!(response.headers()["x-should-retry"], "true");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"]["code"], "server_error");
        assert_eq!(error["error"]["message"], run::SHUTTING_DOWN);
    }

    #[test]
    fn a_body_has_a_time_that_grows_with_its_size_and_a_key_a_share_of_the_budget() {
        assert_eq!(body_time(0), Duration::from_secs(30));
        assert_eq!(body_time(1 << 20), Duration::from_secs(30 + 32));
        assert_eq!(body_time(24 << 20), Duration::from_secs(30 + 768));
        assert_eq!(body_time(64 << 20), Duration::from_secs(30 + 2048));
        // A named key: a body for each run it may have and one more, and never every body.
        let limits = crate::config::Limits::default();
        let per_body = limits.max_body.div_ceil(1024);
        let mut key = Identity { id: Some("abc".into()), ..Identity::anonymous("phone") };
        assert_eq!(key_share_kib(&key, &limits), 5 * per_body, "half of 8 runs, and one more");
        key.max_runs = Some(1);
        assert_eq!(key_share_kib(&key, &limits), 2 * per_body);
        key.max_runs = Some(100);
        assert_eq!(key_share_kib(&key, &limits), 8 * per_body, "of the 9 there are");
        // What a key holds is counted and given back.
        let state = crate::state::tests::state();
        let first = KeyShare::take(&state, "abc", 600, 1000).expect("room");
        assert!(KeyShare::take(&state, "abc", 401, 1000).is_none());
        let second = KeyShare::take(&state, "abc", 400, 1000).expect("room");
        assert!(KeyShare::take(&state, "abc", 1, 1000).is_none());
        assert!(KeyShare::take(&state, "other", 1000, 1000).is_some(), "another key has its own (dropped at once)");
        drop(first);
        assert!(KeyShare::take(&state, "abc", 600, 1000).is_some());
        drop(second);
        assert!(state.body_shares.lock().unwrap().is_empty());
    }

    #[test]
    fn an_address_has_a_share_of_the_connections_unless_it_carries_everyones() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let trusted = [ip("172.21.0.2")];
        for one in ["192.168.1.20", "203.0.113.9", "2001:db8::1", "172.21.0.3"] {
            assert_eq!(address_share(ip(one), &trusted), 32, "{one}");
        }
        for proxy in ["172.21.0.2", "::ffff:172.21.0.2"] {
            assert_eq!(address_share(ip(proxy), &trusted), 56);
        }
        assert_eq!(address_share(ip("::1"), &[ip("::1")]), 56);
        for all in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert_eq!(address_share(ip(all), &trusted), 64, "{all}");
        }
    }

    #[test]
    fn the_tool_endpoint_has_room_for_every_run() {
        let mut limits = crate::state::tests::config().limits;
        // 8 runs that each hold up to 128 calls (twice the 64 of a turn) and start up, and strangers.
        assert_eq!((limits.max_runs, limits.max_calls), (8, 64));
        assert_eq!(mcp_places(&limits), 8 * (128 + 4) + 64);
        limits.max_calls = 8;
        assert_eq!(mcp_places(&limits), 8 * (32 + 4) + 64, "a run may always hold 32");
        limits.max_runs = 1024;
        limits.max_calls = 64;
        assert_eq!(mcp_places(&limits), 1024 * 132 + 64);
        limits.max_runs = usize::MAX;
        assert_eq!(mcp_places(&limits), usize::MAX, "no overflow");
    }
}
