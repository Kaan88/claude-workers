//! The public-access switch ("Tunnel on/off") against the real gateway.
//!
//! The gateway listens on 127.0.0.1 and is told that 127.0.0.2 is its trusted proxy. A test
//! client that binds its own end to 127.0.0.2 before it connects is, to the gateway, the tunnel;
//! one that connects from 127.0.0.1 is a direct client on the machine. (Every address in
//! 127.0.0.0/8 is local on Linux and Windows.)

mod support;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use support::*;

const PROXY: &str = "127.0.0.2";
const DIRECT: &str = "127.0.0.1";
const OFF: &str = "public access is switched off";

/// One request from the given local address. `headers`: whole header lines, each ending `\r\n`.
fn from(source: &str, addr: SocketAddr, method: &str, path: &str, headers: &str, body: Option<&str>) -> Resp {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(format!("{source}:0").parse().unwrap()).unwrap();
        let mut stream = socket.connect(addr).await.unwrap();
        let body = body.unwrap_or("");
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(60), stream.read_to_end(&mut raw)).await;
        parse_response(&raw)
    })
}

fn bearer(key: &str) -> String {
    format!("Authorization: Bearer {key}\r\n")
}

/// As cloudflared sends it: the client's address in `CF-Connecting-IP`.
fn tunnelled(key: &str) -> String {
    format!("CF-Connecting-IP: 203.0.113.9\r\n{}", bearer(key))
}

fn hello() -> String {
    json!({"model": "haiku", "messages": [user("Say hello")]}).to_string()
}

fn ctl(args: &[&str], state: &Path) -> (bool, String, String) {
    let out =
        Command::new(env!("CARGO_BIN_EXE_model-gateway")).args(args).arg("--state-dir").arg(state).output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn status(state: &Path) -> Value {
    let (ok, out, err) = ctl(&["status", "--json"], state);
    assert!(ok, "{err}");
    serde_json::from_str(&out).unwrap()
}

fn scenarios() -> Value {
    json!({"scenarios": [
        {"when": "Say hello", "steps": [{"text": "Hello."}]},
        {"when": "Find my invoices", "steps": two_tool_steps()},
    ]})
}

fn start(state: &Path, extra: &[&str]) -> Gateway {
    let mut args = vec!["--state-dir", state.to_str().unwrap(), "--client-ip-header", "cf-connecting-ip"];
    args.extend(extra);
    Gateway::start(scenarios(), &args, Some(KEY))
}

fn state_dir() -> PathBuf {
    unique_dir().join("state")
}

/// Every route, method and shape of request the gateway knows, and some it does not.
fn every_request() -> Vec<(&'static str, &'static str)> {
    vec![
        ("GET", "/"),
        ("HEAD", "/"),
        ("GET", "/healthz"),
        ("HEAD", "/healthz"),
        ("GET", "/health"),
        ("GET", "/api/hello"),
        ("HEAD", "/api/hello"),
        ("GET", "/v1"),
        ("GET", "/v1/"),
        ("GET", "/v1/models"),
        ("HEAD", "/v1/models"),
        ("GET", "/models"),
        ("GET", "/v1/models/haiku"),
        ("POST", "/v1/chat/completions"),
        ("POST", "/chat/completions"),
        ("POST", "/v1/chat/completions/"),
        ("POST", "/v1/chat/completions?beta=true"),
        ("POST", "/v1/responses"),
        ("POST", "/responses"),
        ("POST", "/v1/completions"),
        ("POST", "/v1/messages"),
        ("POST", "/messages"),
        ("POST", "/v1/messages/count_tokens"),
        ("POST", "/messages/count_tokens"),
        ("OPTIONS", "/v1/chat/completions"),
        ("OPTIONS", "/v1/messages"),
        ("OPTIONS", "/"),
        ("GET", "/nope"),
        ("POST", "/v1/unknown"),
        ("DELETE", "/v1/models"),
        ("PUT", "/"),
        ("GET", "/v1/chat/completions"),
    ]
}

#[test]
fn off_refuses_every_public_request_and_no_direct_one() {
    let state = state_dir();
    let gateway = start(&state, &["--trusted-proxy", PROXY, "--cors-origin", "https://app.example"]);
    let addr = gateway.addr;
    let chat = "/v1/chat/completions";

    // On (no file yet): the tunnel and the machine itself are both served.
    assert_eq!(from(PROXY, addr, "GET", "/healthz", "", None).status, 200);
    assert_eq!(from(PROXY, addr, "POST", chat, &tunnelled(KEY), Some(&hello())).status, 200);
    assert_eq!(from(DIRECT, addr, "POST", chat, &bearer(KEY), Some(&hello())).status, 200);
    let before = status(&state);
    assert_eq!(
        before["public"],
        json!({"on": true, "configured": true, "trusted_proxies": [PROXY], "refused": 0, "runs": 0})
    );
    assert!(!state.join("public.json").exists(), "nothing is written until the switch is used");
    let (ok, out, _) = ctl(&["public"], &state);
    assert!(ok && out.starts_with("tunnel: ON, public requests (through 127.0.0.2) are let in"), "{out}");
    let runs_before = gateway.wait_records(2).len();
    let counted_before = before["stats"]["requests"].as_u64().unwrap();

    // Off, through the command: at once.
    let (ok, out, err) = ctl(&["public", "off"], &state);
    assert!(ok && out.starts_with("tunnel: OFF, public requests (through 127.0.0.2) are refused"), "{out}{err}");
    assert_eq!(std::fs::read_to_string(state.join("public.json")).unwrap().trim(), r#"{"public":false,"version":1}"#);

    // Every public request is refused the same way, whatever it asks for, with a good key, a
    // wrong one or none, with a body the gateway would take, one it would not, or none.
    let preflight = "Origin: https://app.example\r\nAccess-Control-Request-Method: POST\r\n";
    let bodies = [Some(hello()), Some("not json at all".to_string()), None];
    let mut refused = 0;
    for (method, path) in every_request() {
        for key in [Some(KEY), Some("a-wrong-key-0123456789abcdef"), None] {
            for body in &bodies {
                let mut headers = key.map(tunnelled).unwrap_or_else(|| "CF-Connecting-IP: 203.0.113.9\r\n".into());
                if method == "OPTIONS" {
                    headers.push_str(preflight);
                }
                let resp = from(PROXY, addr, method, path, &headers, body.as_deref());
                refused += 1;
                let what = format!("{method} {path} key {key:?}: {}\n{}", resp.head, resp.body);
                assert_eq!(resp.status, 503, "{what}");
                let head = resp.head.to_ascii_lowercase();
                assert!(head.contains("x-should-retry: false"), "{what}");
                // Nothing to retry on, nothing about keys, CORS or the gateway's own ids.
                for absent in ["retry-after", "www-authenticate", "access-control", "request-id", "allow:", "vary"] {
                    assert!(!head.contains(absent), "{absent} in {what}");
                }
                if method == "HEAD" {
                    assert_eq!(resp.body, "", "{what}");
                } else if path.contains("messages") {
                    let v = resp.json();
                    assert_eq!(
                        (v["type"].as_str(), v["error"]["type"].as_str()),
                        (Some("error"), Some("api_error")),
                        "{what}"
                    );
                    assert_eq!(v["error"]["message"], OFF, "{what}");
                } else if path.contains("completions") || path.contains("responses") {
                    let v = resp.json();
                    assert_eq!(v["error"]["message"], OFF, "{what}");
                    assert_eq!(
                        (v["error"]["type"].as_str(), v["error"]["code"].as_str()),
                        (Some("server_error"), Some("public_access_off"))
                    );
                } else if path.contains("models") {
                    assert_eq!(resp.json()["error"]["message"], OFF, "{what}");
                } else {
                    // The health routes and unknown paths alike: the same plain words.
                    assert_eq!(resp.body, OFF, "{what}");
                    assert!(head.contains("content-type: text/plain"), "{what}");
                }
            }
        }
    }
    // An Anthropic client on the models route gets Anthropic's shape.
    let models =
        from(PROXY, addr, "GET", "/v1/models", &format!("x-api-key: {KEY}\r\nanthropic-version: 2023-06-01\r\n"), None);
    refused += 1;
    assert_eq!((models.status, models.json()["type"].as_str()), (503, Some("error")));

    // Direct requests go on as before, with the proxy's header or without it: a header does not
    // make a request public, only its peer does. (Such a header from this machine is named once
    // in the log, as before.)
    assert_eq!(from(DIRECT, addr, "GET", "/healthz", "", None).status, 200);
    assert_eq!(from(DIRECT, addr, "HEAD", "/api/hello", "", None).status, 200);
    assert_eq!(from(DIRECT, addr, "GET", "/v1/models", &bearer(KEY), None).status, 200);
    assert_eq!(from(DIRECT, addr, "POST", chat, &bearer(KEY), Some(&hello())).status, 200);
    assert_eq!(from(DIRECT, addr, "POST", chat, &tunnelled(KEY), Some(&hello())).status, 200);
    assert_eq!(from(DIRECT, addr, "GET", "/healthz", "CF-Connecting-IP: 203.0.113.9\r\n", None).status, 200);
    assert_eq!(from(DIRECT, addr, "GET", "/v1/models", "", None).status, 401, "the key is still asked for");
    assert_eq!(from(DIRECT, addr, "OPTIONS", chat, preflight, None).status, 204, "a listed origin's preflight");
    assert_eq!(gateway.log().matches("carries a proxy's client header").count(), 1, "{}", gateway.log());
    assert!(gateway.log().contains("this machine is not one of the --trusted-proxy addresses"), "{}", gateway.log());

    // The refused requests started no run, were counted against no key and no address, and are
    // not in the usage: only the counter of the switch knows them.
    assert_eq!(gateway.wait_records(runs_before + 2).len(), runs_before + 2, "two direct answers, nothing else");
    let now = status(&state);
    assert_eq!(now["public"]["on"], false);
    assert_eq!(now["public"]["refused"], refused);
    assert_eq!(now["locked_addresses"], 0, "{refused} refusals, a third of them with a wrong key, lock nobody out");
    assert_eq!(now["stats"]["requests"].as_u64().unwrap(), counted_before + 8, "only the direct requests are counted");
    assert_eq!(now["stats"]["errors"]["invalid_api_key"], 1, "the one direct request without a key");
    let (_, usage, _) = ctl(&["usage", "--json", "--days", "1"], &state);
    let usage: Value = serde_json::from_str(&usage).unwrap();
    assert_eq!((usage["total"]["requests"].as_u64(), usage["total"]["errors"].as_u64()), (Some(4), Some(0)), "{usage}");
    let (_, text, _) = ctl(&["status"], &state);
    assert!(
        text.contains(&format!("tunnel: OFF, public requests (through 127.0.0.2) are refused: {refused} since")),
        "{text}"
    );
    // Nothing in the log but the request lines: no key, no address.
    assert!(gateway.log().contains("api POST /v1/chat/completions 503"));
    assert!(
        !gateway.log().contains("203.0.113.9") && !gateway.log().contains("an address was locked out"),
        "{}",
        gateway.log()
    );

    // A restart keeps the switch: the new gateway refuses public requests from its first moment.
    gateway.stop();
    let gateway = start(&state, &["--trusted-proxy", PROXY]);
    let addr = gateway.addr;
    assert!(gateway.log().contains("public access (requests through a trusted proxy) is OFF"), "{}", gateway.log());
    assert_eq!(from(PROXY, addr, "GET", "/healthz", "", None).status, 503);
    assert_eq!(from(PROXY, addr, "POST", chat, &tunnelled(KEY), Some(&hello())).status, 503);
    assert_eq!(from(DIRECT, addr, "POST", chat, &bearer(KEY), Some(&hello())).status, 200);
    assert_eq!(status(&state)["public"]["refused"], 2, "counted since this gateway started");

    // On again, at once, and the address that was refused so often is not locked out.
    let (ok, out, _) = ctl(&["public", "on"], &state);
    assert!(ok && out.starts_with("tunnel: ON"), "{out}");
    assert_eq!(from(PROXY, addr, "GET", "/healthz", "", None).status, 200);
    assert_eq!(from(PROXY, addr, "POST", chat, &tunnelled(KEY), Some(&hello())).status, 200);
    assert_eq!(status(&state)["public"]["refused"], 0, "the count starts anew with the switch");

    // Without a running gateway the command works on the file, for the next start.
    gateway.stop();
    let (ok, out, err) = ctl(&["public", "off"], &state);
    assert!(ok && out.starts_with("tunnel: OFF\n") && out.contains("No gateway answers"), "{out}{err}");
    let gateway = start(&state, &["--trusted-proxy", PROXY]);
    assert_eq!(from(PROXY, gateway.addr, "GET", "/healthz", "", None).status, 503);
    gateway.stop();
    let (ok, out, _) = ctl(&["public", "on"], &state);
    assert!(ok && out.starts_with("tunnel: ON\n"), "{out}");
    let gateway = start(&state, &["--trusted-proxy", PROXY]);
    assert_eq!(from(PROXY, gateway.addr, "GET", "/healthz", "", None).status, 200);
    gateway.stop();

    // A file that cannot be read: the door stays shut for public requests, one line says so
    // (and nothing of the file), and switching it on mends it.
    std::fs::write(state.join("public.json"), "{\"public\": tr").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(state.join("public.json"), std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let gateway = start(&state, &["--trusted-proxy", PROXY]);
    let log = gateway.log();
    assert_eq!(
        log.matches("the public-access file in the state directory cannot be read; public access is OFF").count(),
        1,
        "{log}"
    );
    assert!(!log.contains("tr\"") && !log.contains("{\"public"), "{log}");
    assert_eq!(from(PROXY, gateway.addr, "GET", "/healthz", "", None).status, 503);
    assert_eq!(from(DIRECT, gateway.addr, "GET", "/healthz", "", None).status, 200);
    assert_eq!(status(&state)["public"]["on"], false);
    assert!(ctl(&["public", "on"], &state).0);
    assert_eq!(from(PROXY, gateway.addr, "GET", "/healthz", "", None).status, 200);
    assert_eq!(std::fs::read_to_string(state.join("public.json")).unwrap().trim(), r#"{"public":true,"version":1}"#);
    gateway.stop();
    let _ = std::fs::remove_dir_all(state.parent().unwrap());
}

#[test]
fn without_a_trusted_proxy_nothing_is_public_and_the_switch_says_so() {
    let state = state_dir();
    let gateway = start(&state, &[]);
    let (ok, out, _) = ctl(&["public", "off"], &state);
    assert!(ok, "{out}");
    assert_eq!(out, "tunnel: OFF, but no trusted proxy configured, nothing is public (the switch has no effect)\n");
    let (_, text, _) = ctl(&["status"], &state);
    assert!(text.contains("no trusted proxy configured, nothing is public"), "{text}");
    assert_eq!(
        status(&state)["public"],
        json!({"on": false, "configured": false, "trusted_proxies": [], "refused": 0, "runs": 0})
    );
    // Off, and still every request is served: none of them is public.
    for source in [DIRECT, PROXY] {
        assert_eq!(
            from(source, gateway.addr, "GET", "/healthz", "CF-Connecting-IP: 203.0.113.9\r\n", None).status,
            200
        );
        let chat = from(source, gateway.addr, "POST", "/v1/chat/completions", &tunnelled(KEY), Some(&hello()));
        assert_eq!(chat.status, 200, "{}", chat.body);
    }
    assert_eq!(status(&state)["public"]["refused"], 0);
    // Said at the start too, when a gateway without a proxy finds the switch off.
    gateway.stop();
    let gateway = start(&state, &[]);
    assert!(gateway
        .log()
        .contains("public access is switched off, but no trusted proxy configured, nothing is public"));
    gateway.stop();
    let _ = std::fs::remove_dir_all(state.parent().unwrap());
}

#[test]
fn switching_off_can_cancel_the_public_runs_and_only_those() {
    let state = state_dir();
    let gateway = start(&state, &["--trusted-proxy", PROXY, "--trusted-proxy", "127.0.0.3"]);
    let addr = gateway.addr;
    let chat = "/v1/chat/completions";
    let ask = json!({"model": "haiku", "messages": [user("Find my invoices")], "tools": tools()}).to_string();
    let runs = || status(&state)["runs"].as_array().unwrap().clone();
    let wait_runs = |n: usize| {
        let start = Instant::now();
        while runs().len() != n {
            assert!(start.elapsed() < Duration::from_secs(15), "{:?}", runs());
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    // Two clients, each with a run that waits for tool results: one came through the tunnel
    // (the second of two trusted proxies), one is on the machine.
    let public = from("127.0.0.3", addr, "POST", chat, &tunnelled(KEY), Some(&ask));
    let direct = from(DIRECT, addr, "POST", chat, &bearer(KEY), Some(&ask));
    assert_eq!((public.status, direct.status), (200, 200));
    let seen: Vec<bool> = runs().iter().map(|r| r["public"].as_bool().unwrap()).collect();
    assert_eq!(seen.iter().filter(|p| **p).count(), 1, "{seen:?}");
    assert_eq!(status(&state)["public"]["runs"], 1);

    // The switch is the operator's: a line without the token switches nothing.
    let info: Value = serde_json::from_str(&std::fs::read_to_string(state.join("admin.json")).unwrap()).unwrap();
    for line in [
        json!({"cmd": "set_public", "on": false}),
        json!({"token": "wrong", "cmd": "set_public", "on": false, "cancel_public": true}),
    ] {
        assert_eq!(raw_admin(&info, &format!("{line}\n"))["error"], "unauthorized");
    }
    assert_eq!(status(&state)["public"]["on"], true);
    assert_eq!(runs().len(), 2);

    // Off without cancelling: the public run goes on (it waits for results that can no longer
    // come in through the tunnel), the direct one too.
    let (ok, out, _) = ctl(&["public", "off"], &state);
    assert!(ok && out.contains("1 public runs still going"), "{out}");
    assert_eq!(runs().len(), 2);
    let follow = |resp: &Resp| {
        follow_up(&[user("Find my invoices")], &calls_of_whole(&resp.json()), &[(0, "A"), (1, "B")], false).to_string()
    };
    assert_eq!(from(PROXY, addr, "POST", chat, &tunnelled(KEY), Some(&follow(&public))).status, 503);
    assert_eq!(runs().len(), 2, "a refused follow-up does not touch its run");

    // On, then off with cancelling: the public run is ended, the direct one is not.
    assert!(ctl(&["public", "on"], &state).0);
    let (ok, out, _) = ctl(&["public", "off", "--cancel"], &state);
    assert!(ok && out.contains("1 public runs were cancelled"), "{out}");
    wait_runs(1);
    assert_eq!(runs()[0]["public"], false);
    assert_eq!(status(&state)["public"]["runs"], 0);
    // The direct client's results still continue its own run.
    let continued = from(DIRECT, addr, "POST", chat, &bearer(KEY), Some(&follow(&direct)));
    assert_eq!(continued.status, 200, "{}", continued.body);
    let text = continued.json()["choices"][0]["message"]["content"].as_str().unwrap().to_string();
    assert!(text.starts_with("search_mail=A;list_folders=B;"), "{text}");
    assert_eq!(gateway.records().len(), 2, "the direct client's run was continued, not started anew");
    let log = gateway.log();
    assert!(log.contains("admin: public access switched OFF, 1 public runs cancelled"), "{log}");
    assert_eq!(log.matches("run ended: cancelled by the operator (key key-file, chat)").count(), 1, "{log}");
    // `--cancel` only goes with off.
    let (ok, _, err) = ctl(&["public", "on", "--cancel"], &state);
    assert!(!ok && err.contains("public off"), "{err}");
    assert_eq!(status(&state)["public"]["on"], false);
    gateway.stop();
    let _ = std::fs::remove_dir_all(state.parent().unwrap());
}

/// The table of recent public addresses: who came through the tunnel, with what for a key, and
/// nothing of a direct request, a key or a request's content.
#[test]
fn the_admin_channel_reports_who_came_through_the_tunnel() {
    let state = state_dir();
    let gateway = start(&state, &["--trusted-proxy", PROXY, "--auth-failures", "2"]);
    let addr = gateway.addr;
    let client = model_gateway::admin::Client::new(&state).unwrap();
    let recent = || client.call(json!({"cmd": "recent"})).unwrap();
    assert_eq!(recent()["recent"], json!([]));
    assert_eq!(recent()["configured"], true);
    let cf = |ip: &str, key: Option<&str>| {
        format!(
            "CF-Connecting-IP: {ip}
{}",
            key.map(bearer).unwrap_or_default()
        )
    };
    let chat = |source: &str, headers: &str| {
        from(source, addr, "POST", "/v1/chat/completions", headers, Some(&hello())).status
    };
    // A good key, no key, a wrong key twice (which locks that address out), a health check.
    assert_eq!(chat(PROXY, &cf("203.0.113.9", Some(KEY))), 200);
    assert_eq!(chat(PROXY, &cf("203.0.113.9", Some(KEY))), 200);
    assert_eq!(chat(PROXY, &cf("198.51.100.4", None)), 401);
    assert_eq!(chat(PROXY, &cf("2001:db8:1:2::7", Some("wrong-key-secret-text"))), 401);
    assert_eq!(chat(PROXY, &cf("2001:db8:1:2:9::1", Some("wrong-key-secret-text"))), 401);
    assert_eq!(chat(PROXY, &cf("2001:db8:1:2::7", Some(KEY))), 401, "locked out, whatever it sends");
    assert_eq!(from(PROXY, addr, "GET", "/healthz", &cf("192.0.2.77", None), None).status, 200);
    // A direct request is not public and is not in the table, whatever header it carries.
    assert_eq!(chat(DIRECT, &cf("192.0.2.200", Some(KEY))), 200);
    // The proxy names nobody: the address is its own, and marked so.
    assert_eq!(chat(PROXY, &bearer(KEY)), 200);
    let v = recent();
    let rows = v["recent"].as_array().unwrap();
    let row = |address: &str| rows.iter().find(|r| r["address"] == address).cloned().unwrap_or(Value::Null);
    let facts = |address: &str| {
        let r = row(address);
        (r["count"].as_u64(), r["denied"].as_u64(), r["key"].as_str().map(str::to_string), r["locked"].as_bool())
    };
    assert_eq!(rows.len(), 5, "{v}");
    assert_eq!(rows[0]["address"], PROXY, "the most recent first");
    assert_eq!(rows[0]["proxy"], true);
    assert_eq!(facts("203.0.113.9"), (Some(2), Some(0), Some("key-file".into()), Some(false)));
    assert_eq!(facts("198.51.100.4"), (Some(1), Some(1), Some("no key".into()), Some(false)));
    assert_eq!(facts("2001:db8:1:2::/64"), (Some(3), Some(3), Some("locked out".into()), Some(true)));
    assert_eq!(facts("192.0.2.77"), (Some(1), Some(0), Some("not asked".into()), Some(false)));
    assert_eq!(row("192.0.2.200"), Value::Null);
    let now = model_gateway::keys::now();
    assert!(rows.iter().all(|r| r["last"].as_u64().unwrap() <= now && r["last"].as_u64().unwrap() + 120 > now));
    let text = v.to_string();
    assert!(!text.contains(KEY) && !text.contains("wrong-key-secret-text") && !text.contains("Say hello"), "{text}");
    // With public access off the request is refused at the door, and still seen.
    assert!(ctl(&["public", "off"], &state).0);
    assert_eq!(chat(PROXY, &cf("203.0.113.9", Some(KEY))), 503);
    assert_eq!(facts_of(&recent(), "203.0.113.9"), (3, 1, "public off".to_string()));
    // Nothing of it is written anywhere: the state directory holds no address.
    for entry in std::fs::read_dir(&state).unwrap().flatten() {
        // (The lock file cannot be read on Windows while the gateway holds it; it is empty.)
        if let Some(bytes) = entry.path().is_file().then(|| std::fs::read(entry.path()).ok()).flatten() {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            assert!(!text.contains("203.0.113.9") && !text.contains("2001:db8"), "{:?}", entry.path());
        }
    }
    // It is gone at a restart.
    gateway.stop();
    let gateway = start(&state, &["--trusted-proxy", PROXY]);
    let client = model_gateway::admin::Client::new(&state).unwrap();
    assert_eq!(client.call(json!({"cmd": "recent"})).unwrap()["recent"], json!([]));
    gateway.stop();
    let _ = std::fs::remove_dir_all(state.parent().unwrap());
}

fn facts_of(v: &Value, address: &str) -> (u64, u64, String) {
    let r = v["recent"].as_array().unwrap().iter().find(|r| r["address"] == address).cloned().unwrap_or(Value::Null);
    (r["count"].as_u64().unwrap_or(0), r["denied"].as_u64().unwrap_or(0), r["key"].as_str().unwrap_or("").to_string())
}

/// One raw line to the admin channel.
fn raw_admin(info: &Value, line: &str) -> Value {
    use std::io::{BufRead, BufReader, Write};
    let mut answer = String::new();
    #[cfg(unix)]
    {
        let mut s = std::os::unix::net::UnixStream::connect(info["socket"].as_str().unwrap()).unwrap();
        s.write_all(line.as_bytes()).unwrap();
        BufReader::new(s).read_line(&mut answer).unwrap();
    }
    #[cfg(not(unix))]
    {
        let port = info["port"].as_u64().unwrap() as u16;
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(line.as_bytes()).unwrap();
        BufReader::new(s).read_line(&mut answer).unwrap();
    }
    serde_json::from_str(&answer).unwrap()
}
