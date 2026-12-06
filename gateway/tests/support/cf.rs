//! A Cloudflare zone of the tests' own making: the few calls of the Rulesets API and of the
//! Access API that the gateway uses, answered as Cloudflare answers them, in memory. Nothing
//! here talks to Cloudflare.
//!
//! It is used two ways: straight through the gateway's `Transport` trait, and behind a tiny
//! HTTP server on 127.0.0.1 for the tests that run the real `curl`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use model_gateway::cloudflare::{Response, Settings, Transport};
use serde_json::{json, Value};

pub const ZONE: &str = "0123456789abcdef0123456789abcdef";
pub const TOKEN: &str = "test-token-AbCdEf0123456789_not-real-0000";
pub const HOST: &str = "gateway.example.org";
pub const RULESET: &str = "aaaabbbbccccddddeeeeffff00001111";
pub const ACCOUNT: &str = "fedcba9876543210fedcba9876543210";
/// The gateway's Access application, and the account's reusable policies.
pub const APP: &str = "73ded50f-519a-43d8-bc7f-7e5c963a8389";
pub const IPS: &str = "1b2c3d4e-0000-4000-8000-00000000a001";
pub const EVERYONE: &str = "1b2c3d4e-0000-4000-8000-00000000a002";
pub const DENY: &str = "1b2c3d4e-0000-4000-8000-00000000a003";
pub const OTHER_APP: &str = "99999999-519a-43d8-bc7f-000000000001";

/// What the token may do, or what the zone does to every request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The token may read and change the rules.
    Full,
    /// The token may read but not change them: every write is a 403.
    ReadOnly,
    /// The token may not even read them: everything is a 403.
    Forbidden,
    /// Every request is a 429.
    RateLimited,
}

pub struct FakeZone {
    /// The entrypoint ruleset; none: the zone has none yet (404).
    pub ruleset: Mutex<Option<Value>>,
    pub mode: Mutex<Mode>,
    /// Every request it got: "METHOD path".
    pub seen: Mutex<Vec<String>>,
    next_id: Mutex<u32>,
    /// The account's Access applications and reusable policies, as the API gives them.
    pub apps: Mutex<Vec<Value>>,
    pub policies: Mutex<Vec<Value>>,
    /// What the token may do in Access (`Full`, `ReadOnly`, `Forbidden`).
    pub access_mode: Mutex<Mode>,
    /// The bodies of the PUTs of applications.
    pub puts: Mutex<Vec<Value>>,
}

/// The account's reusable policies: `ips` (bypass for some addresses), `everyone` (bypass for
/// all) and `nobody` (deny).
pub fn reusable_policies() -> Vec<Value> {
    vec![
        json!({"id": IPS, "name": "ips", "decision": "bypass", "reusable": true, "app_count": 1,
            "include": [{"ip": {"ip": "203.0.113.9/32"}}, {"ip": {"ip": "198.51.100.0/24"}}],
            "exclude": [], "require": [], "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-11-30T03:00:00Z"}),
        json!({"id": EVERYONE, "name": "everyone", "decision": "bypass", "reusable": true, "app_count": 0,
            "include": [{"everyone": {}}], "exclude": [], "require": []}),
        json!({"id": DENY, "name": "nobody", "decision": "deny", "reusable": true, "app_count": 0,
            "include": [{"everyone": {}}], "exclude": [], "require": []}),
    ]
}

/// A policy of the account as an application lists it: the whole policy and its precedence.
fn in_app(policy: &Value, precedence: u64) -> Value {
    let mut p = policy.clone();
    p["precedence"] = json!(precedence);
    p.as_object_mut().unwrap().remove("app_count");
    p
}

/// The gateway's application as it is at Cloudflare: for the API's paths of the hostname, with
/// the policy `ips`.
pub fn gateway_app() -> Value {
    json!({"id": APP, "uid": APP, "aud": "0123abcd0123abcd0123abcd0123abcd0123abcd0123abcd0123abcd0123abcd",
        "name": "kweb-bridge api", "type": "self_hosted", "domain": format!("{HOST}/v1"),
        "self_hosted_domains": [format!("{HOST}/v1"), format!("{HOST}/v1/*"), format!("{HOST}/healthz"),
            format!("{HOST}/api/hello")],
        "destinations": [{"type": "public", "uri": format!("{HOST}/v1")}, {"type": "public", "uri": format!("{HOST}/v1/*")}],
        "session_duration": "24h", "app_launcher_visible": false, "tags": [],
        "created_at": "2026-02-01T10:00:00Z", "updated_at": "2026-11-01T10:00:00Z",
        "policies": [in_app(&reusable_policies()[0], 1)]})
}

/// Another site's application in the same account: never to be touched.
pub fn other_app() -> Value {
    json!({"id": OTHER_APP, "uid": OTHER_APP, "aud": "ffff", "name": "shop admin", "type": "self_hosted",
        "domain": "shop.example.org/admin", "self_hosted_domains": ["shop.example.org/admin"],
        "created_at": "2026-02-01T10:00:00Z", "updated_at": "2026-02-01T10:00:00Z",
        "policies": [in_app(&reusable_policies()[2], 1)]})
}

/// The other site's rule, as it is in the owner's zone: not the gateway's, never to be touched.
pub fn other_rule() -> Value {
    json!({"id": "0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f", "version": "7", "action": "managed_challenge",
        "expression": "(http.host eq \"shop.example.org\" and not ip.geoip.country in {\"TR\" \"DE\"})",
        "description": "shop: challenge abroad", "last_updated": "2026-05-01T10:00:00.000000Z",
        "ref": "0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f", "enabled": true,
        "logging": {"enabled": true}})
}

impl FakeZone {
    /// A zone with a ruleset that holds the given rules.
    pub fn with(rules: Vec<Value>) -> Arc<FakeZone> {
        let ruleset = json!({"id": RULESET, "name": "default", "kind": "zone", "version": "3",
            "phase": "http_request_firewall_custom", "rules": rules});
        Arc::new(FakeZone {
            ruleset: Mutex::new(Some(ruleset)),
            mode: Mutex::new(Mode::Full),
            seen: Mutex::default(),
            next_id: Mutex::new(1),
            apps: Mutex::new(vec![other_app(), gateway_app()]),
            policies: Mutex::new(reusable_policies()),
            access_mode: Mutex::new(Mode::Full),
            puts: Mutex::default(),
        })
    }

    /// An application of the account, by id.
    pub fn app(&self, id: &str) -> Option<Value> {
        self.apps.lock().unwrap().iter().find(|a| a["id"] == id).cloned()
    }

    /// The Access API: the applications and the reusable policies of the account, in pages; one
    /// application; and its `PUT`, which takes the application whole, refuses the fields that
    /// Cloudflare sets itself, and keeps the policies named by id (reusable ones of the account).
    fn access(&self, method: &str, rest: &str, body: Option<&str>) -> (u16, String) {
        match *self.access_mode.lock().unwrap() {
            Mode::Forbidden => return Self::error(403, 10000, "Authentication error"),
            Mode::ReadOnly if method != "GET" => return Self::error(403, 10000, "Authentication error"),
            Mode::RateLimited => return Self::error(429, 10429, "Rate limited"),
            _ => {}
        }
        let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
        let page: usize =
            query.split('&').find_map(|q| q.strip_prefix("page=")).and_then(|p| p.parse().ok()).unwrap_or(1);
        let per: usize =
            query.split('&').find_map(|q| q.strip_prefix("per_page=")).and_then(|p| p.parse().ok()).unwrap_or(25);
        let paged = |all: Vec<Value>| {
            let pages = all.len().div_ceil(per).max(1);
            let items: Vec<Value> = all.into_iter().skip((page - 1) * per).take(per).collect();
            let info = json!({"page": page, "per_page": per, "count": items.len(), "total_pages": pages});
            (
                200,
                json!({"success": true, "errors": [], "messages": [], "result": items, "result_info": info})
                    .to_string(),
            )
        };
        let one = |v: &Value| (200, json!({"success": true, "errors": [], "messages": [], "result": v}).to_string());
        let parts: Vec<&str> = rest.split('/').collect();
        match (method, parts.as_slice()) {
            ("GET", ["apps"]) => paged(self.apps.lock().unwrap().clone()),
            ("GET", ["policies"]) => paged(self.policies.lock().unwrap().clone()),
            ("GET", ["apps", id]) => match self.app(id) {
                Some(app) => one(&app),
                None => Self::error(404, 12130, "access.api.error.not_found"),
            },
            ("PUT", ["apps", id]) => {
                let Some(old) = self.app(id) else { return Self::error(404, 12130, "access.api.error.not_found") };
                let sent: Value = serde_json::from_str(body.unwrap_or("")).unwrap_or(Value::Null);
                let Some(fields) = sent.as_object() else { return Self::error(400, 12000, "malformed body") };
                self.puts.lock().unwrap().push(sent.clone());
                for name in ["id", "uid", "aud", "created_at", "updated_at"] {
                    if fields.contains_key(name) {
                        return Self::error(400, 12000, &format!("{name} is read-only"));
                    }
                }
                let reusable = self.policies.lock().unwrap().clone();
                let mut policies = Vec::new();
                for p in sent["policies"].as_array().cloned().unwrap_or_default() {
                    let Some(known) = reusable.iter().find(|r| r["id"] == p["id"]) else {
                        return Self::error(400, 12000, "policy not found");
                    };
                    policies.push(in_app(known, p["precedence"].as_u64().unwrap_or(1)));
                }
                let mut new = sent.clone();
                for name in ["id", "uid", "aud", "created_at"] {
                    new[name] = old[name].clone();
                }
                new["updated_at"] = json!("2026-12-03T12:00:00Z");
                new["policies"] = json!(policies);
                let mut apps = self.apps.lock().unwrap();
                if let Some(at) = apps.iter().position(|a| a["id"] == *id) {
                    apps[at] = new.clone();
                }
                one(&new)
            }
            _ => Self::error(405, 10405, "method not allowed for this path"),
        }
    }

    /// A zone that never had a custom rule: no entrypoint ruleset.
    pub fn without_ruleset() -> Arc<FakeZone> {
        let zone = FakeZone::with(Vec::new());
        *zone.ruleset.lock().unwrap() = None;
        zone
    }

    pub fn rules(&self) -> Vec<Value> {
        let ruleset = self.ruleset.lock().unwrap();
        ruleset.as_ref().and_then(|r| r["rules"].as_array().cloned()).unwrap_or_default()
    }

    /// The rule that carries the gateway's description.
    pub fn ours(&self) -> Option<Value> {
        self.rules().into_iter().find(|r| r["description"] == model_gateway::cloudflare::DESCRIPTION)
    }

    /// The rule that carries the description of the gateway's allow list.
    pub fn allow_rule(&self) -> Option<Value> {
        self.rules().into_iter().find(|r| r["description"] == model_gateway::cloudflare::ALLOW_DESCRIPTION)
    }

    pub fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    fn error(status: u16, code: u32, message: &str) -> (u16, String) {
        let body = json!({"success": false, "errors": [{"code": code, "message": message}], "messages": [],
            "result": null});
        (status, body.to_string())
    }

    /// Answers one request: the status and the body.
    pub fn answer(&self, method: &str, path: &str, token: &str, body: Option<&str>) -> (u16, String) {
        self.seen.lock().unwrap().push(format!("{method} {path}"));
        if token != TOKEN {
            return Self::error(401, 10000, "Authentication error");
        }
        if let Some(rest) = path.strip_prefix(&format!("accounts/{ACCOUNT}/access/")) {
            return self.access(method, rest, body);
        }
        let mode = *self.mode.lock().unwrap();
        match mode {
            Mode::RateLimited => {
                return Self::error(429, 10429, "Rate limited. Please wait and consider throttling your request speed")
            }
            Mode::Forbidden => return Self::error(403, 10000, "Authentication error"),
            Mode::ReadOnly if method != "GET" => return Self::error(403, 10000, "Authentication error"),
            _ => {}
        }
        let base = format!("zones/{ZONE}/rulesets/");
        let Some(rest) = path.strip_prefix(&base) else {
            return Self::error(
                404,
                7003,
                "Could not route to the requested path, perhaps your object identifier is invalid?",
            );
        };
        let mut ruleset = self.ruleset.lock().unwrap();
        let whole = |ruleset: &Value| {
            (200, json!({"success": true, "errors": [], "messages": [], "result": ruleset}).to_string())
        };
        let parts: Vec<&str> = rest.split('/').collect();
        match (method, parts.as_slice()) {
            ("GET", ["phases", "http_request_firewall_custom", "entrypoint"]) => match ruleset.as_ref() {
                Some(ruleset) => whole(ruleset),
                None => Self::error(
                    404,
                    10003,
                    "could not find entrypoint ruleset in the http_request_firewall_custom phase",
                ),
            },
            // The whole ruleset replaced: what the gateway must never do. It is carried out, so a
            // test that lets it happen sees the other site's rule gone.
            ("PUT", ["phases", "http_request_firewall_custom", "entrypoint"]) | ("PUT", [RULESET]) => {
                let sent: Value = serde_json::from_str(body.unwrap_or("")).unwrap_or(Value::Null);
                let rules = sent["rules"].clone();
                let mut new = json!({"id": RULESET, "phase": "http_request_firewall_custom", "rules": []});
                if rules.is_array() {
                    new["rules"] = rules;
                }
                *ruleset = Some(new.clone());
                whole(&new)
            }
            ("POST", [RULESET, "rules"]) => {
                let Some(ruleset) = ruleset.as_mut() else { return Self::error(404, 10003, "ruleset not found") };
                let mut rule: Value = match serde_json::from_str(body.unwrap_or("")) {
                    Ok(rule @ Value::Object(_)) => rule,
                    _ => return Self::error(400, 10021, "malformed request body"),
                };
                if rule["action"].as_str().is_none() || rule["expression"].as_str().is_none() {
                    return Self::error(400, 20118, "rule is missing action or expression");
                }
                let mut next = self.next_id.lock().unwrap();
                rule["id"] = json!(format!("{:032x}", 0xabc0_0000u32 + *next));
                *next += 1;
                rule["version"] = json!("1");
                if let Some(rules) = ruleset["rules"].as_array_mut() {
                    rules.push(rule);
                }
                whole(ruleset)
            }
            ("PATCH" | "DELETE", [RULESET, "rules", id]) => {
                let Some(ruleset) = ruleset.as_mut() else { return Self::error(404, 10003, "ruleset not found") };
                let Some(rules) = ruleset["rules"].as_array_mut() else { return Self::error(404, 10003, "no rules") };
                let Some(at) = rules.iter().position(|r| r["id"] == *id) else {
                    return Self::error(404, 20122, "could not find rule");
                };
                if method == "DELETE" {
                    rules.remove(at);
                } else {
                    let sent: Value = serde_json::from_str(body.unwrap_or("")).unwrap_or(Value::Null);
                    let Some(sent) = sent.as_object() else { return Self::error(400, 10021, "malformed request body") };
                    for (name, value) in sent {
                        rules[at][name] = value.clone();
                    }
                    let version: u32 = rules[at]["version"].as_str().and_then(|v| v.parse().ok()).unwrap_or(1);
                    rules[at]["version"] = json!((version + 1).to_string());
                }
                whole(ruleset)
            }
            _ => Self::error(405, 10405, "method not allowed for this path"),
        }
    }
}

/// The zone behind the gateway's `Transport`, with no HTTP in between.
pub struct Direct(pub Arc<FakeZone>);

impl Transport for Direct {
    fn send(&self, settings: &Settings, method: &str, path: &str, body: Option<&str>) -> Result<Response, String> {
        let (status, body) = self.0.answer(method, path, settings.token.expose(), body);
        Ok(Response { status, body })
    }
}

/// The settings that reach the zone (through `Direct`, the base URL is never used).
pub fn settings(api: &str) -> Settings {
    Settings {
        token: model_gateway::secret::Secret::new(TOKEN.to_string()),
        zone: ZONE.to_string(),
        host: HOST.to_string(),
        account: Some(ACCOUNT.to_string()),
        api: api.to_string(),
    }
}

/// The zone as an HTTP server on 127.0.0.1, for curl. It stops when it is dropped.
pub struct Served {
    pub addr: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl Served {
    /// An address on this machine where nothing listens.
    pub fn nowhere() -> Served {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        Served { addr, stop: Arc::new(AtomicBool::new(true)) }
    }

    pub fn base(&self) -> String {
        format!("http://{}/client/v4", self.addr)
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the listener so that its thread ends.
        let _ = std::net::TcpStream::connect(self.addr);
    }
}

pub fn serve(zone: Arc<FakeZone>) -> Served {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            if stopped.load(Ordering::SeqCst) {
                return;
            }
            let Ok(mut stream) = stream else { continue };
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            let mut words = line.split_whitespace();
            let (method, path) = (words.next().unwrap_or("").to_string(), words.next().unwrap_or("").to_string());
            let (mut length, mut token) = (0usize, String::new());
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
                    break;
                }
                let lower = header.to_ascii_lowercase();
                if let Some(value) = lower.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap_or(0);
                }
                if lower.starts_with("authorization: bearer ") {
                    token = header["authorization: bearer ".len()..].trim().to_string();
                }
            }
            let mut body = vec![0u8; length];
            if reader.read_exact(&mut body).is_err() {
                continue;
            }
            let body = String::from_utf8_lossy(&body).into_owned();
            let path = path.strip_prefix("/client/v4/").unwrap_or(&path).to_string();
            let (status, answer) = zone.answer(&method, &path, &token, (!body.is_empty()).then_some(body.as_str()));
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .as_bytes(),
            );
        }
    });
    Served { addr, stop }
}

/// Whether this machine has a curl to run (the tests that need one say so and pass without it).
pub fn has_curl() -> bool {
    std::process::Command::new("curl")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}
