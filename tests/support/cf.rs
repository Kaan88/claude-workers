//! A Cloudflare zone of the tests' own making: the few calls of the Rulesets API that the
//! gateway uses, answered as Cloudflare answers them, in memory. Nothing here talks to
//! Cloudflare.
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
        })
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
