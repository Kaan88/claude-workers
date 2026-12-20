//! `model-gateway web`, the panel in a browser, as a process against the real gateway: where it
//! may listen, the password, sessions and their cookie, what it refuses (another site's requests,
//! the tunnel's, a stranger's Host, guessing), its files and headers, and its JSON API, with
//! Cloudflare played by the tests' own zone. Nothing here talks to Cloudflare.

mod support;

use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use support::cf::{self, FakeZone};
use support::*;

const PASSWORD: &str = "correct horse battery staple";

/// A running panel; it is stopped when dropped.
struct Panel {
    child: Child,
    addr: SocketAddr,
    log: Arc<Mutex<String>>,
}

impl Drop for Panel {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Panel {
    fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    fn request(&self, method: &str, path: &str, headers: &str, body: Option<&str>) -> Resp {
        request_with(self.addr, method, path, headers, body)
    }

    /// A change, as the panel's own page sends it.
    fn post(&self, path: &str, cookie: Option<&str>, body: &Value) -> Resp {
        let mut headers =
            format!("x-panel-request: 1\r\nOrigin: http://{}\r\nSec-Fetch-Site: same-origin\r\n", self.addr);
        if let Some(c) = cookie {
            headers += &format!("Cookie: mg_panel={c}\r\n");
        }
        self.request("POST", path, &headers, Some(&body.to_string()))
    }

    fn get(&self, path: &str, cookie: Option<&str>) -> Resp {
        let headers = cookie.map(|c| format!("Cookie: mg_panel={c}\r\n")).unwrap_or_default();
        self.request("GET", path, &headers, None)
    }

    /// A change that is asked first: sent, answered 409 with the question and the plan's token,
    /// then sent again with the token, as the page does after a yes.
    fn confirmed(&self, path: &str, cookie: &str, body: &Value) -> Resp {
        let ask = self.post(path, Some(cookie), body);
        assert_eq!(ask.status, 409, "{path}: {}", ask.body);
        let plan = ask.json()["error"]["plan"].as_str().expect("a plan's token").to_string();
        let mut body = body.clone();
        body["plan"] = json!(plan);
        self.post(path, Some(cookie), &body)
    }

    /// Logs in; the session id.
    fn login(&self) -> String {
        let resp = self.post("/api/login", None, &json!({"password": PASSWORD}));
        assert_eq!(resp.status, 200, "{}", resp.body);
        cookie_of(&resp).expect("a session cookie")
    }
}

fn header<'a>(resp: &'a Resp, name: &str) -> Option<&'a str> {
    resp.head.lines().find_map(|l| {
        let (n, v) = l.split_once(':')?;
        n.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

fn cookie_of(resp: &Resp) -> Option<String> {
    let set = header(resp, "set-cookie")?;
    let value = set.strip_prefix("mg_panel=")?.split(';').next()?;
    (!value.is_empty()).then(|| value.to_string())
}

/// `model-gateway web password` with the operator's config file `conf`; `input` on standard input.
fn set_password(conf: &Path, input: &str) -> (bool, String, String) {
    let mut child = operator_command()
        .args(["web", "password", "--config"])
        .arg(conf)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn web_command(conf: &Path, args: &[&str]) -> std::process::Output {
    operator_command().arg("web").args(args).arg("--config").arg(conf).stdin(Stdio::null()).output().unwrap()
}

fn start_panel(conf: &Path, args: &[&str]) -> Panel {
    let mut child = operator_command()
        .args(["web", "--listen", "127.0.0.1:0", "--config"])
        .arg(conf)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let log = Arc::new(Mutex::new(String::new()));
    let (tx, rx) = mpsc::channel();
    let sink = log.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if let Some(rest) = line.split("web panel listening on http://").nth(1) {
                let _ = tx.send(rest.split('/').next().unwrap_or("").to_string());
            }
            let mut log = sink.lock().unwrap();
            log.push_str(&line);
            log.push('\n');
        }
    });
    let addr = match rx.recv_timeout(Duration::from_secs(30)) {
        Ok(addr) => addr,
        Err(_) => panic!("the panel did not start: {}", log.lock().unwrap()),
    };
    Panel { child, addr: addr.parse().unwrap(), log }
}

/// A gateway with a keys file and a trusted proxy, and an operator's config file for the panel.
fn setup(extra_conf: &str) -> (support::Gateway, PathBuf, PathBuf) {
    let files = unique_dir();
    let (keys, state) = (files.join("keys.json"), files.join("state"));
    let gateway = support::Gateway::start(
        json!({"scenarios": [{"when": "Say hello", "steps": [{"text": "Hello."}]}]}),
        &["--keys", keys.to_str().unwrap(), "--state-dir", state.to_str().unwrap(), "--trusted-proxy", "127.0.0.2"],
        Some(KEY),
    );
    let conf = files.join("conf").join("operator.conf");
    std::fs::create_dir_all(conf.parent().unwrap()).unwrap();
    std::fs::write(&conf, format!("state-dir = {}\n{extra_conf}", state.display())).unwrap();
    (gateway, conf, files)
}

fn hello() -> Value {
    json!({"model": "haiku", "messages": [user("Say hello")]})
}

#[test]
fn the_panel_listens_only_where_it_should_and_needs_a_password() {
    let files = unique_dir();
    let conf = files.join("operator.conf");
    std::fs::write(&conf, "").unwrap();
    for (args, said) in [
        (&[][..], "give --listen"),
        (&["--listen", "0.0.0.0:0"][..], "every address"),
        (&["--listen", "[::]:0"][..], "every address"),
        (&["--listen", "8.8.8.8:18091"][..], "not a loopback or private address"),
        (&["--listen", "localhost"][..], "an address and a port"),
        (&["--listen", "127.0.0.1:0"][..], "web password"),
        (&["frobnicate"][..], "web takes"),
    ] {
        let out = web_command(&conf, args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains(said), "{args:?}: {err}");
    }
    // The password: never from the command line, checked, kept as a hash in a file of its own.
    let (ok, _, err) = set_password(&conf, "short\n");
    assert!(!ok && err.contains("at least 10"), "{err}");
    let (ok, out, err) = set_password(&conf, &format!("{PASSWORD}\n"));
    assert!(ok, "{err}");
    let file = files.join("web-password");
    assert!(out.contains(&file.display().to_string()), "{out}");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("argon2id") && !text.contains("horse"), "{text}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o077, 0);
    }
    // Every address takes --listen-any on purpose (and then starts).
    let out = web_command(&conf, &["--listen", "0.0.0.0:0", "--listen-any", "--allow-host", "bad host"]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("--allow-host takes"));
    // The unit: the options as given, the paths made absolute.
    let out = web_command(&conf, &["systemd-unit", "--listen", "192.168.1.3:18091", "--state-dir", "relative/state"]);
    let unit = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let exec = unit.lines().find(|l| l.starts_with("ExecStart=")).unwrap();
    assert!(
        exec.contains(" web --listen 192.168.1.3:18091 --state-dir ") && !exec.contains(" relative/state"),
        "{exec}"
    );
    assert!(unit.contains("WantedBy=default.target") && unit.contains("model-gateway web password"));
    let out = web_command(&conf, &["systemd-unit", "--listen", "0.0.0.0:18091"]);
    assert!(!out.status.success());
    let _ = std::fs::remove_dir_all(files);
}

#[test]
fn the_panel_logs_in_keeps_strangers_out_and_drives_the_gateway() {
    let (gateway, conf, files) = setup("");
    assert!(set_password(&conf, PASSWORD).0, "a password from a pipe, without a line end");
    let panel = start_panel(&conf, &["--session-idle", "3"]);

    // The page and its files, with the headers that keep it to itself.
    let page = panel.get("/", None);
    assert_eq!(page.status, 200);
    assert!(header(&page, "content-type").unwrap().starts_with("text/html"));
    assert!(page.body.contains("<script src=\"/app.js\" defer></script>") && !page.body.contains("<script>"));
    let csp = header(&page, "content-security-policy").unwrap();
    assert!(
        csp.contains("default-src 'none'")
            && csp.contains("script-src 'self'")
            && csp.contains("frame-ancestors 'none'")
    );
    assert!(!csp.contains("unsafe-inline"));
    for (name, value) in [
        ("x-frame-options", "DENY"),
        ("x-content-type-options", "nosniff"),
        ("cache-control", "no-store"),
        ("referrer-policy", "no-referrer"),
    ] {
        assert_eq!(header(&page, name), Some(value), "{name}");
    }
    for (path, kind) in [("/app.js", "text/javascript"), ("/app.css", "text/css"), ("/icon.svg", "image/svg+xml")] {
        let resp = panel.get(path, None);
        assert!(resp.status == 200 && header(&resp, "content-type").unwrap().starts_with(kind), "{path}");
        assert!(header(&resp, "content-security-policy").is_some());
    }
    assert_eq!(panel.get("/nope", None).status, 404);
    assert_eq!(panel.request("POST", "/", "", None).status, 405);

    // Nothing of the API without a session.
    let resp = panel.get("/api/status", None);
    assert_eq!((resp.status, resp.json()["error"]["kind"].as_str()), (401, Some("login")));
    assert_eq!(panel.get("/api/session", None).json(), json!({"logged_in": false}));
    assert_eq!(header(&resp, "cache-control"), Some("no-store"));

    // What another site, the tunnel or a stranger's name sends is refused.
    let login = json!({"password": PASSWORD}).to_string();
    let origin = format!("Origin: http://{}\r\n", panel.addr);
    for (headers, status) in [
        (origin.clone(), 403),                                                      // no x-panel-request
        ("x-panel-request: 1\r\n".to_string(), 403),                                // no Origin
        ("x-panel-request: 1\r\nOrigin: http://evil.example\r\n".to_string(), 403), // another site
        (format!("x-panel-request: 1\r\n{origin}Sec-Fetch-Site: cross-site\r\n"), 403), // the browser says so
        (format!("x-panel-request: 1\r\n{origin}CF-Connecting-IP: 203.0.113.9\r\n"), 403), // through Cloudflare
        (format!("x-panel-request: 1\r\n{origin}cf-ray: 8a1b2c3d4e5f-AMS\r\n"), 403),
        (format!("x-panel-request: 1\r\n{origin}CDN-Loop: cloudflare\r\n"), 403),
        ("x-panel-request: 1\r\nOrigin: http://evil.example\r\nHost: evil.example\r\n".to_string(), 421), // DNS rebinding
    ] {
        let resp = panel.request("POST", "/api/login", &headers, Some(&login));
        assert_eq!(resp.status, status, "{headers:?}: {}", resp.body);
        assert!(cookie_of(&resp).is_none());
    }
    assert_eq!(panel.request("GET", "/", "CF-Connecting-IP: 203.0.113.9\r\n", None).status, 403, "not even the page");
    assert_eq!(panel.request("GET", "/", "Host: gateway.example.org\r\n", None).status, 421);

    // A wrong password, then the right one: a cookie with its flags.
    let wrong = panel.post("/api/login", None, &json!({"password": "not the password"}));
    assert_eq!((wrong.status, cookie_of(&wrong)), (401, None));
    assert!(panel.post("/api/login", None, &json!({"password": PASSWORD, "extra": 1})).status == 400);
    let resp = panel.post("/api/login", None, &json!({"password": PASSWORD}));
    assert_eq!(resp.status, 200, "{}", resp.body);
    let set = header(&resp, "set-cookie").unwrap();
    for flag in ["HttpOnly", "SameSite=Strict", "Path=/"] {
        assert!(set.contains(flag), "{set}");
    }
    assert!(!set.contains("Secure") && !set.contains("Domain"), "plain http on the LAN: {set}");
    let id = cookie_of(&resp).unwrap();
    assert_eq!(id.len(), 64);
    assert!(panel.log().contains("web: wrong password from 127.0.0.1") && panel.log().contains("web: logged in from"));

    // The API: status, where it points, keys.
    let status = panel.get("/api/status", Some(&id)).json();
    assert_eq!(status["conn"], "up");
    assert_eq!(status["gateway"]["pid"], gateway.pid());
    assert_eq!(status["gateway"]["public"]["trusted_proxies"], json!(["127.0.0.2"]));
    let location = panel.get("/api/location", Some(&id)).json();
    assert!(location["remote"].is_null() && location["state_dir"].as_str().unwrap().ends_with("state"));
    let made = panel.post("/api/keys", Some(&id), &json!({"label": "tablet", "max_runs": 1, "routes": ["chat"]}));
    assert_eq!(made.status, 200, "{}", made.body);
    let key = made.json()["key"].as_str().unwrap().to_string();
    assert_eq!(gateway.chat(Some(&key), &hello()).status, 200);
    let keys = panel.get("/api/keys", Some(&id));
    assert!(keys.body.contains("tablet") && !keys.body.contains(&key), "a key is shown once");
    assert_eq!(panel.post("/api/keys", Some(&id), &json!({"label": "x", "hash": "y"})).status, 400);
    // Revoke: asked first (409 with the question), then done.
    let ask = panel.post("/api/keys/revoke", Some(&id), &json!({"name": "tablet"}));
    assert_eq!(ask.status, 409);
    assert_eq!(ask.json()["error"]["kind"], "confirm");
    assert!(ask.json()["error"]["message"].as_str().unwrap().starts_with("Revoke the key tablet ("));
    assert_eq!(gateway.chat(Some(&key), &hello()).status, 200, "asking changed nothing");
    // `confirm` alone is never enough: only the plan's token does it.
    let not_yet = panel.post("/api/keys/revoke", Some(&id), &json!({"name": "tablet", "confirm": true}));
    assert_eq!(not_yet.status, 409);
    assert_eq!(gateway.chat(Some(&key), &hello()).status, 200);
    let plan = ask.json()["error"]["plan"].as_str().unwrap().to_string();
    let done = panel.post("/api/keys/revoke", Some(&id), &json!({"name": "tablet", "plan": plan}));
    assert_eq!(done.status, 200, "{}", done.body);
    assert_eq!(gateway.chat(Some(&key), &hello()).status, 401);
    assert!(
        panel.log().contains("web: a key was made (tablet)") && panel.log().contains("web: the key tablet was revoked")
    );

    // The public switch, the runs, usage, the log.
    let off = panel.confirmed("/api/public", &id, &json!({"on": false, "cancel_public": true}));
    assert_eq!((off.status, off.json()["public"]["on"].as_bool()), (200, Some(false)));
    // On is asked as well: it exposes the gateway through the tunnel again.
    let ask = panel.post("/api/public", Some(&id), &json!({"on": true}));
    assert_eq!(ask.status, 409);
    assert!(ask.json()["error"]["message"].as_str().unwrap().starts_with("Switch public access on?"));
    assert_eq!(panel.confirmed("/api/public", &id, &json!({"on": true})).json()["public"]["on"], true);
    // Nothing waits and no such run: nothing to ask about.
    assert_eq!(panel.post("/api/runs/end", Some(&id), &json!({})).status, 400);
    assert_eq!(panel.post("/api/runs/cancel", Some(&id), &json!({"id": "00000000"})).status, 400);
    let usage = panel.get("/api/usage?days=1", Some(&id)).json();
    assert!(usage["live"] == true && usage["total"]["requests"].as_u64().unwrap() >= 2, "{usage}");
    assert!(panel.get("/api/log?after=0", Some(&id)).json()["lines"].as_array().unwrap().len() > 2);
    assert_eq!(panel.get("/api/recent", Some(&id)).json()["configured"], true);
    // Cloudflare is not set up for this panel: said as that.
    let fw = panel.get("/api/firewall", Some(&id));
    assert_eq!((fw.status, fw.json()["error"]["kind"].as_str()), (422, Some("not_set_up")));
    assert_eq!(panel.get("/api/nothing", Some(&id)).status, 404);
    // A body larger than the panel takes.
    let big = json!({"label": "x".repeat(20_000)});
    assert_eq!(panel.post("/api/keys", Some(&id), &big).status, 413);

    // A second session; a password change ends it, and keeps the one that changed it.
    let other = panel.login();
    let bad = panel.post(
        "/api/password",
        Some(&id),
        &json!({"current": "wrong wrong wrong", "new": "another long password"}),
    );
    assert_eq!(bad.status, 400);
    let short = panel.post("/api/password", Some(&id), &json!({"current": PASSWORD, "new": "short"}));
    assert_eq!(short.status, 400);
    let changed = panel.post("/api/password", Some(&id), &json!({"current": PASSWORD, "new": "another long password"}));
    assert_eq!(changed.status, 200, "{}", changed.body);
    assert_eq!(panel.get("/api/status", Some(&other)).status, 401);
    assert_eq!(panel.get("/api/status", Some(&id)).status, 200);
    let again = panel.post("/api/password", Some(&id), &json!({"current": "another long password", "new": PASSWORD}));
    assert_eq!(again.status, 200);

    // Logout ends the session and clears the cookie.
    let out = panel.post("/api/logout", Some(&id), &json!({}));
    assert!(header(&out, "set-cookie").unwrap().contains("Max-Age=0"));
    assert_eq!(panel.get("/api/status", Some(&id)).status, 401);
    // A session not used for longer than --session-idle ends.
    let idle = panel.login();
    assert_eq!(panel.get("/api/status", Some(&idle)).status, 200);
    std::thread::sleep(Duration::from_millis(3500));
    assert_eq!(panel.get("/api/status", Some(&idle)).status, 401);

    // Guessing: after five wrong passwords the address is locked out, the right one included.
    for _ in 0..5 {
        assert_eq!(panel.post("/api/login", None, &json!({"password": "guess guess guess"})).status, 401);
    }
    let locked = panel.post("/api/login", None, &json!({"password": PASSWORD}));
    assert_eq!((locked.status, locked.json()["error"]["kind"].as_str()), (429, Some("locked")));
    assert!(cookie_of(&locked).is_none());
    assert!(panel.log().contains("locked out for 300 s"));
    drop(panel);
    let _ = std::fs::remove_dir_all(files);
}

#[test]
fn the_panel_changes_the_lists_and_access_at_cloudflare() {
    if !cf::has_curl() {
        eprintln!("no curl on this machine: the panel's Cloudflare calls are not tested here");
        return;
    }
    let zone = FakeZone::with(vec![cf::other_rule()]);
    let served = cf::serve(zone.clone());
    let files0 = unique_dir();
    let token = files0.join("cf-token");
    model_gateway::keys::write_private(&token, format!("{}\n", cf::TOKEN).as_bytes()).unwrap();
    let extra = format!(
        "cloudflare-zone = {}\ncloudflare-host = {}\ncloudflare-account = {}\ncloudflare-api = {}\ncloudflare-token-file = {}\n",
        cf::ZONE,
        cf::HOST,
        cf::ACCOUNT,
        served.base(),
        token.display()
    );
    let (gateway, conf, files) = setup(&extra);
    assert!(set_password(&conf, PASSWORD).0);
    let panel = start_panel(&conf, &[]);
    let id = panel.login();
    let fw = panel.get("/api/firewall", Some(&id)).json();
    assert_eq!(
        (fw["block"]["state"].as_str(), fw["allow"]["state"].as_str(), fw["other_rules"].as_u64()),
        (Some("none"), Some("none"), Some(1))
    );
    // Block and allow: asked with the exact change, then done, then read back.
    let ask = panel.post("/api/firewall", Some(&id), &json!({"list": "allow", "address": "203.0.113.9", "add": true}));
    assert_eq!(ask.status, 409);
    assert!(ask.json()["error"]["message"].as_str().unwrap().contains("refuse every other address"));
    assert!(zone.allow_rule().is_none());
    let warnings = ask.json()["error"]["warnings"].clone();
    assert!(warnings[0].as_str().unwrap().contains("will be refused at Cloudflare"), "{warnings}");
    let done = panel.confirmed("/api/firewall", &id, &json!({"list": "allow", "address": "203.0.113.9", "add": true}));
    assert_eq!(done.status, 200, "{}", done.body);
    assert_eq!(done.json()["allow"]["addresses"], json!(["203.0.113.9"]));
    let done = panel.confirmed("/api/firewall", &id, &json!({"list": "block", "address": "198.51.100.4", "add": true}));
    assert_eq!(done.json()["block"]["addresses"], json!(["198.51.100.4"]));
    assert_eq!(panel.post("/api/firewall", Some(&id), &json!({"list": "nope", "address": "1.2.3.4"})).status, 400);
    assert_eq!(
        panel.post("/api/firewall", Some(&id), &json!({"list": "block", "address": "example.org", "add": true})).status,
        400
    );
    for (list, address) in [("allow", "203.0.113.9"), ("block", "198.51.100.4")] {
        let done = panel.confirmed("/api/firewall", &id, &json!({"list": list, "address": address, "add": false}));
        assert_eq!(done.status, 200);
    }
    assert_eq!(zone.rules(), [cf::other_rule()]);
    // Cloudflare Access: shown, and an application's policies set after the question.
    let access = panel.get("/api/access", Some(&id)).json();
    assert_eq!(access["apps"][0]["name"], "kweb-bridge api");
    assert_eq!(access["policies"].as_array().unwrap().len(), 3);
    let ask = panel.post("/api/access", Some(&id), &json!({"policies": ["ips", "everyone"]}));
    assert_eq!(ask.status, 409);
    let warnings = ask.json()["error"]["warnings"].to_string();
    assert!(warnings.contains("includes everyone"), "{warnings}");
    assert!(!ask.json()["error"]["message"].as_str().unwrap().contains("WARNING"));
    let done = panel.confirmed("/api/access", &id, &json!({"app": cf::APP, "policies": [cf::IPS, cf::EVERYONE]}));
    assert_eq!(done.status, 200, "{}", done.body);
    let backup = done.json()["backup"].as_str().unwrap().to_string();
    assert!(Path::new(&backup).starts_with(conf.parent().unwrap()), "beside operator.conf: {backup}");
    assert_eq!(zone.app(cf::APP).unwrap()["policies"].as_array().unwrap().len(), 2);
    assert_eq!(panel.post("/api/access", Some(&id), &json!({"policies": [], "confirm": true})).status, 400);
    assert!(!zone
        .seen()
        .iter()
        .any(|r| r.starts_with("PUT zones") || r.starts_with("POST accounts") || r.starts_with("DELETE accounts")));
    assert!(panel.log().contains("web: the Access application's policies were changed"));
    drop(panel);
    drop(gateway);
    let _ = std::fs::remove_dir_all(files);
    let _ = std::fs::remove_dir_all(files0);
}

/// A change as the page sends it, on a connection of its own; none when the panel did not take
/// the connection.
fn try_post(addr: SocketAddr, path: &str, body: &Value) -> Option<u16> {
    use std::io::Read;
    let mut stream = std::net::TcpStream::connect(addr).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(30))).ok()?;
    let body = body.to_string();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nx-panel-request: 1\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let status = parse_response(&raw).status;
    (status != 0).then_some(status)
}

#[test]
fn guessing_at_the_same_moment_locks_out_after_five_and_then_everyone_waits() {
    let (gateway, conf, files) = setup("");
    assert!(set_password(&conf, PASSWORD).0);
    let panel = start_panel(&conf, &[]);
    // Sixteen wrong passwords at once from one address: five are checked, the rest refused unchecked.
    // (One address may hold six connections at once, as a browser does; a request that finds no
    // place is sent again.)
    let attempt = || -> u16 {
        loop {
            if let Some(status) = try_post(panel.addr, "/api/login", &json!({"password": "guess guess guess"})) {
                return status;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    };
    let statuses: Vec<u16> = std::thread::scope(|scope| {
        let all: Vec<_> = (0..16).map(|_| scope.spawn(attempt)).collect();
        all.into_iter().map(|t| t.join().unwrap()).collect()
    });
    assert_eq!(statuses.iter().filter(|s| **s == 401).count(), 5, "{statuses:?}");
    assert_eq!(statuses.iter().filter(|s| **s == 429).count(), 11, "{statuses:?}");
    let locked = panel.post("/api/login", None, &json!({"password": PASSWORD}));
    assert_eq!((locked.status, locked.json()["error"]["kind"].as_str()), (429, Some("locked")));
    // Five more from another address make ten wrong passwords in the last minute: every login
    // waits, from any address, the right password included.
    let login = |source: &str, password: &str| {
        let headers = format!("x-panel-request: 1\r\nOrigin: http://{}\r\n", panel.addr);
        from(source, panel.addr, "POST", "/api/login", &headers, Some(&json!({"password": password}).to_string()))
    };
    for _ in 0..5 {
        assert_eq!(login("127.0.0.2", "guess guess guess").status, 401);
    }
    let busy = login("127.0.0.3", PASSWORD);
    assert_eq!(busy.status, 429, "{}", busy.body);
    assert!(busy.body.contains("from any address"), "{}", busy.body);
    drop(panel);
    drop(gateway);
    let _ = std::fs::remove_dir_all(files);
}

#[test]
fn a_session_is_its_address_s_alone_polls_do_not_keep_it_and_two_cookies_are_none() {
    let (gateway, conf, files) = setup("");
    assert!(set_password(&conf, PASSWORD).0);
    let panel = start_panel(&conf, &["--session-idle", "2"]);
    let id = panel.login();
    let cookie = format!("Cookie: mg_panel={id}\r\n");
    // The cookie from another address of this machine: no session; from its own: still one.
    let other = from("127.0.0.2", panel.addr, "GET", "/api/status", &cookie, None);
    assert_eq!(other.status, 401, "{}", other.body);
    assert_eq!(panel.get("/api/status", Some(&id)).status, 200);
    // Two cookies of the panel's name: no session.
    let two = format!("Cookie: mg_panel={id}; mg_panel={id}\r\n");
    assert_eq!(panel.request("GET", "/api/status", &two, None).status, 401);
    assert_eq!(panel.request("GET", "/api/status", &format!("{cookie}{cookie}"), None).status, 401);
    // The page's polls do not keep it alive: after two seconds of polls alone it has ended.
    let poll = format!("{cookie}x-panel-poll: 1\r\n");
    let started = std::time::Instant::now();
    while started.elapsed() < Duration::from_millis(1500) {
        assert_eq!(panel.request("GET", "/api/status", &poll, None).status, 200);
        std::thread::sleep(Duration::from_millis(300));
    }
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(panel.request("GET", "/api/status", &poll, None).status, 401);
    drop(panel);
    drop(gateway);
    let _ = std::fs::remove_dir_all(files);
}

#[test]
fn one_host_one_target_and_a_few_connections_per_address() {
    use std::io::Read;
    let (gateway, conf, files) = setup("");
    assert!(set_password(&conf, PASSWORD).0);
    let panel = start_panel(&conf, &[]);
    // Two Host headers, or a request target that names another host: refused.
    let two = format!("Host: {0}\r\nHost: {0}\r\n", panel.addr);
    assert_eq!(panel.request("GET", "/api/session", &two, None).status, 400);
    assert_eq!(panel.request("GET", "http://evil.example/api/session", "", None).status, 400);
    assert_eq!(panel.request("GET", &format!("http://{}/api/session", panel.addr), "", None).status, 200);
    // Six connections from one address that never send a request: a seventh is closed at once,
    // and another address is still served.
    let idle: Vec<std::net::TcpStream> = (0..6).map(|_| std::net::TcpStream::connect(panel.addr).unwrap()).collect();
    std::thread::sleep(Duration::from_millis(300));
    let mut seventh = std::net::TcpStream::connect(panel.addr).unwrap();
    seventh.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut buf = [0u8; 16];
    let closed = matches!(seventh.read(&mut buf), Ok(0) | Err(_));
    assert!(closed, "the seventh connection from one address is not taken");
    assert_eq!(from("127.0.0.2", panel.addr, "GET", "/api/session", "", None).status, 200);
    // A connection that sends no headers is closed after some 5 s.
    let mut slow = idle.into_iter().next().unwrap();
    slow.set_read_timeout(Some(Duration::from_secs(9))).unwrap();
    let started = std::time::Instant::now();
    let _ = slow.read(&mut buf);
    assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
    drop(panel);
    drop(gateway);
    let _ = std::fs::remove_dir_all(files);
}

#[test]
fn the_panel_changes_and_saves_the_limits_and_edits_a_keys_limits() {
    let files = unique_dir();
    let (keys, state, gwconf) = (files.join("keys.json"), files.join("state"), files.join("gateway.conf"));
    std::fs::write(&gwconf, "# the gateway's own options\nmax-runs = 4\n").unwrap();
    let gateway = support::Gateway::start(
        json!({"scenarios": [{"when": "Say hello", "steps": [{"text": "Hello."}]}]}),
        &[
            "--keys",
            keys.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--config",
            gwconf.to_str().unwrap(),
        ],
        Some(KEY),
    );
    let conf = files.join("conf").join("operator.conf");
    std::fs::create_dir_all(conf.parent().unwrap()).unwrap();
    std::fs::write(&conf, format!("state-dir = {}\n", state.display())).unwrap();
    assert!(set_password(&conf, PASSWORD).0);
    let panel = start_panel(&conf, &[]);
    let id = panel.login();

    // The page has the Limits view and the key's Edit dialog.
    let page = panel.get("/", None);
    assert!(page.body.contains("data-view=\"limits\"") && page.body.contains("id=\"key-edit\""));
    assert!(panel.get("/app.js", None).body.contains("/api/limits/save"));

    let view = panel.get("/api/limits", Some(&id));
    assert_eq!(view.status, 200, "{}", view.body);
    let v = view.json();
    assert!(v["config_file"].as_str().unwrap().ends_with("gateway.conf"));
    let runs = v["limits"].as_array().unwrap().iter().find(|l| l["name"] == "max-runs").unwrap().clone();
    assert_eq!(
        (runs["value"].as_str(), runs["live"].as_bool(), runs["kind"].as_str()),
        (Some("4"), Some(true), Some("number"))
    );

    // Asked first, then done and saved.
    let ask = panel.post("/api/limits", Some(&id), &json!({"name": "max-runs", "value": "5", "save": true}));
    assert_eq!(ask.status, 409, "{}", ask.body);
    assert!(ask.json()["error"]["message"].as_str().unwrap().contains("from 4 runs to 5 runs"));
    let done = panel.confirmed("/api/limits", &id, &json!({"name": "max-runs", "value": "5", "save": true}));
    assert_eq!(done.status, 200, "{}", done.body);
    assert!(done.json()["saved_to"].as_str().unwrap().ends_with("gateway.conf"));
    assert!(std::fs::read_to_string(&gwconf).unwrap().starts_with("# the gateway's own options\nmax-runs = 5\n"));
    let saved = panel.confirmed("/api/limits/save", &id, &json!({}));
    assert_eq!(saved.status, 200, "{}", saved.body);
    let bad = panel.post("/api/limits", Some(&id), &json!({"name": "max-runs", "value": "lots"}));
    assert_eq!(bad.status, 400);
    assert!(panel.log().contains("web: max-runs was set to 5 and saved"));

    // A key's limits.
    let made = panel.post("/api/keys", Some(&id), &json!({"label": "phone","claude_mode":"cli"}));
    assert_eq!(made.status, 200);
    let key = made.json()["key"].as_str().unwrap().to_string();
    let invalid = panel.post("/api/keys/update", Some(&id), &json!({"name":"phone","claude_mode":"other"}));
    assert_eq!(invalid.status, 400);
    let body = json!({"name": "phone", "max_runs": 2, "models": ["haiku"], "routes": null, "never_expires": true,"claude_mode":"json"});
    let edited = panel.confirmed("/api/keys/update", &id, &body);
    assert_eq!(edited.status, 200, "{}", edited.body);
    let list = panel.get("/api/keys", Some(&id)).json();
    let k = list["keys"].as_array().unwrap().iter().find(|k| k["label"] == "phone").unwrap().clone();
    assert_eq!(k["limits"], "max 2 runs; models haiku; Claude json");
    assert_eq!(k["claude_mode"], "json");
    assert_eq!(gateway.chat(Some(&key), &json!({"model": "haiku", "messages": [user("Say hello")]})).status, 200);
    let unknown = panel.post("/api/keys/update", Some(&id), &json!({"name": "phone", "hash": "x"}));
    assert_eq!(unknown.status, 400);
    drop(panel);
    let _ = std::fs::remove_dir_all(files);
}
