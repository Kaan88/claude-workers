//! Screenshots of every page and dialog, painted without a window, against a live test setup:
//! the real gateway (`model-gateway.exe` with `fake-claude.exe` as its CLI, as the server's
//! integration tests run it) and Cloudflare played by the tests' own zone
//! (`examples/shots/cf.rs`, served on 127.0.0.1). The setup checks use this example itself as
//! the SSH process. No live SSH server or Cloudflare account is contacted. APPDATA and
//! LOCALAPPDATA point into the work folder before the app starts.
//!
//! ```text
//! cargo run --locked --example shots -- <shots dir> <work dir> <folder of model-gateway.exe and fake-claude.exe> [--live <app exe> <seconds>]
//! ```
//!
//! `--live` also starts the real app on the same setup for that many seconds (in the
//! background: `MDSHARED_BACKGROUND=1`) and checks that it is still running when it is closed.
//!
//! `--pages <shots dir> <isolated work dir>` paints the local pages and dialogs using supplied
//! fixture records. It does not start SSH, OpenCode, a bridge, or an inference client.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use mdshared_text::Bitmap;
use mdshared_ui::gfx::{Gfx, Painter};
use mdshared_ui::settings::Value;
use mdshared_ui::theme::{DARK, LIGHT};
use model_gateway_desktop::app::{Act, App, Dialog, FieldId, Page};
use model_gateway_desktop::settings;
use model_gateway_desktop::setup::{Check, CommandId, Outcome as RunOutcome, RunEvent};
use model_gateway_desktop::work::{self, Done};

#[allow(dead_code)]
#[path = "shots/cf.rs"]
mod cf;
#[path = "shots/studio.rs"]
mod studio_shots;

const W: f32 = 1240.0;
const H: f32 = 820.0;
const UNNAMED: &str = "mg-test-unnamed-key-0123456789abcdef";

struct Gateway {
    child: Child,
    addr: SocketAddr,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_gateway(bins: &Path, work: &Path) -> Gateway {
    let dir = work.join("gateway");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        work.join("gateway.conf"),
        "# the gateway's own options
run-timeout = 10800
followup-timeout = 1800
max-system = 2097152
",
    )
    .unwrap();
    let script = serde_json::json!({"scenarios": [
        {"when": "Say hello", "steps": [{"text": "Hello."}]},
        {"when": "Think long", "steps": [{"hang_ms": 600000}]},
        {"when": "Find my invoices", "steps": [{"tools": [{"name": "search_mail", "input": {"query": "invoices"}}]}, {"echo": true}]},
    ]});
    std::fs::write(dir.join("script.json"), script.to_string()).unwrap();
    let mut child = Command::new(bins.join("model-gateway.exe"))
        .args(["--port", "0", "--claude"])
        .arg(bins.join("fake-claude.exe"))
        .arg("--keys")
        .arg(work.join("appdata").join("model-gateway").join("keys.json"))
        .arg("--state-dir")
        .arg(work.join("state"))
        .args(["--trusted-proxy", "127.0.0.1", "--client-ip-header", "cf-connecting-ip", "--max-runs", "4"])
        // Its own config file, which the Limits page saves to; --max-runs above is a flag that wins.
        .arg("--config")
        .arg(work.join("gateway.conf"))
        .env("CLAUDE_CONFIG_DIR", &dir)
        .env("CODEX_HOME", &dir)
        .env("ANTHROPIC_API_KEY", "sk-ant-test-not-real")
        .env("MODEL_GATEWAY_KEY", UNNAMED)
        .env_remove(model_gateway::cloudflare::TOKEN_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("model-gateway.exe starts");
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if let Some(rest) = line.split("listening on http://").nth(1) {
                let _ = tx.send(rest.split('/').next().unwrap_or("").to_string());
            }
        }
    });
    let addr = rx.recv_timeout(Duration::from_secs(30)).expect("the gateway started");
    Gateway { child, addr: addr.parse().unwrap() }
}

/// One request; the status and the body. `wait`: read the answer (else the connection is left
/// open on a thread, for a run that goes on).
fn request(addr: SocketAddr, headers: &str, body: &str, wait: bool) -> Option<(u16, String)> {
    let mut stream = TcpStream::connect(addr).ok()?;
    let req = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).ok()?;
    if !wait {
        std::thread::spawn(move || {
            let mut sink = Vec::new();
            let _ = stream.read_to_end(&mut sink);
        });
        return None;
    }
    stream.set_read_timeout(Some(Duration::from_secs(60))).ok()?;
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    Some((status, text))
}

fn chat(prompt: &str, tools: bool) -> String {
    let mut body = serde_json::json!({"model": "haiku", "messages": [{"role": "user", "content": prompt}]});
    if tools {
        body["tools"] = serde_json::json!([{"type": "function", "function": {"name": "search_mail",
            "description": "Search the mail", "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}}}]);
    }
    body.to_string()
}

/// Runs every job the app asked for, as the window would on its threads, until none is left.
fn settle(app: &mut App) {
    for _ in 0..20 {
        let jobs = app.take_jobs();
        if jobs.is_empty() {
            return;
        }
        for o in jobs {
            let result = work::run(&o.gateway, &o.job);
            app.now = Instant::now();
            app.done(Done { gen: o.gen, origin: o.origin, job: o.job, result });
        }
    }
}

fn shot(app: &mut App, dir: &Path, name: &str) {
    shot_sized(app, dir, name, W, H);
}

fn shot_sized(app: &mut App, dir: &Path, name: &str, w: f32, h: f32) {
    let mut gfx = Gfx::new();
    let mut bmp = Bitmap::new(w as u32, h as u32);
    // The first paint measures the page, so the second has its scroll right.
    for _ in 0..2 {
        let mut p = Painter::new(&mut bmp, &mut gfx, 1.0);
        app.paint(&mut p, w, h, true, false);
    }
    bmp.write_png(&dir.join(format!("{name}.png"))).unwrap();
    println!("wrote {name}.png");
}

fn scroll_to_setup_check(app: &mut App, check: Check) {
    let mut gfx = Gfx::new();
    let mut bmp = Bitmap::new(W as u32, H as u32);
    loop {
        let mut p = Painter::new(&mut bmp, &mut gfx, 1.0);
        app.paint(&mut p, W, H, true, false);
        if let Some((rect, _)) = app.hits.iter().find(|(_, act)| *act == Act::SetupCheck(check)) {
            app.wheel(120.0 - rect.y);
            break;
        }
        let at = app.scroll[Page::Setup.index()];
        app.wheel(-480.0);
        assert!(app.scroll[Page::Setup.index()] > at, "Setup check {check:?} is missing");
    }
}

const SETUP_SERVER: &str = "operator@192.168.1.3";
const SETUP_KEY: &str = "C:\\SSH keys\\gateway";
const SETUP_BINARY: &str = "/home/operator/.local/bin/model-gateway";
const SETUP_URL: &str = "http://192.168.1.3:18100/v1";

/// OpenSSH's replacement for this fixture. The connection check still speaks the
/// gateway's real stdio protocol, using an empty state directory to simulate a stopped service.
fn setup_ssh(args: &[String]) -> i32 {
    assert_eq!(
        &args[..11],
        [
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "Port=2222",
            "-i",
            SETUP_KEY,
            "-o",
            "ConnectTimeout=15",
            "--",
            SETUP_SERVER
        ]
    );
    match &args[11..] {
        [command] if command.contains(" setup-run ") => setup_run_fixture(command),
        [command] if command.starts_with("bash -c ") && command.contains("label installed") => {
            assert!(!command.contains("daemon-reload"));
            println!("{} {}", "a".repeat(64), "b".repeat(64));
            println!("--- installed\n+++ proposed\n@@ -2,3 +2,3 @@\n [Service]\n-RestartSec=17\n+RestartSec=5\n NoNewPrivileges=yes");
            0
        }
        [binary, admin] if binary == SETUP_BINARY && admin == "admin-stdio" => {
            let status = Command::new(std::env::var_os("SHOTS_SETUP_GATEWAY").unwrap())
                .arg("admin-stdio")
                .arg("--state-dir")
                .arg(std::env::var_os("SHOTS_SETUP_STATE").unwrap())
                .status()
                .unwrap();
            status.code().unwrap_or(1)
        }
        [command] if command == &format!("{SETUP_BINARY} --version") => {
            println!("model-gateway 0.1.0");
            0
        }
        [command] if command.starts_with("test -f ") => {
            assert_eq!(command, &format!(
                "test -f ~/.config/model-gateway/keys.json || exit 3; {SETUP_BINARY} keys list --local --keys ~/.config/model-gateway/keys.json --json"
            ));
            if std::env::var_os("SHOTS_SETUP_READY").is_some() {
                println!(r#"[{{"label":"opencode","expires":null,"revoked":null}},{{"label":"other"}}]"#);
                0
            } else {
                3
            }
        }
        [command] if command.starts_with("systemctl --user is-active model-gateway; ") => {
            assert!(command.ends_with("'http://192.168.1.3:18100/health'"));
            if std::env::var_os("SHOTS_SETUP_READY").is_some() {
                println!("active\n204");
            } else {
                println!("inactive\n503");
            }
            0
        }
        command => panic!("Unexpected setup command: {command:?}"),
    }
}

fn setup_run_fixture(command: &str) -> i32 {
    let mut input = BufReader::new(std::io::stdin().lock());
    let before_ready = std::env::var_os("SHOTS_BEFORE_READY").map(PathBuf::from);
    if let Some(gate) = &before_ready {
        println!("Waiting for the SSH supervisor");
        std::io::stdout().flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        while !gate.is_file() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(gate.is_file());
    }
    println!("model-gateway-setup-ready");
    std::io::stdout().flush().unwrap();
    let mut start = String::new();
    input.read_line(&mut start).unwrap();
    if before_ready.is_some() {
        assert!(start.is_empty(), "Stop before ready must never send start");
        return 130;
    }
    assert_eq!(start.trim(), "start");
    assert!(command.contains("setsid sh -c"));
    if command.contains("uname -sm") {
        println!("Linux x86_64");
        std::io::stdout().flush().unwrap();
        if std::env::var_os("SHOTS_RUN_STOP").is_some() {
            let mut unused = Vec::new();
            input.read_to_end(&mut unused).unwrap();
            return 130;
        }
        if std::env::var_os("SHOTS_RUN_FAILURE").is_some() {
            eprintln!("Claude CLI was not found on the server.");
            return 17;
        }
        if let Some(gate) = std::env::var_os("SHOTS_RUN_GATE").map(PathBuf::from) {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !gate.is_file() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(gate.is_file(), "the running frame was captured before completion");
        }
        println!("/home/operator/.local/bin/claude");
    } else if command.contains("cargo build --release --locked") {
        assert!(command.contains(".local/share/model-gateway/claude-workers"));
        assert!(command.contains("pull --ff-only origin"));
        assert!(command.contains("model-gateway.bak"));
        println!("Already up to date.");
        println!("   Compiling model-gateway");
        println!("    Finished release profile");
        println!("Installed ~/.local/bin/model-gateway");
    } else if command.contains("keys new opencode") {
        let key = fixture_key();
        eprintln!("This diagnostic must stay private: {key}");
        println!("{key}\nThis is the key for opencode.");
    } else if command.contains("systemd-unit") {
        assert!(command.contains(&"a".repeat(64)) && command.contains(&"b".repeat(64)));
        assert!(command.contains("restart"));
        println!("Previous unit backed up.");
        println!("Service restarted.");
    } else {
        panic!("Unexpected setup run");
    }
    0
}

fn fixture_key() -> String {
    format!("kweb_1234abcd_{}", "a".repeat(64))
}

fn spawn_setup_run(app: &mut App) -> (u64, mpsc::Receiver<RunEvent>) {
    let [task] = app.take_setup_runs().try_into().ok().expect("one setup run");
    let serial = task.serial;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        task.run(|event| tx.send(event).unwrap());
    });
    (serial, rx)
}

fn finish_setup_run(app: &mut App, serial: u64, rx: mpsc::Receiver<RunEvent>, expected: RunOutcome) {
    loop {
        let event = rx.recv_timeout(Duration::from_secs(20)).expect("setup run sent an update");
        if let RunEvent::Finished(result) = &event {
            assert_eq!(result.outcome, expected);
            app.setup_run_event(serial, event);
            return;
        }
        app.setup_run_event(serial, event);
    }
}

fn setup_run_shots(app: &mut App, dir: &Path, work_dir: &Path) {
    app.wheel(f32::INFINITY);
    app.wheel_rail(5000.0);
    let gate = work_dir.join("showed-streaming");
    std::env::set_var("SHOTS_RUN_GATE", &gate);
    app.activate(Act::SetupRun(CommandId::Requirements));
    let (serial, rx) = spawn_setup_run(app);
    let event = rx.recv_timeout(Duration::from_secs(10)).expect("streaming before exit");
    assert!(matches!(&event, RunEvent::Lines(lines) if lines == &["Linux x86_64"]));
    app.setup_run_event(serial, event);
    shot(app, dir, "17-setup-run-streaming");
    std::fs::write(gate, "").unwrap();
    std::env::remove_var("SHOTS_RUN_GATE");
    finish_setup_run(app, serial, rx, RunOutcome::Exit(0));
    shot(app, dir, "17-setup-run-success");
    shot_sized(app, dir, "17-setup-run-minimum-success", 880.0, 560.0);
    assert!(app.hits.iter().any(|(_, act)| *act == Act::SetupToggleOutput(CommandId::Requirements)));
    app.activate(Act::SetupToggleOutput(CommandId::Requirements));
    shot(app, dir, "17-setup-run-collapsed");

    std::env::set_var("SHOTS_RUN_FAILURE", "1");
    app.activate(Act::SetupRun(CommandId::Requirements));
    let (serial, rx) = spawn_setup_run(app);
    finish_setup_run(app, serial, rx, RunOutcome::Exit(17));
    std::env::remove_var("SHOTS_RUN_FAILURE");
    shot(app, dir, "17-setup-run-failed");

    std::env::set_var("SHOTS_RUN_STOP", "1");
    app.activate(Act::SetupRun(CommandId::Requirements));
    let (serial, rx) = spawn_setup_run(app);
    let event = rx.recv_timeout(Duration::from_secs(10)).expect("streaming before Stop");
    assert!(matches!(event, RunEvent::Lines(_)));
    app.setup_run_event(serial, event);
    app.activate(Act::SetupStop(CommandId::Requirements));
    finish_setup_run(app, serial, rx, RunOutcome::Stopped);
    std::env::remove_var("SHOTS_RUN_STOP");

    shot(app, dir, "17-setup-run-stopped");

    let ready_gate = work_dir.join("stop-before-ready");
    std::env::set_var("SHOTS_BEFORE_READY", &ready_gate);
    app.activate(Act::SetupRun(CommandId::Requirements));
    let (serial, rx) = spawn_setup_run(app);
    let event = rx.recv_timeout(Duration::from_secs(10)).expect("SSH reached the ready gate");
    assert!(matches!(&event, RunEvent::Lines(lines) if lines == &["Waiting for the SSH supervisor"]));
    app.setup_run_event(serial, event);
    app.activate(Act::SetupStop(CommandId::Requirements));
    std::fs::write(ready_gate, "").unwrap();
    finish_setup_run(app, serial, rx, RunOutcome::Stopped);
    std::env::remove_var("SHOTS_BEFORE_READY");

    app.wheel(-350.0);
    app.activate(Act::SetupRun(CommandId::Install));
    assert!(matches!(&app.dialog, Some(Dialog::SetupConfirm(request)) if request.remote.host == SETUP_SERVER));
    assert!(app.take_setup_runs().is_empty(), "a changing command waits for confirmation");
    shot(app, dir, "17-setup-run-confirm");
    shot_sized(app, dir, "17-setup-run-minimum-confirm", 880.0, 560.0);
    app.activate(Act::DialogNo);
    assert!(app.take_setup_runs().is_empty(), "Cancel leaves the server alone");
    app.activate(Act::SetupRun(CommandId::Install));
    app.activate(Act::DialogYes);
    app.activate(Act::SetupRun(CommandId::Key));
    assert!(app.dialog.is_none(), "the same host already has a changing run");
    let (serial, rx) = spawn_setup_run(app);
    finish_setup_run(app, serial, rx, RunOutcome::Exit(0));
    let [check] = app.take_jobs().try_into().ok().expect("successful install queued the binary check");
    assert!(matches!(check.origin, work::Origin::Setup { check: Check::Binary, .. }));
    let result = work::run(&check.gateway, &check.job);
    app.done(Done { gen: check.gen, origin: check.origin, job: check.job, result });

    app.activate(Act::SetupRun(CommandId::Key));
    app.activate(Act::DialogYes);
    let (serial, rx) = spawn_setup_run(app);
    let event = rx.recv_timeout(Duration::from_secs(10)).expect("private key result");
    assert!(matches!(&event, RunEvent::Finished(result) if result.outcome == RunOutcome::Exit(0)));
    app.setup_run_event(serial, event);
    let Some(Dialog::Secret { made, .. }) = &app.dialog else { panic!("expected the one-time key dialog") };
    assert!(made.key == fixture_key(), "the one-time key dialog received the generated key");
    assert!(matches!(app.dialog, Some(Dialog::Secret { revealed: false, .. })));
    shot(app, dir, "18-setup-key-masked");
    shot_sized(app, dir, "18-setup-key-masked-minimum", 880.0, 560.0);
    app.activate(Act::DialogNo);
    assert!(app.dialog.is_none());
    let [check] = app.take_jobs().try_into().ok().expect("successful key creation queued the keys check");
    assert!(matches!(check.origin, work::Origin::Setup { check: Check::Keys, .. }));
    std::env::set_var("SHOTS_SETUP_READY", "1");
    let result = work::run(&check.gateway, &check.job);
    std::env::remove_var("SHOTS_SETUP_READY");
    assert!(matches!(&result, Ok(work::Reply::Setup(text)) if text.contains("2 named keys")));
    app.done(Done { gen: check.gen, origin: check.origin, job: check.job, result });
    scroll_to_setup_check(app, Check::Keys);
    shot(app, dir, "17-setup-run-key-created");

    scroll_to_setup_check(app, Check::Service);
    app.activate(Act::SetupRun(CommandId::Service));
    assert!(app.dialog.is_none(), "the unit preview comes back before confirmation");
    let (serial, rx) = spawn_setup_run(app);
    let preview = rx.recv_timeout(Duration::from_secs(10)).expect("read-only unit preview");
    assert!(matches!(&preview, RunEvent::Prepared(Ok(review)) if review.diff().contains("-RestartSec=17")));
    app.setup_run_event(serial, preview);
    assert!(matches!(&app.dialog, Some(Dialog::SetupConfirm(request)) if request.review.is_some()));
    shot(app, dir, "18-setup-unit-diff");
    shot_sized(app, dir, "18-setup-unit-diff-minimum", 880.0, 560.0);
    app.activate(Act::DialogYes);
    let (serial, rx) = spawn_setup_run(app);
    finish_setup_run(app, serial, rx, RunOutcome::Exit(0));
    let [check] = app.take_jobs().try_into().ok().expect("successful systemd run queued the service check");
    assert!(matches!(check.origin, work::Origin::Setup { check: Check::Service, .. }));
}

fn setup_shots(dir: &Path, work_dir: &Path, bins: &Path) {
    let setup_dir = work_dir.join("setup");
    let path = setup_dir.join("operator.conf");
    let state = setup_dir.join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        &path,
        format!(
            "remote = {SETUP_SERVER}\nremote-command = {SETUP_BINARY}\nssh-option = Port=2222\n\
             ssh-option = IdentityFile={SETUP_KEY}\nssh-program = {}\n",
            std::env::current_exe().unwrap().display()
        ),
    )
    .unwrap();
    std::env::set_var("SHOTS_SETUP_GATEWAY", bins.join("model-gateway.exe"));
    std::env::set_var("SHOTS_SETUP_STATE", state);
    let mut app = App::new(path.clone(), LIGHT, Instant::now());
    app.take_jobs();
    app.settings.form.set_value(settings::INFERENCE_URL, Value::Text(SETUP_URL.into()));
    app.settings.edited(&app.conf);
    app.settings_action(settings::SAVE);

    let mut app = App::new(path, LIGHT, Instant::now());
    assert_eq!(app.settings.inference_url(), SETUP_URL);
    settle(&mut app);
    app.show(Page::Setup);
    app.activate(Act::SetupCheck(Check::Binary));
    app.activate(Act::SetupCheck(Check::Keys));
    shot(&mut app, dir, "15-setup-checking");
    let jobs = app.take_jobs();
    assert_eq!(jobs.len(), 2);
    for outgoing in jobs {
        let result = work::run(&outgoing.gateway, &outgoing.job);
        match outgoing.origin {
            work::Origin::Setup { check: Check::Binary, .. } => {
                assert!(matches!(&result, Ok(work::Reply::Setup(text)) if text == "model-gateway 0.1.0 found."));
            }
            work::Origin::Setup { check: Check::Keys, .. } => {
                assert!(matches!(&result, Err(error) if error.message.contains("does not exist")));
            }
            _ => panic!("Unexpected setup check"),
        }
        app.done(Done { gen: outgoing.gen, origin: outgoing.origin, job: outgoing.job, result });
    }
    shot(&mut app, dir, "15-setup-light");
    for page in Page::ALL {
        assert!(app.hits.iter().any(|(_, act)| act == &Act::Nav(page)), "Missing rail page {page:?}");
    }
    app.pal = DARK;
    shot(&mut app, dir, "15-setup-dark");
    app.pal = LIGHT;

    app.activate(Act::SetupCheck(Check::Service));
    app.activate(Act::SetupCheck(Check::Connection));
    let jobs = app.take_jobs();
    assert_eq!(jobs.len(), 2);
    for outgoing in jobs {
        let result = work::run(&outgoing.gateway, &outgoing.job);
        match outgoing.origin {
            work::Origin::Setup { check: Check::Service, .. } => {
                assert!(matches!(&result, Err(error) if error.message.contains("Service inactive")
                    && error.message.contains("HTTP 503")));
            }
            work::Origin::Setup { check: Check::Connection, .. } => {
                assert!(matches!(&result, Err(error) if error.message.starts_with("No gateway is running")));
            }
            _ => panic!("Unexpected setup check"),
        }
        app.done(Done { gen: outgoing.gen, origin: outgoing.origin, job: outgoing.job, result });
    }
    app.wheel(-600.0);
    shot(&mut app, dir, "15-setup-check-results");
    scroll_to_setup_check(&mut app, Check::Service);
    shot(&mut app, dir, "15-setup-service");
    scroll_to_setup_check(&mut app, Check::Connection);
    shot(&mut app, dir, "15-setup-connect-and-web");

    app.show(Page::Overview);
    app.wheel_rail(2000.0);
    shot_sized(&mut app, dir, "16-minimum-rail-top", 880.0, 560.0);
    assert!(app.hits.iter().any(|(_, act)| act == &Act::Find));
    app.show(Page::Setup);
    app.wheel(2000.0);
    shot_sized(&mut app, dir, "16-minimum-setup-top", 880.0, 560.0);
    assert!(app.hits.iter().any(|(_, act)| act == &Act::Nav(Page::Setup)));
    app.wheel_rail(-2000.0);
    app.wheel(f32::NEG_INFINITY);
    shot_sized(&mut app, dir, "16-minimum-setup-bottom", 880.0, 560.0);
    assert!(app.hits.iter().any(|(_, act)| act == &Act::Nav(Page::Settings)));

    // Retry the failed checks with a keys file and a healthy service.
    std::env::set_var("SHOTS_SETUP_READY", "1");
    for (check, expected) in [(Check::Keys, "contains 2 named keys"), (Check::Service, "returned HTTP 204")] {
        app.activate(Act::SetupCheck(check));
        let [outgoing] = app.take_jobs().try_into().ok().expect("one setup job");
        let result = work::run(&outgoing.gateway, &outgoing.job);
        assert!(matches!(&result, Ok(work::Reply::Setup(text)) if text.contains(expected)));
        app.done(Done { gen: outgoing.gen, origin: outgoing.origin, job: outgoing.job, result });
    }
    std::env::remove_var("SHOTS_SETUP_READY");
    setup_run_shots(&mut app, dir, work_dir);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| matches!(arg.as_str(), "--pages" | "--ux-steps")) {
        studio_shots::render(Path::new(&args[1]), Path::new(&args[2]), args[0] == "--ux-steps");
        return;
    }
    if args.first().is_some_and(|arg| arg == "-T") {
        std::process::exit(setup_ssh(&args));
    }
    let (shots, work_dir, bins) = (PathBuf::from(&args[0]), PathBuf::from(&args[1]), PathBuf::from(&args[2]));
    let live = args
        .iter()
        .position(|a| a == "--live")
        .map(|i| (PathBuf::from(&args[i + 1]), args[i + 2].parse::<u64>().unwrap()));
    let _ = std::fs::remove_dir_all(&work_dir);
    std::fs::create_dir_all(&shots).unwrap();
    let appdata = work_dir.join("appdata");
    let local = work_dir.join("localappdata");
    std::fs::create_dir_all(appdata.join("model-gateway")).unwrap();
    std::fs::create_dir_all(&local).unwrap();
    // Nothing of the user's own: every default place is in the work folder from here on.
    std::env::set_var("APPDATA", &appdata);
    std::env::set_var("LOCALAPPDATA", &local);
    std::env::remove_var(model_gateway::cloudflare::TOKEN_ENV);

    let zone = cf::FakeZone::with(vec![cf::other_rule()]);
    let served = cf::serve(zone.clone());
    let gateway = start_gateway(&bins, &work_dir);
    println!("gateway on {}, zone on {}", gateway.addr, served.addr);

    // The operator's file before the app: lines the app does not manage, which it must keep.
    let conf_path = appdata.join("model-gateway").join("operator.conf");
    std::fs::write(
        &conf_path,
        format!(
            "# test setup of the screenshots\nstate-dir = {}\ncloudflare-api = {}\n",
            work_dir.join("state").display(),
            served.base()
        ),
    )
    .unwrap();

    let mut app = App::new(conf_path.clone(), LIGHT, Instant::now());
    settle(&mut app);

    // Settings: Cloudflare filled in and saved through the page, the token written by the app.
    app.show(Page::Settings);
    let form = &mut app.settings.form;
    form.set_value(settings::ACCOUNT, Value::Text(cf::ACCOUNT.into()));
    form.set_value(settings::ZONE, Value::Text(cf::ZONE.into()));
    form.set_value(settings::HOST, Value::Text(cf::HOST.into()));
    form.set_value(settings::TOKEN, Value::Text(cf::TOKEN.into()));
    app.settings.edited(&app.conf.clone());
    shot(&mut app, &shots, "07-settings-unsaved");
    app.settings_action(settings::SAVE);
    settle(&mut app);
    for id in [settings::TEST_SSH, settings::TEST_CF, settings::TEST_ACCESS] {
        app.settings_action(id);
    }
    settle(&mut app);
    shot(&mut app, &shots, "07-settings-saved");
    let r = app.settings_rect;
    app.settings.form.wheel(r.cx(), r.cy(), 5000.0);
    shot(&mut app, &shots, "07-settings-tested");
    app.toasts.clear();
    let saved = std::fs::read_to_string(&conf_path).unwrap();
    println!("--- operator.conf as saved ---\n{saved}------------------------------");

    // Keys: made through the dialog.
    app.show(Page::Keys);
    settle(&mut app);
    app.activate(Act::NewKey);
    app.set_field_text(FieldId::KeyLabel, "phone");
    app.set_field_text(FieldId::KeyExpires, "90");
    app.set_field_text(FieldId::KeyModels, "haiku,sonnet");
    let saved = app.status.as_mut().unwrap().gateway.as_mut().unwrap();
    let original = saved.clone();
    saved.models = ["default", "haiku", "sonnet", "opus", "claude-opus-5", "claude:claude-opus-5-5",
        "claude:claude-sonnet-5-5", "claude-opus-5-5", "claude-sonnet-5-5"].map(String::from).to_vec();
    saved.config.agy_models = saved.models[7..].to_vec();
    saved.config.claude_aliases = [("opus".into(), saved.models[7].clone()), ("sonnet".into(), saved.models[8].clone())].into();
    app.activate(Act::ChooseModels);
    shot_sized(&mut app, &shots, "03-key-provider-models", 880.0, 560.0);
    app.activate(Act::DialogNo);
    app.status.as_mut().unwrap().gateway = Some(original);
    app.activate(Act::Route(0));
    app.activate(Act::Route(3));
    app.activate(Act::KeyMode(2));
    shot_sized(&mut app, &shots, "03-key-mode-minimum", 880.0, 560.0);
    shot(&mut app, &shots, "03-keys-new-key-dialog");
    app.activate(Act::DialogYes);
    settle(&mut app);
    shot(&mut app, &shots, "03-keys-new-key-secret");
    let phone = match &app.dialog {
        Some(model_gateway_desktop::app::Dialog::Secret { made, .. }) => made.key.clone(),
        _ => panic!("the secret is shown"),
    };
    app.activate(Act::DialogNo);
    settle(&mut app);
    let phone_key = app.keys.data.as_ref().unwrap().keys.iter().find(|k| k.label == "phone").unwrap();
    assert_eq!(phone_key.claude_mode, model_gateway::keys::KeyMode::Json);
    app.activate(Act::EditKey(phone_key.id.clone()));
    shot_sized(&mut app, &shots, "03-key-edit-minimum", 880.0, 560.0);
    app.activate(Act::DialogNo);
    for (label, runs) in [("laptop", "2"), ("old-tablet", "")] {
        app.activate(Act::NewKey);
        app.set_field_text(FieldId::KeyLabel, label);
        app.set_field_text(FieldId::KeyMaxRuns, runs);
        app.activate(Act::DialogYes);
        settle(&mut app);
        app.activate(Act::DialogNo);
    }
    // Revoke one: the question first, as a dialog.
    let tablet = app.keys.data.as_ref().unwrap().keys.iter().find(|k| k.label == "old-tablet").unwrap().id.clone();
    app.activate(Act::RevokeKey(tablet));
    settle(&mut app);
    shot(&mut app, &shots, "03-keys-confirm-revoke");
    app.activate(Act::DialogYes);
    settle(&mut app);
    app.toasts.clear();
    shot(&mut app, &shots, "03-keys");
    // A key's own limits: the Edit dialog, then the question.
    let laptop = app.keys.data.as_ref().unwrap().keys.iter().find(|k| k.label == "laptop").unwrap().id.clone();
    app.activate(Act::EditKey(laptop));
    app.set_field_text(FieldId::KeyMaxRuns, "3");
    app.set_field_text(FieldId::KeyModels, "haiku,sonnet");
    app.activate(Act::Expiry(2));
    app.set_field_text(FieldId::KeyExpires, "30");
    shot(&mut app, &shots, "03-keys-edit-dialog");
    app.activate(Act::DialogYes);
    settle(&mut app);
    shot(&mut app, &shots, "03-keys-confirm-edit");
    app.activate(Act::DialogYes);
    settle(&mut app);
    app.toasts.clear();
    shot(&mut app, &shots, "03-keys-edited");

    // Traffic: finished runs, a run that goes on, one that waits for tool results, and visitors
    // through the tunnel (cf-connecting-ip from the trusted proxy).
    let key = |k: &str, ip: &str| format!("Authorization: Bearer {k}\r\ncf-connecting-ip: {ip}\r\n");
    for _ in 0..3 {
        let r = request(gateway.addr, &key(&phone, "203.0.113.9"), &chat("Say hello", false), true);
        assert_eq!(r.map(|r| r.0), Some(200));
    }
    for _ in 0..2 {
        request(gateway.addr, &key("wrong-key-0000000000", "198.51.100.23"), &chat("Say hello", false), true);
    }
    request(gateway.addr, &key(UNNAMED, "2001:db8:4:2::5"), &chat("Say hello", false), true);
    request(gateway.addr, &key(&phone, "203.0.113.9"), &chat("Think long", false), false);
    request(gateway.addr, &key(UNNAMED, "192.0.2.77"), &chat("Find my invoices", true), true);
    std::thread::sleep(Duration::from_millis(1500));

    app.show(Page::Overview);
    app.activate(Act::Refresh);
    settle(&mut app);
    shot(&mut app, &shots, "01-overview");
    app.pal = DARK;
    shot(&mut app, &shots, "01-overview-dark");
    app.pal = LIGHT;

    app.show(Page::Activity);
    settle(&mut app);
    shot(&mut app, &shots, "02-activity-gateway-runs");
    app.activate(Act::ActivitySource(1));
    shot(&mut app, &shots, "02-activity-worker-jobs");
    app.activate(Act::ActivitySource(0));
    let running = app.running().unwrap();
    assert!(running.runs.iter().any(|r| r.waiting_secs.is_some()), "Expected a run waiting for tool results");
    let active = running.runs.iter().find(|r| r.waiting_secs.is_none()).expect("Expected an active run");
    app.activate(Act::CancelRun(active.id.clone()));
    settle(&mut app);
    shot(&mut app, &shots, "02-activity-confirm-cancel");
    app.activate(Act::DialogNo);

    app.show(Page::Usage);
    settle(&mut app);
    shot(&mut app, &shots, "04-usage");

    // Access: block one visitor at Cloudflare (the question, then the change), allow another.
    app.show(Page::Access);
    settle(&mut app);
    app.activate(Act::Block("198.51.100.23".into()));
    settle(&mut app);
    shot(&mut app, &shots, "05-access-confirm-block");
    app.activate(Act::DialogYes);
    settle(&mut app);
    app.set_field_text(FieldId::AllowAddress, "203.0.113.0/24");
    app.activate(Act::AllowTyped);
    settle(&mut app);
    app.activate(Act::DialogYes);
    settle(&mut app);
    app.toasts.clear();
    shot(&mut app, &shots, "05-access");
    // Further down: the lists and Cloudflare Access, with a policy ticked and not saved.
    app.activate(Act::Policy { app: cf::APP.into(), id: cf::EVERYONE.into() });
    app.scroll[Page::Access.index()] = 640.0;
    shot(&mut app, &shots, "05-access-cloudflare");
    app.scroll[Page::Access.index()] = 100_000.0;
    shot(&mut app, &shots, "05-access-policies");
    app.activate(Act::SaveAccess(cf::APP.into()));
    settle(&mut app);
    shot(&mut app, &shots, "05-access-confirm-policies");
    app.activate(Act::DialogNo);
    app.pal = DARK;
    app.scroll[Page::Access.index()] = 0.0;
    shot(&mut app, &shots, "05-access-dark");
    app.pal = LIGHT;

    // Limits: every one, changed with Apply after a question, saved to the gateway's config file.
    app.show(Page::Limits);
    settle(&mut app);
    shot(&mut app, &shots, "08-limits");
    let tools = model_gateway::limits::SPECS.iter().position(|s| s.name == "max-tools").unwrap();
    app.set_field_text(FieldId::Limit(tools as u8), "64");
    app.activate(Act::LimitPick("thinking".into(), "always".into()));
    app.scroll[Page::Limits.index()] = 380.0;
    shot(&mut app, &shots, "08-limits-edited");
    app.activate(Act::LimitApply("max-tools".into()));
    settle(&mut app);
    shot(&mut app, &shots, "08-limits-confirm");
    app.activate(Act::DialogYes);
    settle(&mut app);
    // max-runs is a flag of the gateway's command line too: the question warns.
    let runs = model_gateway::limits::SPECS.iter().position(|s| s.name == "max-runs").unwrap();
    app.set_field_text(FieldId::Limit(runs as u8), "6");
    app.activate(Act::LimitApply("max-runs".into()));
    settle(&mut app);
    app.scroll[Page::Limits.index()] = 0.0;
    shot(&mut app, &shots, "08-limits-confirm-warning");
    app.activate(Act::DialogNo);
    app.toasts.clear();
    app.pal = DARK;
    shot(&mut app, &shots, "08-limits-dark");
    app.pal = LIGHT;
    println!(
        "--- gateway.conf as the Limits page saved it ---
{}------------------------------",
        std::fs::read_to_string(work_dir.join("gateway.conf")).unwrap()
    );

    app.show(Page::Log);
    settle(&mut app);
    shot(&mut app, &shots, "06-log");

    app.activate(Act::Find);
    shot(&mut app, &shots, "09-find");
    app.find.as_mut().unwrap().set_query("mop");
    assert_eq!(app.find.as_ref().unwrap().selected_id(), Some(Page::Models.index() as u32));
    shot(&mut app, &shots, "09-find-filtered");
    app.find = None;

    for (page, name) in [
        (Page::Models, "10-models-and-providers"),
        (Page::Agents, "11-agents"),
        (Page::Configuration, "12-configuration"),
        (Page::Workers, "13-workers"),
        (Page::Bridge, "14-bridge"),
    ] {
        app.show(page);
        shot(&mut app, &shots, name);
    }
    assert!(matches!(
        work::run(app.gateway.as_ref().unwrap(), &work::Job::Setup(model_gateway_desktop::setup::Probe::Connection)),
        Err(error) if error.message.contains("Set a remote Server")
    ));
    setup_shots(&shots, &work_dir, &bins);

    // The settings of the owner's kind: a server through ssh with a key file, a token saved.
    // Nothing is asked of that server: the app is painted, its jobs are never run.
    let remote_dir = work_dir.join("remote-appdata").join("model-gateway");
    std::fs::create_dir_all(&remote_dir).unwrap();
    std::fs::write(remote_dir.join("cf-token"), format!("{}\n", cf::TOKEN)).unwrap();
    let remote_conf = remote_dir.join("operator.conf");
    std::fs::write(
        &remote_conf,
        format!(
            "remote = kaan@gateway.lan\nremote-command = /home/kaan/.cargo/bin/model-gateway\nssh-option = IdentityFile=C:\\Users\\kaan\\.ssh\\id_ed25519\ncloudflare-zone = {}\ncloudflare-host = {}\ncloudflare-token-file = {}\n",
            cf::ZONE,
            cf::HOST,
            remote_dir.join("cf-token").display()
        ),
    )
    .unwrap();
    let mut remote = App::new(remote_conf, LIGHT, Instant::now());
    let _never_run = remote.take_jobs();
    remote.show(Page::Settings);
    shot(&mut remote, &shots, "07-settings-remote");
    remote.settings_action(settings::TOKEN_REPLACE);
    shot(&mut remote, &shots, "07-settings-remote-replace-token");
    remote.pal = DARK;
    shot(&mut remote, &shots, "07-settings-remote-dark");

    // No gateway running: what the app says then.
    let empty_dir = work_dir.join("empty-appdata").join("model-gateway");
    std::fs::create_dir_all(&empty_dir).unwrap();
    std::fs::write(empty_dir.join("operator.conf"), format!("state-dir = {}\n", work_dir.join("nothing").display()))
        .unwrap();
    let mut idle = App::new(empty_dir.join("operator.conf"), LIGHT, Instant::now());
    shot(&mut idle, &shots, "00-connecting");
    settle(&mut idle);
    shot(&mut idle, &shots, "00-not-running");
    idle.show(Page::Setup);
    idle.activate(Act::SetupRun(CommandId::Requirements));
    assert!(idle.take_setup_runs().is_empty());
    shot(&mut idle, &shots, "17-setup-run-disabled");
    assert!(idle.hits.iter().any(|(_, act)| *act == Act::SetupUnavailable(CommandId::Requirements)));
    assert!(idle.hits.iter().any(|(_, act)| *act == Act::CopySetup(0)));

    if let Some((exe, secs)) = live {
        let mut child = Command::new(&exe)
            .env("APPDATA", &appdata)
            .env("LOCALAPPDATA", &local)
            .env("MDSHARED_BACKGROUND", "1")
            .spawn()
            .expect("the app starts");
        std::thread::sleep(Duration::from_secs(secs));
        // A picture of the real window, when a capture script is named (PrintWindow, so a
        // window kept in the background is captured as it draws itself).
        if let Ok(script) = std::env::var("SHOTS_CAPTURE") {
            let out = shots.join("09-live-window.png");
            let said = Command::new("powershell")
                .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", &script, "-ProcessId"])
                .arg(child.id().to_string())
                .arg("-Out")
                .arg(&out)
                .output();
            if let Ok(o) = said {
                println!(
                    "capture: {}{}",
                    String::from_utf8_lossy(&o.stdout).trim(),
                    String::from_utf8_lossy(&o.stderr).trim()
                );
            }
        }
        let running = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();
        println!("live app: {}", if running { "still running after the wait" } else { "ENDED EARLY" });
    }
    // The runs that go on are ended through the panel, so no fake CLI is left behind.
    if let Some(gw) = app.gateway.clone() {
        for run in gw.runs().unwrap_or_default() {
            let _ = gw.cancel_run(&run.id, true);
        }
    }
    drop(gateway);
    println!("done; zone saw {} requests", zone.seen.lock().unwrap().len());
}
