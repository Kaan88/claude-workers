//! The web panel's HTTP side: the checks every request passes, the static files, and the JSON
//! API on the panel's core.
//!
//! Reads are `GET /api/...`; changes are `POST /api/...` with a JSON body. An error is
//! `{"error": {"kind": ..., "message": ...}}`; a change that needs to be confirmed answers 409
//! with kind `confirm`, the question as its message, its `warnings` and the `plan`'s token, and
//! is done when it is sent again with `"plan": <token>`, if what it would do is still what was
//! asked (otherwise it answers 409 again, with the new question and token).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::header::{HeaderValue, CONTENT_LENGTH, CONTENT_TYPE, HOST, ORIGIN, SET_COOKIE};
use hyper::{Method, Request, Response};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{auth, Web};
use crate::http::Body;
use crate::panel::{Error, ErrorKind, Gateway, KeyEdit, List, NewKey};

/// The largest request body taken.
pub const MAX_BODY: usize = 16 * 1024;
/// The header every change must carry (a page of another site cannot add it without the panel's
/// leave, which it never gives).
pub const REQUEST_HEADER: &str = "x-panel-request";
/// The header of the page's own polls: they do not keep a session alive.
pub const POLL_HEADER: &str = "x-panel-poll";
/// Headers that Cloudflare adds to what comes through it. A request with any of them came through
/// the tunnel, or pretends to, and is refused.
const CLOUDFLARE_HEADERS: [&str; 7] = [
    "cf-connecting-ip",
    "cf-ray",
    "cf-visitor",
    "cf-ipcountry",
    "cf-warp-tag-id",
    "cf-access-jwt-assertion",
    "cf-worker",
];

const INDEX: &str = include_str!("assets/index.html");
const SCRIPT: &str = include_str!("assets/app.js");
const STYLE: &str = include_str!("assets/app.css");
const ICON: &str = include_str!("assets/icon.svg");

/// The content security policy: the panel's own files only, no inline script or style, no frames.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; \
     form-action 'self'; frame-ancestors 'none'; base-uri 'none'";

fn reply(status: u16, content_type: &'static str, body: impl Into<Bytes>) -> Response<Body> {
    crate::http::response(status, Some(content_type), Body::full(body))
}

fn json_reply(status: u16, v: &impl serde::Serialize) -> Response<Body> {
    let body = serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec());
    reply(status, "application/json", body)
}

fn refuse(status: u16, kind: &str, message: &str) -> Response<Body> {
    json_reply(status, &json!({"error": {"kind": kind, "message": message}}))
}

fn error_reply(e: &Error) -> Response<Body> {
    let status = match e.kind {
        ErrorKind::Confirm => 409,
        ErrorKind::Invalid => 400,
        ErrorKind::NotSetUp => 422,
        ErrorKind::NotRunning => 503,
        ErrorKind::Unreachable | ErrorKind::Failed => 502,
    };
    json_reply(status, &json!({"error": e}))
}

/// The headers every answer has.
fn secure(mut resp: Response<Body>) -> Response<Body> {
    let h = resp.headers_mut();
    let set = |h: &mut hyper::HeaderMap, name: &'static str, value: &'static str| {
        h.insert(name, HeaderValue::from_static(value));
    };
    set(h, "content-security-policy", CSP);
    set(h, "x-frame-options", "DENY");
    set(h, "x-content-type-options", "nosniff");
    set(h, "referrer-policy", "no-referrer");
    set(h, "cross-origin-opener-policy", "same-origin");
    set(h, "cross-origin-resource-policy", "same-origin");
    set(h, "permissions-policy", "camera=(), microphone=(), geolocation=()");
    set(h, "cache-control", "no-store");
    resp
}

/// Whether the request's `Host` is one the panel answers.
fn host_is_ours(web: &Web, host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    if web.hosts.contains(&host) {
        return true;
    }
    // Listening on every address: any address of this machine, written as an address.
    web.any_address && {
        let (name, port) = match host.rsplit_once(':') {
            Some((name, port)) => (name.trim_start_matches('[').trim_end_matches(']'), port),
            None => return false,
        };
        port == web.port.to_string() && name.parse::<std::net::IpAddr>().is_ok()
    }
}

/// Handles one request.
pub async fn handle(web: Arc<Web>, peer: SocketAddr, req: Request<Incoming>) -> Response<Body> {
    let started = Instant::now();
    let method = crate::http::method_name(req.method());
    let path = req.uri().path().to_string();
    let resp = secure(route(&web, peer, req).await);
    // Failures are logged; reads that went well are not (the page polls).
    let status = resp.status().as_u16();
    if status >= 400 && status != 409 {
        crate::log::line(format_args!(
            "web: {method} {} {status} from {} ({} ms)",
            crate::cloudflare::clean(&path, 80),
            peer.ip(),
            started.elapsed().as_millis()
        ));
    }
    resp
}

async fn route(web: &Arc<Web>, peer: SocketAddr, req: Request<Incoming>) -> Response<Body> {
    let headers = req.headers();
    if CLOUDFLARE_HEADERS.iter().any(|h| headers.contains_key(*h))
        || headers
            .get_all("cdn-loop")
            .iter()
            .any(|v| v.to_str().is_ok_and(|v| v.to_ascii_lowercase().contains("cloudflare")))
    {
        return reply(403, "text/plain; charset=utf-8", "the panel is never to be reached through Cloudflare\n");
    }
    // One Host, and a request target that names no other.
    let mut hosts = headers.get_all(HOST).iter();
    let (Some(host), None) = (hosts.next(), hosts.next()) else {
        return reply(400, "text/plain; charset=utf-8", "a request names exactly one Host\n");
    };
    let host = host.to_str().unwrap_or("").to_string();
    if req.uri().authority().is_some_and(|a| !a.as_str().eq_ignore_ascii_case(&host)) {
        return reply(400, "text/plain; charset=utf-8", "the request's target names another host than its Host\n");
    }
    if !host_is_ours(web, &host) {
        return reply(
            421,
            "text/plain; charset=utf-8",
            "this panel answers only at the address it listens on (see --allow-host)\n",
        );
    }
    let path = req.uri().path().to_string();
    let get = matches!(*req.method(), Method::GET | Method::HEAD);
    if !path.starts_with("/api/") {
        if !get {
            return reply(405, "text/plain; charset=utf-8", "only GET here\n");
        }
        return match path.as_str() {
            "/" | "/index.html" => reply(200, "text/html; charset=utf-8", INDEX),
            "/app.js" => reply(200, "text/javascript; charset=utf-8", SCRIPT),
            "/app.css" => reply(200, "text/css; charset=utf-8", STYLE),
            "/icon.svg" => reply(200, "image/svg+xml", ICON),
            _ => reply(404, "text/plain; charset=utf-8", "not found\n"),
        };
    }
    let post = *req.method() == Method::POST;
    if !get && !post {
        return refuse(405, "invalid", "the API takes GET and POST");
    }
    // The page's own polls do not keep the session alive; what the operator does does.
    let touch = post || req.headers().get(POLL_HEADER).and_then(|v| v.to_str().ok()) != Some("1");
    let session = auth::session_cookie(req.headers()).filter(|id| web.sessions.check(id, peer.ip(), touch));
    if post {
        // A change: the panel's own page, and nothing else, can send it.
        if req.headers().get(REQUEST_HEADER).and_then(|v| v.to_str().ok()) != Some("1") {
            return refuse(403, "refused", "a change needs the header x-panel-request: 1");
        }
        let origin = req.headers().get(ORIGIN).and_then(|v| v.to_str().ok()).unwrap_or("");
        if !origin.eq_ignore_ascii_case(&format!("http://{host}")) {
            return refuse(403, "refused", "a change must come from the panel's own page (its Origin)");
        }
        if let Some(site) = req.headers().get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
            if site != "same-origin" {
                return refuse(403, "refused", "a change must come from the panel's own page");
            }
        }
        let json = req
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|t| t.starts_with("application/json"));
        if !json {
            return refuse(415, "invalid", "a change is sent as application/json");
        }
    }
    let query = req.uri().query().unwrap_or("").to_string();
    let body = if post {
        match read_body(req).await {
            Ok(body) => body,
            Err((status, message)) => return refuse(status, "invalid", message),
        }
    } else {
        Value::Null
    };
    match (post, path.as_str()) {
        (false, "/api/session") => json_reply(200, &json!({"logged_in": session.is_some()})),
        (true, "/api/login") => login(web, peer, &body).await,
        (true, "/api/logout") => {
            if let Some(id) = &session {
                web.sessions.end(id);
                crate::log::line(format_args!("web: logged out from {}", peer.ip()));
            }
            let mut resp = json_reply(200, &json!({"logged_in": false}));
            if let Ok(v) = HeaderValue::from_str(&auth::clear_cookie()) {
                resp.headers_mut().insert(SET_COOKIE, v);
            }
            resp
        }
        _ if session.is_none() => refuse(401, "login", "log in first"),
        (true, "/api/password") => change_password(web, peer, session.as_deref().unwrap_or(""), &body).await,
        (false, _) => read(web, &path, &query).await,
        (true, _) => change(web, peer, &path, body).await,
    }
}

/// The JSON body of a change, at most [`MAX_BODY`] bytes.
async fn read_body(req: Request<Incoming>) -> Result<Value, (u16, &'static str)> {
    let too_large = || (413, "the request is too large");
    let declared = req.headers().get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > MAX_BODY as u64) {
        return Err(too_large());
    }
    let limited = http_body_util::Limited::new(req.into_body(), MAX_BODY);
    let bytes = match tokio::time::timeout(std::time::Duration::from_secs(10), limited.collect()).await {
        Ok(Ok(collected)) => collected.to_bytes(),
        Ok(Err(_)) => return Err(too_large()),
        Err(_) => return Err((408, "the request took too long")),
    };
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&bytes).map_err(|_| (400, "the body is not JSON"))
}

/// A blocking call of the core, on a thread of its own.
async fn core<T: serde::Serialize + Send + 'static>(
    web: &Arc<Web>,
    call: impl FnOnce(&Gateway) -> Result<T, Error> + Send + 'static,
) -> Response<Body> {
    let gateway = web.gateway.clone();
    match tokio::task::spawn_blocking(move || call(&gateway)).await {
        Ok(Ok(v)) => json_reply(200, &v),
        Ok(Err(e)) => error_reply(&e),
        Err(_) => refuse(500, "failed", "the panel failed to do it"),
    }
}

fn query_number(query: &str, name: &str) -> Option<u64> {
    query.split('&').find_map(|pair| pair.strip_prefix(name)?.strip_prefix('=')?.parse().ok())
}

async fn read(web: &Arc<Web>, path: &str, query: &str) -> Response<Body> {
    match path {
        "/api/location" => core(web, |g| Ok(g.location())).await,
        "/api/status" => core(web, |g| Ok(g.status())).await,
        "/api/keys" => core(web, |g| g.keys()).await,
        "/api/usage" => {
            let days = query_number(query, "days").unwrap_or(14);
            core(web, move |g| g.usage(days)).await
        }
        "/api/recent" => core(web, |g| g.recent()).await,
        "/api/log" => {
            let after = query_number(query, "after").unwrap_or(0);
            core(web, move |g| g.log(after)).await
        }
        "/api/firewall" => core(web, |g| g.firewall()).await,
        "/api/access" => core(web, |g| g.access()).await,
        "/api/limits" => core(web, |g| g.limits()).await,
        _ => refuse(404, "invalid", "no such call"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    password: String,
}

async fn login(web: &Arc<Web>, peer: SocketAddr, body: &Value) -> Response<Body> {
    let ip = peer.ip();
    let Ok(Login { password }) = serde_json::from_value::<Login>(body.clone()) else {
        return refuse(400, "invalid", "send {\"password\": \"...\"}");
    };
    // Counted before the password is hashed, so attempts at the same moment cannot pass the limit.
    if let Err(refused) = web.guesses.reserve(ip) {
        return refuse(429, "locked", &refused.message());
    }
    let right = match verify(web, password).await {
        Ok(right) => right,
        Err(e) => {
            web.guesses.finish(ip, false);
            return refuse(500, "failed", &e);
        }
    };
    if !right {
        let locked = web.guesses.finish(ip, false);
        crate::log::line(format_args!(
            "web: wrong password from {ip}{}",
            if locked { format!("; locked out for {} s", auth::LOCKOUT.as_secs()) } else { String::new() }
        ));
        return refuse(401, "login", "wrong password");
    }
    web.guesses.finish(ip, true);
    let id = match web.sessions.start(ip) {
        Ok(id) => id,
        Err(e) => return refuse(500, "failed", &e),
    };
    crate::log::line(format_args!("web: logged in from {ip}"));
    let mut resp = json_reply(200, &json!({"logged_in": true}));
    if let Ok(v) = HeaderValue::from_str(&auth::set_cookie(&id, web.session_most)) {
        resp.headers_mut().insert(SET_COOKIE, v);
    }
    resp
}

/// Checks a password against the file, as it is now, on a thread of its own and two at most at once.
async fn verify(web: &Arc<Web>, password: String) -> Result<bool, String> {
    let _permit = web.hashing.acquire().await.map_err(|_| "the panel is stopping".to_string())?;
    let path = web.password.clone();
    tokio::task::spawn_blocking(move || -> Result<bool, String> {
        let stored = auth::Password::load(&path)?.ok_or("no password is set (model-gateway web password)")?;
        Ok(stored.verify(&password))
    })
    .await
    .map_err(|_| "the password could not be checked".to_string())?
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPassword {
    current: String,
    new: String,
}

async fn change_password(web: &Arc<Web>, peer: SocketAddr, session: &str, body: &Value) -> Response<Body> {
    let ip = peer.ip();
    let Ok(NewPassword { current, new }) = serde_json::from_value::<NewPassword>(body.clone()) else {
        return refuse(400, "invalid", "send {\"current\": \"...\", \"new\": \"...\"}");
    };
    if let Err(e) = auth::check_new(&new) {
        return refuse(400, "invalid", &e);
    }
    if let Err(refused) = web.guesses.reserve(ip) {
        return refuse(429, "locked", &refused.message());
    }
    match verify(web, current).await {
        Ok(true) => {
            web.guesses.finish(ip, true);
        }
        Ok(false) => {
            web.guesses.finish(ip, false);
            return refuse(400, "invalid", "the current password is wrong");
        }
        Err(e) => {
            web.guesses.finish(ip, false);
            return refuse(500, "failed", &e);
        }
    }
    let path = web.password.clone();
    let saved = tokio::task::spawn_blocking(move || auth::Password::new(&new).and_then(|p| p.save(&path))).await;
    match saved {
        Ok(Ok(())) => {
            web.sessions.end_others(session);
            crate::log::line(format_args!("web: the password was changed from {ip}; the other sessions were ended"));
            json_reply(200, &json!({"note": "The password is changed. Every other session was logged out."}))
        }
        Ok(Err(e)) => refuse(500, "failed", &e),
        Err(_) => refuse(500, "failed", "the password could not be changed"),
    }
}

/// The fields of a change, as the page sends them.
#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Change {
    /// Taken for what older pages send, and never enough: a change is done only with the plan's
    /// token from the question (`plan`).
    #[allow(dead_code)]
    confirm: bool,
    plan: Option<String>,
    name: String,
    id: Option<String>,
    on: Option<bool>,
    cancel_public: bool,
    expires_days: Option<u64>,
    list: String,
    address: String,
    add: bool,
    overwrite: bool,
    app: Option<String>,
    policies: Vec<String>,
    value: String,
    save: bool,
}

async fn change(web: &Arc<Web>, peer: SocketAddr, path: &str, body: Value) -> Response<Body> {
    let ip = peer.ip();
    if path == "/api/keys" {
        let Ok(new) = serde_json::from_value::<NewKey>(body) else {
            return refuse(
                400,
                "invalid",
                "a new key takes label, expires_days, max_runs, models, routes and claude_mode",
            );
        };
        let label = new.label.clone();
        let resp = core(web, move |g| g.create_key(&new)).await;
        if resp.status() == 200 {
            crate::log::line(format_args!("web: a key was made ({}) from {ip}", crate::cloudflare::clean(&label, 64)));
        }
        return resp;
    }
    if path == "/api/keys/update" {
        // The edit and the plan's token; nothing else.
        let mut body = body;
        let plan = body.as_object_mut().and_then(|m| m.remove("plan")).and_then(|p| p.as_str().map(str::to_string));
        let Ok(edit) = serde_json::from_value::<KeyEdit>(body) else {
            return refuse(
                400,
                "invalid",
                "a key's limits take name, max_runs, models, routes, claude_mode, expires_days and never_expires",
            );
        };
        let name = crate::cloudflare::clean(&edit.name, 64);
        let resp = core(web, move |g| g.update_key_planned(&edit, plan.as_deref())).await;
        if resp.status() == 200 {
            crate::log::line(format_args!("web: the key {name}'s limits were changed, from {ip}"));
        }
        return resp;
    }
    let Ok(c) = serde_json::from_value::<Change>(body) else {
        return refuse(400, "invalid", "the request holds a field the call does not take");
    };
    let what = match path {
        "/api/keys/revoke" => format!("the key {} was revoked", crate::cloudflare::clean(&c.name, 64)),
        "/api/keys/rotate" => format!("the key {} was rotated", crate::cloudflare::clean(&c.name, 64)),
        "/api/keys/prune" => "the revoked keys were pruned".to_string(),
        "/api/public" => format!("public access was switched {}", if c.on == Some(true) { "on" } else { "off" }),
        "/api/runs/cancel" => "a run was cancelled".to_string(),
        "/api/runs/end" => "waiting or idle runs were ended".to_string(),
        "/api/drain" => format!("draining was switched {}", if c.on == Some(true) { "on" } else { "off" }),
        "/api/firewall" => format!(
            "{} {} the {} list at Cloudflare",
            crate::cloudflare::clean(&c.address, 64),
            if c.add { "was added to" } else { "was taken out of" },
            crate::cloudflare::clean(&c.list, 10)
        ),
        "/api/access" => "the Access application's policies were changed".to_string(),
        "/api/limits" => format!(
            "{} was set to {}{}",
            crate::cloudflare::clean(&c.name, 32),
            crate::cloudflare::clean(&c.value, 32),
            if c.save { " and saved" } else { "" }
        ),
        "/api/limits/save" => "the live limits were saved to the gateway's config file".to_string(),
        _ => return refuse(404, "invalid", "no such call"),
    };
    let resp = match path {
        "/api/keys/revoke" => core(web, move |g| g.revoke_key_planned(&c.name, c.plan.as_deref())).await,
        "/api/keys/rotate" => {
            core(web, move |g| g.rotate_key_planned(&c.name, c.expires_days, c.plan.as_deref())).await
        }
        "/api/keys/prune" => core(web, move |g| g.prune_keys_planned(c.plan.as_deref())).await,
        "/api/public" => match c.on {
            Some(on) => core(web, move |g| g.set_public_planned(on, c.cancel_public, c.plan.as_deref())).await,
            None => refuse(400, "invalid", "say on: true or false"),
        },
        "/api/runs/cancel" => match c.id {
            Some(id) => {
                core(web, move |g| g.cancel_run_planned(&id, c.plan.as_deref()).map(|()| json!({"cancelled": id})))
                    .await
            }
            None => refuse(400, "invalid", "name the run: id"),
        },
        "/api/runs/end" => {
            core(web, move |g| g.end_waiting_planned(c.id.as_deref(), c.plan.as_deref()).map(|n| json!({"ended": n})))
                .await
        }
        "/api/drain" => match c.on {
            Some(on) => {
                core(web, move |g| g.drain_planned(on, c.plan.as_deref()).map(|d| json!({"draining": d}))).await
            }
            None => refuse(400, "invalid", "say on: true or false"),
        },
        "/api/firewall" => {
            let list = match c.list.as_str() {
                "block" => List::Block,
                "allow" => List::Allow,
                _ => return refuse(400, "invalid", "list is block or allow"),
            };
            core(web, move |g| g.change_list_planned(list, &c.address, c.add, c.overwrite, c.plan.as_deref())).await
        }
        "/api/limits" => core(web, move |g| g.set_limit_planned(&c.name, &c.value, c.save, c.plan.as_deref())).await,
        "/api/limits/save" => core(web, move |g| g.save_limits_planned(c.plan.as_deref())).await,
        _ => core(web, move |g| g.set_access_policies_planned(c.app.as_deref(), &c.policies, c.plan.as_deref())).await,
    };
    if resp.status() == 200 {
        crate::log::line(format_args!("web: {what}, from {ip}"));
    }
    resp
}
