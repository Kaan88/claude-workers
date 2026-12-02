//! The panel's tests: what keys, clicks and answers do to the state, and what each tab draws at
//! 80x24 and at 140x40.

use std::time::{Duration, Instant};

use ratatui::backend::TestBackend;
use serde_json::{json, Value};

use super::app::*;
use super::draw::{draw, Info};
use super::theme::Theme;
use super::work::{Job, KeyRow, Reply, Tag};
use crate::cloudflare::{Net, Rule, Settings, Snapshot};
use crate::secret::Secret;

const ZONE: &str = "0123456789abcdef0123456789abcdef";

/// A status as a busy gateway behind a tunnel gives it.
fn status() -> Value {
    json!({"ok": true, "version": env!("CARGO_PKG_VERSION"), "pid": 45884, "listen": "http://192.168.1.3:18090/v1", "draining": false,
        "routes": ["/v1/chat/completions", "/v1/responses", "/v1/completions", "/v1/messages",
            "/v1/messages/count_tokens", "/v1/models", "/health", "/healthz"],
        "models": ["default", "haiku", "sonnet", "opus", "fable"],
        "keys": {"required": true, "unnamed": 0, "named_live": 3, "file": "/home/me/.config/model-gateway/keys.json"},
        "state_dir": "/home/me/.local/state/model-gateway",
        "public": {"on": true, "configured": true, "trusted_proxies": ["172.21.0.2"], "refused": 0, "runs": 1},
        "slots": {"max": 8, "free": 5, "per_key_default": 4}, "parked": 1, "locked_addresses": 1,
        "runs": [
            {"id": "9e777fbd", "model": "haiku", "route": "chat", "protocol": "openai", "key": "phone", "age_secs": 3,
                "parked_secs": null, "public": true, "tools": 2, "images": 0, "stream": true, "msgs": 3, "sys": 120, "fmt": false},
            {"id": "bbbb2222", "model": "claude-sonnet-4-5", "route": "messages", "protocol": "anthropic",
                "key": "claude-code-laptop", "age_secs": 950, "parked_secs": 212, "public": false, "tools": 41,
                "images": 1, "stream": true, "msgs": 87, "sys": 18234, "fmt": false},
            {"id": "cccc3333", "model": "opus", "route": "responses", "protocol": "openai", "key": "desk", "age_secs": 41,
                "parked_secs": null, "public": false, "tools": 0, "images": 0, "stream": false, "msgs": 1, "sys": 0, "fmt": true}],
        "stats": {"uptime_secs": 11520, "requests": 412, "busy_429": 2, "runs_started": 97,
            "errors": {"invalid_api_key": 7, "rate_limit_exceeded": 2}, "run_ends": {"done": 90, "cancelled": 3},
            "runs_by_model": [{"name": "haiku", "runs": 60}, {"name": "sonnet", "runs": 37}]},
        "limits": {"max-runs": 8, "max-body": 33554432, "max-messages": 2000, "max-tools": 128, "max-schema": 65536,
            "max-system": 1048576, "max-calls": 64, "max-rounds": 200, "max-images": 20, "max-image-bytes": 5242880,
            "output-tokens": 32000, "ignore-max-tokens-from": 1, "client-note": true, "thinking": "request",
            "followup-timeout": 600, "run-timeout": 1800, "auth-failures": 5, "lockout": 300, "heartbeat": 15},
        "live_limits": crate::admin::LIVE_LIMITS,
        "config": {"host": "192.168.1.3", "port": 18090, "allow_public": false, "cors_origins": [], "effort": null,
            "trusted_proxies": ["172.21.0.2"], "claude": "/home/me/.local/bin/claude", "codex": null,
            "codex_models": [], "credential": "the CLI's own login of this user"}})
}

fn key_rows() -> Vec<KeyRow> {
    let row = |v: Value| KeyRow::of(&v);
    vec![
        row(
            json!({"id": "8868ca11", "label": "phone", "created": 1795564800, "max_runs": 2, "routes": ["chat", "responses"]}),
        ),
        row(
            json!({"id": "c03bb9a5", "label": "claude-code-laptop", "created": 1795564800, "expires": 4102444800u64, "models": ["haiku", "sonnet"]}),
        ),
        row(json!({"id": "5bc10e5c", "label": "desk", "created": 1795564800})),
        row(json!({"id": "77aa0001", "label": "old-tablet", "created": 1790000000, "revoked": 1795000000})),
    ]
}

fn usage_value() -> Value {
    json!({"usage": {"days": 14,
        "total": {"requests": 412, "runs": 97, "errors": 9, "input": 18234, "output": 105332, "cache_read": 7924000, "cache_creation": 1200, "millis": 1250000},
        "by_key": [
            {"name": "claude-code-laptop", "requests": 112, "runs": 37, "errors": 7, "input": 9234, "output": 55332, "cache_read": 3924000, "millis": 650000},
            {"name": "phone", "requests": 300, "runs": 60, "errors": 2, "input": 9000, "output": 50000, "cache_read": 4000000, "millis": 600000}],
        "by_model": [{"name": "haiku", "requests": 250, "runs": 60, "errors": 2, "input": 9000, "output": 50000, "cache_read": 4000000, "millis": 600000}],
        "by_route": [], "by_day": [], "by_hour": []}})
}

fn recent_value() -> Value {
    json!({"ok": true, "configured": true, "max": 256, "now": 1_795_600_000u64, "recent": [
        {"address": "203.0.113.9", "count": 212, "denied": 0, "first": 1_795_590_000u64, "last": 1_795_599_997u64, "key": "phone", "locked": false, "proxy": false},
        {"address": "2001:db8:1:2::/64", "count": 9, "denied": 9, "first": 1_795_599_000u64, "last": 1_795_599_940u64, "key": "locked out", "locked": true, "proxy": false},
        {"address": "198.51.100.4", "count": 31, "denied": 31, "first": 1_795_580_000u64, "last": 1_795_599_000u64, "key": "wrong key", "locked": false, "proxy": false},
        {"address": "192.0.2.77", "count": 3, "denied": 0, "first": 1_795_500_000u64, "last": 1_795_590_000u64, "key": "not asked", "locked": false, "proxy": false},
        {"address": "172.21.0.2", "count": 1, "denied": 1, "first": 1_795_500_000u64, "last": 1_795_500_000u64, "key": "no key", "locked": false, "proxy": true}]})
}

fn net(text: &str) -> Net {
    Net::parse(text).unwrap()
}

fn settings() -> Settings {
    Settings {
        token: Secret::new("test-token-AbCdEf0123456789_not-real".into()),
        zone: ZONE.into(),
        host: "gateway.example.org".into(),
        api: crate::cloudflare::API.into(),
    }
}

fn snapshot(list: &[&str]) -> Snapshot {
    let rule = if list.is_empty() {
        Rule::None
    } else {
        Rule::Ours { id: "x1".into(), nets: list.iter().map(|n| net(n)).collect() }
    };
    Snapshot { ruleset: "r1".into(), rule, others: 1 }
}

fn log_lines() -> Value {
    let mut lines = vec![
        json!([1, "2026-12-02T09:41:39Z admin channel at /home/me/.local/state/model-gateway/admin.sock"]),
        json!([2, "2026-12-02T09:41:39Z model-gateway 0.1.0 listening on http://192.168.1.3:18090/v1 (named keys)"]),
    ];
    for i in 0..30u64 {
        lines.push(json!([3 + i, format!("2026-12-02T09:42:{:02}Z api POST /v1/chat/completions 200 1234ms 345B key=phone tools=2 images=0 stream=yes msgs=3 sys=120 fmt=no", i)]));
    }
    lines.push(json!([40, "2026-12-02T09:43:01Z an address was locked out after too many wrong keys"]));
    json!({"ok": true, "lines": lines})
}

/// A panel that has heard everything from a busy gateway, with blocking set up.
fn full() -> App {
    let mut app = App { cf_settings: Some(settings()), cf_note: String::new(), hold: Duration::ZERO, ..App::default() };
    let start = Instant::now();
    for i in 0..20u64 {
        let mut st = status();
        st["stats"]["requests"] = json!(400 + i * (i % 4));
        app.apply_at(Reply::Admin(Tag::Status, Ok(st)), start + Duration::from_secs(i));
    }
    app.apply_at(Reply::Admin(Tag::Status, Ok(status())), start + Duration::from_secs(20));
    app.apply(Reply::Admin(Tag::Usage, Ok(usage_value())));
    app.apply(Reply::Admin(Tag::Logs, Ok(log_lines())));
    app.apply(Reply::Admin(Tag::Recent, Ok(recent_value())));
    app.apply(Reply::Keys(Ok(key_rows())));
    app.apply(Reply::Cf(Ok(snapshot(&["198.51.100.0/24", "2001:db8:1:2::/64"]))));
    app.waiting.clear();
    app
}

fn info() -> Info {
    Info {
        state_dir: "/home/me/.local/state/model-gateway".into(),
        keys_path: "/home/me/.config/model-gateway/keys.json".into(),
    }
}

/// What the panel draws, row by row, and where things are for the mouse.
fn screen_with(app: &App, width: u16, height: u16, theme: &Theme) -> (Vec<String>, Hits) {
    let mut terminal = ratatui::Terminal::new(TestBackend::new(width, height)).unwrap();
    let mut hits = Hits::default();
    terminal.draw(|f| draw(f, app, &info(), theme, &mut hits)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let rows = (0..buffer.area.height)
        .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol().to_string()).collect::<String>())
        .collect();
    (rows, hits)
}

fn screen(app: &App, width: u16, height: u16) -> String {
    screen_with(app, width, height, &Theme::default()).0.iter().map(|r| r.trim_end()).collect::<Vec<_>>().join("\n")
}

/// Prints every tab at 80x24, for the eye: `cargo test --lib tui::tests::show -- --ignored --nocapture`.
#[test]
#[ignore]
fn show() {
    let mut app = full();
    let (w, h) = match std::env::var("SHOW_SIZE").ok().as_deref() {
        Some("wide") => (140, 40),
        _ => (80, 24),
    };
    for tab in 0..TABS.len() {
        app.tab = tab;
        println!("{}\n", screen(&app, w, h));
    }
    if std::env::var("SHOW_MORE").is_err() {
        return;
    }
    // The things that lie over a tab, and the states without a gateway.
    app.tab = RUNS;
    app.on_key(Key::Char('?'));
    println!("{}\n", screen(&app, w, h));
    app.on_key(Key::Esc);
    app.on_key(Key::Down);
    app.on_key(Key::Enter);
    println!("{}\n", screen(&app, w, h));
    app.on_key(Key::Esc);
    app.on_key(Key::Char('c'));
    println!("{}\n", screen(&app, w, h));
    app.on_key(Key::Char('n'));
    app.tab = TUNNEL;
    app.on_key(Key::Char('b'));
    println!("{}\n", screen(&app, w, h));
    app.on_key(Key::Char('n'));
    app.on_key(Key::Char('a'));
    for ch in "203.0.113.0/24".chars() {
        app.on_key(Key::Char(ch));
    }
    println!("{}\n", screen(&app, w, h));
    app.on_key(Key::Esc);
    app.on_key(Key::Char('p'));
    app.on_key(Key::Char('y'));
    println!("{}\n", screen(&app, w, h));
    app.on_key(Key::Esc);
    app.tab = KEYS;
    app.apply(Reply::Made(Ok((Secret::new(format!("kweb_0123abcd_{}", "f".repeat(64))), "phone".into()))));
    println!("{}\n", screen(&app, w, h));
    app.on_key(Key::Enter);
    app.tab = OVERVIEW;
    app.apply(Reply::Admin(Tag::Status, Err("no gateway is running with this state directory".into())));
    println!("{}\n", screen(&app, w, h));
    app.tab = TUNNEL;
    println!("{}\n", screen(&app, w, h));
    let plain = Theme { color: false, ascii: true };
    let mut app = full();
    app.tab = TUNNEL;
    println!("{}\n", screen_with(&app, w, h, &plain).0.join("\n"));
}

fn admin(tag: Tag, request: Value) -> Job {
    Job::Admin(tag, request)
}

fn action(request: Value) -> Vec<Job> {
    vec![Job::Admin(Tag::Action, request)]
}

fn typed(app: &mut App, text: &str) {
    for c in text.chars() {
        app.on_key(Key::Char(c));
    }
}

fn message(app: &App) -> &str {
    app.message.as_ref().map(|(text, _)| text.as_str()).unwrap_or("")
}

// ---- what answers, keys and clicks do to the state ----

#[test]
fn polls_do_not_pile_up_and_follow_the_gateway() {
    let mut app = App::default();
    assert_eq!(app.conn, Conn::Connecting);
    let jobs = app.poll(true);
    assert!(jobs.contains(&admin(Tag::Status, json!({"cmd": "status"}))));
    assert!(jobs.contains(&Job::UsageFile(14)), "no gateway yet: usage from the file");
    assert!(jobs.contains(&Job::ListKeys));
    assert!(!app.poll(true).iter().any(|j| matches!(j, Job::Admin(Tag::Status, _) | Job::ListKeys)), "asked once");
    app.apply(Reply::Admin(Tag::Status, Err("no gateway is running with this state directory".into())));
    assert!(matches!(app.conn, Conn::NotRunning(_)));
    // It goes on asking, and takes the answer when one comes.
    assert!(app.poll(false).contains(&admin(Tag::Status, json!({"cmd": "status"}))));
    app.apply(Reply::Admin(Tag::Status, Ok(status())));
    assert!(app.up());
    let jobs = app.poll(true);
    assert!(jobs.iter().any(|j| matches!(j, Job::Admin(Tag::Logs, _))));
    assert!(jobs.iter().any(|j| matches!(j, Job::Admin(Tag::Usage, _))));
    assert!(jobs.iter().any(|j| matches!(j, Job::Admin(Tag::Recent, _))), "the recent addresses now and then");
    // The Tunnel tab asks for the recent addresses every time, and for Cloudflare's list when it
    // is opened (only when blocking is set up).
    let mut app = full();
    app.cf = Cf::default();
    let jobs = app.on_key(Key::Char('5'));
    assert!(jobs.contains(&admin(Tag::Recent, json!({"cmd": "recent"}))) && jobs.contains(&Job::CfRead), "{jobs:?}");
    assert!(!app.poll(false).contains(&Job::CfRead), "one read at a time");
    app.apply(Reply::Cf(Ok(snapshot(&[]))));
    assert!(!app.poll(false).contains(&Job::CfRead), "and then not every second");
    let mut app = full();
    app.cf_settings = None;
    app.cf = Cf::default();
    assert!(!app.on_key(Key::Char('5')).contains(&Job::CfRead));
    // A gateway on another machine: nothing is read from this machine's files.
    let mut app = App { remote: Some("me@server".into()), ..App::default() };
    let jobs = app.poll(true);
    assert_eq!(jobs, [admin(Tag::Status, json!({"cmd": "status"}))]);
    app.apply(Reply::Admin(Tag::Status, Ok(status())));
    assert!(app.poll(true).contains(&Job::ListKeys), "its keys are asked of it once it answers");
}

#[test]
fn the_states_without_a_gateway_are_told_apart() {
    let mut app = full();
    for (error, state) in [
        ("no gateway is running with this state directory", "NOT RUNNING"),
        ("the gateway does not answer (is it running?)", "NOT RUNNING"),
        ("remote: ssh to me@server failed: ssh: connect to host server port 22: Connection refused", "UNREACHABLE"),
        ("remote: the ssh connection to me@server was lost (trying again in 2 s)", "UNREACHABLE"),
        ("unauthorized", "REFUSED"),
        ("the admin file is open to group or others; chmod 600 it", "REFUSED"),
        ("too many admin connections", "REFUSED"),
    ] {
        app.apply(Reply::Admin(Tag::Status, Err(error.into())));
        assert!(!app.up());
        let top = screen(&app, 80, 24);
        assert!(top.lines().next().unwrap().contains(state), "{error}: {top}");
        assert!(
            app.status.is_null() && app.recent.is_null(),
            "what was known of the gateway is not shown as if it still were"
        );
        // What needs the gateway says so instead of asking.
        for (tab, key) in [
            (OVERVIEW, 'd'),
            (OVERVIEW, 'p'),
            (OVERVIEW, 'E'),
            (RUNS, 'c'),
            (SETTINGS, 't'),
            (SETTINGS, 'v'),
            (KEYS, 'R'),
        ] {
            app.tab = tab;
            assert!(app.on_key(Key::Char(key)).is_empty());
            assert!(matches!(app.mode, Mode::Normal), "{key}");
            assert!(message(&app).contains("needs a running gateway") || tab == RUNS, "{key}: {}", message(&app));
        }
    }
    // Back again: up, and a gateway of another version is said to be one.
    app.apply(Reply::Admin(Tag::Status, Ok(status())));
    assert!(app.up() && app.version_note().is_none());
    let mut other = status();
    other["version"] = json!("9.9.9");
    app.apply(Reply::Admin(Tag::Status, Ok(other)));
    assert!(app.version_note().unwrap().contains("the gateway is version 9.9.9"));
    app.tab = OVERVIEW;
    let seen = screen(&app, 80, 24);
    assert!(seen.contains("another version") && seen.contains("the gateway is version 9.9.9, this panel"), "{seen}");
    // An older gateway that does not know a request says so where the answer would be.
    app.apply(Reply::Admin(Tag::Recent, Err("unknown command".into())));
    app.tab = TUNNEL;
    assert!(screen(&app, 80, 24).contains("older than the panel and does not report recent addresses"));
}

#[test]
fn tabs_and_lists_are_moved_in_with_the_keys() {
    let mut app = full();
    for (key, tab) in [
        (Key::Char('3'), KEYS),
        (Key::Right, USAGE),
        (Key::Char('l'), TUNNEL),
        (Key::Left, USAGE),
        (Key::Char('h'), KEYS),
        (Key::Tab, USAGE),
        (Key::BackTab, KEYS),
        (Key::Char('7'), LOG),
        (Key::Right, OVERVIEW),
        (Key::Left, LOG),
        (Key::Char('1'), OVERVIEW),
    ] {
        app.on_key(key);
        assert_eq!(app.tab, tab, "{key:?}");
    }
    // On the Tunnel tab, tab goes from one list to the other; the arrows still change tabs.
    app.on_key(Key::Char('5'));
    assert_eq!(app.focus, Focus::Recent);
    app.on_key(Key::Tab);
    assert_eq!((app.tab, app.focus), (TUNNEL, Focus::Blocked));
    app.on_key(Key::Down);
    assert_eq!((app.blocked_sel, app.recent_sel), (1, 0));
    app.on_key(Key::BackTab);
    assert_eq!(app.focus, Focus::Recent);
    for (key, sel) in [
        (Key::Down, 1),
        (Key::Char('j'), 2),
        (Key::Char('k'), 1),
        (Key::End, 4),
        (Key::Down, 4),
        (Key::Home, 0),
        (Key::Up, 0),
        (Key::PageDown, 4),
        (Key::PageUp, 0),
    ] {
        app.on_key(key);
        assert_eq!(app.recent_sel, sel, "{key:?}");
    }
    // The other lists.
    app.on_key(Key::Char('2'));
    app.on_key(Key::End);
    assert_eq!(app.run_sel, 2);
    app.on_key(Key::Char('3'));
    app.on_key(Key::Down);
    assert_eq!(app.key_sel, 1);
    app.on_key(Key::Char('6'));
    app.on_key(Key::End);
    assert_eq!(app.limit_sel, crate::admin::LIVE_LIMITS.len() - 1);
    app.on_key(Key::Char('4'));
    app.on_key(Key::Down);
    assert_eq!(app.usage_sel, 1);
    app.on_key(Key::Char('g'));
    assert_eq!((app.group, app.usage_sel), (1, 0));
    app.on_key(Key::Char('G'));
    assert_eq!(app.group, 0);
    assert!(app.on_key(Key::Char('w')).iter().any(|j| *j == admin(Tag::Usage, json!({"cmd": "usage", "days": 30}))));
    // The log is read from its end: up goes back and stays on its lines while new ones come.
    app.on_key(Key::Char('7'));
    app.on_key(Key::Up);
    app.on_key(Key::PageUp);
    assert_eq!(app.log_back, 11);
    app.apply(Reply::Admin(Tag::Logs, Ok(json!({"lines": [[41, "2026-12-02T09:44:00Z one more"]]}))));
    assert_eq!(app.log_back, 12, "the view stays where it is read");
    app.on_key(Key::Char('f'));
    assert_eq!(app.log_back, 0);
    // Esc never quits; q and ctrl-c do.
    app.on_key(Key::Esc);
    assert!(!app.quit);
    app.on_key(Key::Char('q'));
    assert!(app.quit);
    let mut app = full();
    app.on_key(Key::Quit);
    assert!(app.quit);
}

#[test]
fn run_controls_ask_first_and_only_y_does_it() {
    let mut app = full();
    app.on_key(Key::Char('2'));
    app.on_key(Key::Down);
    assert!(app.on_key(Key::Char('c')).is_empty());
    assert!(matches!(app.mode, Mode::Confirm(Confirm::Cancel(ref id)) if id == "bbbb2222"));
    // A key that is no answer leaves the question standing; enter, n and esc say no.
    for stray in [Key::Char('x'), Key::Tab, Key::Down, Key::Char('q'), Key::Backspace] {
        assert!(app.on_key(stray).is_empty());
        assert!(matches!(app.mode, Mode::Confirm(_)), "{stray:?}");
    }
    assert!(!app.quit);
    for no in [Key::Enter, Key::Esc, Key::Char('n'), Key::Char('N')] {
        app.mode = Mode::Confirm(Confirm::Cancel("bbbb2222".into()));
        assert!(app.on_key(no).is_empty(), "{no:?}");
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(message(&app), "left as it was");
    }
    app.on_key(Key::Char('c'));
    assert_eq!(app.on_key(Key::Char('y')), action(json!({"cmd": "cancel", "run": "bbbb2222"})));
    // The answer to a cancel is only "ok": what was done is said in words.
    app.apply(Reply::Admin(Tag::Action, Ok(json!({"ok": true}))));
    assert_eq!(app.message, Some(("run bbbb2222 was cancelled".to_string(), Level::Good)));
    app.on_key(Key::Char('e'));
    assert_eq!(app.on_key(Key::Char('Y')), action(json!({"cmd": "evict", "run": "bbbb2222"})));
    // From the Overview too: end all waiting runs, drain.
    app.on_key(Key::Char('1'));
    app.on_key(Key::Char('E'));
    assert!(matches!(app.mode, Mode::Confirm(Confirm::EvictAll)));
    assert_eq!(app.on_key(Key::Char('y')), action(json!({"cmd": "evict"})));
    app.apply(Reply::Admin(Tag::Action, Ok(json!({"ok": true, "evicted": 1}))));
    assert_eq!(app.message, Some(("1 waiting runs ended".to_string(), Level::Good)));
    for tab in ['1', '2', '6'] {
        app.on_key(Key::Char(tab));
        app.on_key(Key::Char('d'));
        assert!(matches!(app.mode, Mode::Confirm(Confirm::Drain(true))), "tab {tab}");
        app.on_key(Key::Esc);
    }
    app.on_key(Key::Char('d'));
    assert_eq!(app.on_key(Key::Char('y')), action(json!({"cmd": "drain", "on": true})));
    // The answer is shown at once, and d now asks the other way.
    app.apply(Reply::Admin(Tag::Action, Ok(json!({"ok": true, "draining": true}))));
    assert_eq!(app.status["draining"], true);
    assert!(screen(&app, 80, 24).lines().next().unwrap().contains("DRAINING"));
    app.on_key(Key::Char('d'));
    assert!(matches!(app.mode, Mode::Confirm(Confirm::Drain(false))));
    app.on_key(Key::Esc);
    // A message is read once: the next key takes it away.
    app.apply(Reply::Admin(Tag::Action, Err("no single run has this id".into())));
    assert_eq!(app.message, Some(("no single run has this id".to_string(), Level::Bad)));
    app.on_key(Key::Down);
    assert!(app.message.is_none());
    // With no run there is nothing to ask about.
    let mut app = full();
    app.status["runs"] = json!([]);
    app.on_key(Key::Char('2'));
    app.on_key(Key::Char('c'));
    assert!(matches!(app.mode, Mode::Normal) && message(&app) == "no run is selected");
    // The counts of the Overview, for the eye.
    app.on_key(Key::Char('1'));
    app.on_key(Key::Char('s'));
    let Mode::Details(_, lines) = &app.mode else { panic!("no counts") };
    assert!(lines.contains(&("errors by kind".to_string(), "invalid_api_key 7, rate_limit_exceeded 2".to_string())));
    assert!(lines.contains(&("why runs ended".to_string(), "cancelled 3, done 90".to_string())));
    assert!(lines.contains(&("runs by model".to_string(), "haiku 60, sonnet 37".to_string())));
}

#[test]
fn limits_keys_and_the_key_shown_once() {
    let mut app = full();
    app.on_key(Key::Char('6'));
    app.on_key(Key::End);
    app.on_key(Key::Up);
    app.on_key(Key::Up);
    app.on_key(Key::Up);
    app.on_key(Key::Enter);
    assert!(matches!(app.mode, Mode::Input(Input::Limit(ref n), _) if n == "run-timeout"));
    typed(&mut app, "600");
    app.on_key(Key::Backspace);
    app.on_key(Key::Char('0'));
    // Enter does not change the limit: it asks, and only y does it.
    assert!(app.on_key(Key::Enter).is_empty());
    assert!(matches!(app.mode, Mode::Confirm(Confirm::SetLimit(ref n, ref v)) if n == "run-timeout" && v == "600"));
    assert!(app.on_key(Key::Enter).is_empty(), "enter is a no");
    assert!(matches!(app.mode, Mode::Normal));
    app.on_key(Key::Enter);
    typed(&mut app, "600");
    app.on_key(Key::Enter);
    assert_eq!(app.on_key(Key::Char('y')), action(json!({"cmd": "set", "name": "run-timeout", "value": "600"})));
    // An input that is left changes nothing; an empty one asks nothing.
    app.on_key(Key::Enter);
    typed(&mut app, "5");
    app.on_key(Key::Esc);
    assert!(matches!(app.mode, Mode::Normal));
    app.on_key(Key::Enter);
    assert!(app.on_key(Key::Enter).is_empty() && matches!(app.mode, Mode::Normal));
    // R has the gateway read the keys file again; it changes nothing and does not ask.
    assert_eq!(app.on_key(Key::Char('R')), action(json!({"cmd": "reload"})));

    app.on_key(Key::Char('3'));
    app.on_key(Key::Char('n'));
    typed(&mut app, "phone --max-runs 1");
    // Enter does not make the key either.
    assert!(app.on_key(Key::Enter).is_empty());
    assert!(matches!(app.mode, Mode::Confirm(Confirm::NewKey(ref l)) if l == "phone --max-runs 1"));
    assert_eq!(app.on_key(Key::Char('y')), vec![Job::NewKey("phone --max-runs 1".into())]);
    app.hold = Duration::ZERO;
    app.keys_waiting = false;
    let jobs = app.apply(Reply::Made(Ok((Secret::new("kweb_x".into()), "phone".into()))));
    assert_eq!(jobs, [Job::ListKeys], "the list is read again");
    assert!(matches!(app.mode, Mode::Shown(..)));
    assert!(!app.mouse_wanted(), "while the key is shown the mouse is the terminal's, so the key can be marked");
    // Only enter or esc closes the key; nothing else does, ctrl-c and the mouse included.
    for key in [Key::Char('x'), Key::Char('q'), Key::Char('y'), Key::Tab, Key::Up, Key::Backspace, Key::Quit] {
        assert!(app.on_key(key).is_empty());
        assert!(matches!(app.mode, Mode::Shown(..)), "{key:?} must not close the key");
    }
    app.on_mouse(Mouse::Click(1, 1), &Hits::default());
    assert!(matches!(app.mode, Mode::Shown(..)) && !app.quit);
    app.on_key(Key::Enter);
    assert!(matches!(app.mode, Mode::Normal), "the key is dropped once the popup closes");
    // Revoke and rotate work on the selected key, ask, and leave a revoked key alone.
    app.keys_waiting = false;
    app.on_key(Key::Down);
    app.on_key(Key::Char('r'));
    assert!(
        matches!(app.mode, Mode::Confirm(Confirm::Revoke(ref id, ref label)) if id == "c03bb9a5" && label == "claude-code-laptop")
    );
    assert_eq!(app.on_key(Key::Char('y')), vec![Job::Revoke("c03bb9a5".into())]);
    assert_eq!(
        app.apply(Reply::Note("revoked claude-code-laptop; the running gateway has read the keys file again".into())),
        [Job::ListKeys]
    );
    assert_eq!(app.message.as_ref().unwrap().1, Level::Good);
    app.on_key(Key::Char('o'));
    assert_eq!(app.on_key(Key::Char('y')), vec![Job::Rotate("c03bb9a5".into())]);
    app.on_key(Key::End);
    for key in ['r', 'o'] {
        app.on_key(Key::Char(key));
        assert!(matches!(app.mode, Mode::Normal) && message(&app) == "this key is revoked already", "{key}");
    }
    // A key's details never hold the key.
    app.on_key(Key::Home);
    app.on_key(Key::Enter);
    let Mode::Details(title, lines) = &app.mode else { panic!("no details") };
    assert_eq!(title, "Key phone");
    assert!(lines.contains(&("runs at once".to_string(), "2".to_string())));
    assert!(lines.contains(&("routes".to_string(), "chat, responses".to_string())));
    assert!(lines.iter().any(|(name, value)| name == "the key itself" && value.contains("only as a hash")));
    // That the keys cannot be read is said on the tab, not as a message every few seconds.
    app.on_key(Key::Esc);
    app.apply(Reply::Keys(Err("the keys file is open to group or others; chmod 600 it".into())));
    assert!(app.message.is_none());
    assert!(screen(&app, 80, 24).contains("The keys cannot be read: the keys file is open to group or others"));
}

#[test]
fn a_new_key_is_not_lost_to_a_key_already_on_its_way() {
    let mut app = full();
    app.hold = Duration::from_millis(1500);
    // The popup appears while the operator is still typing: for its first moment nothing
    // closes it, not even enter or esc.
    app.apply(Reply::Made(Ok((Secret::new("kweb_first".into()), "one".into()))));
    for key in [Key::Enter, Key::Esc, Key::Char('x'), Key::Quit] {
        app.on_key(key);
        assert!(matches!(app.mode, Mode::Shown(ref s, _) if s.expose() == "kweb_first"), "{key:?}");
    }
    assert!(!app.quit);
    // A second key made meanwhile waits its turn instead of replacing the first.
    app.apply(Reply::Made(Ok((Secret::new("kweb_second".into()), "two".into()))));
    assert!(matches!(app.mode, Mode::Shown(ref s, _) if s.expose() == "kweb_first"));
    assert_eq!(app.more_keys.len(), 1);
    // Once the moment has passed, enter closes the first and the second is shown, held anew.
    app.shown_at = Some(Instant::now() - app.hold - Duration::from_millis(10));
    app.on_key(Key::Enter);
    assert!(matches!(app.mode, Mode::Shown(ref s, ref l) if s.expose() == "kweb_second" && l == "two"));
    app.on_key(Key::Enter);
    assert!(matches!(app.mode, Mode::Shown(..)), "the second is held for its own first moment");
    app.shown_at = Some(Instant::now() - app.hold - Duration::from_millis(10));
    app.on_key(Key::Esc);
    assert!(matches!(app.mode, Mode::Normal));
    assert!(app.more_keys.is_empty());
    // It appears over whatever the screen was doing, a question included.
    app.on_key(Key::Char('d'));
    assert!(matches!(app.mode, Mode::Confirm(_)));
    app.apply(Reply::Made(Ok((Secret::new("kweb_third".into()), "three".into()))));
    assert!(app.on_key(Key::Char('y')).is_empty(), "the y went to the key popup, not to the question");
    assert!(matches!(app.mode, Mode::Shown(..)));
}

#[test]
fn the_key_is_drawn_whole_or_not_at_all() {
    let key = format!("kweb_0123abcd_{}", "f".repeat(64));
    let rows = |width: u16, theme: &Theme| {
        let mut app = full();
        app.tab = KEYS;
        app.hold = Duration::from_millis(1500);
        app.apply(Reply::Made(Ok((Secret::new(key.clone()), "phone".into()))));
        screen_with(&app, width, 24, theme).0
    };
    for theme in [Theme::default(), Theme { color: false, ascii: true }] {
        // Wide enough: the whole key on one row, with nothing but spaces beside it.
        for width in [78u16, 80, 100, 200] {
            let rows = rows(width, &theme);
            let row = rows.iter().find(|r| r.contains("kweb_")).expect("the key's row");
            assert_eq!(row.trim(), key, "at {width} columns");
            assert!(rows.iter().any(|r| r.contains("(one moment ...)")), "held at first");
        }
        // Too narrow: no part of the key at all, and the width it needs.
        for width in [20u16, 60, 77] {
            let rows = rows(width, &theme);
            assert!(!rows.iter().any(|r| r.contains("kweb_") || r.contains("ffff")), "at {width} columns");
            let text = rows.iter().map(|r| r.trim()).collect::<Vec<_>>().join(" ");
            assert!(text.contains("at least 78 columns"), "at {width} columns: {text}");
        }
    }
}

fn with_tunnel(configured: bool, on: bool, runs: u64) -> App {
    let mut app = full();
    app.status["public"] = json!({"on": on, "configured": configured, "runs": runs, "refused": 3,
        "trusted_proxies": if configured { json!(["172.21.0.2"]) } else { json!([]) }});
    app
}

#[test]
fn the_public_switch_asks_first_and_asks_about_the_runs() {
    let off = |cancel: bool| action(json!({"cmd": "set_public", "on": false, "cancel_public": cancel}));
    // On, no public runs: p asks, y switches off, anything else leaves it.
    let mut app = with_tunnel(true, true, 0);
    assert!(app.on_key(Key::Char('p')).is_empty(), "p alone switches nothing");
    assert!(matches!(app.mode, Mode::Confirm(Confirm::Public(false))));
    assert!(screen(&app, 80, 24).contains("Switch public access OFF"));
    assert!(app.on_key(Key::Enter).is_empty());
    assert!(matches!(app.mode, Mode::Normal));
    app.on_key(Key::Char('p'));
    assert_eq!(app.on_key(Key::Char('y')), off(false));
    // The answer is shown at once.
    app.apply(Reply::Admin(
        Tag::Action,
        Ok(json!({"ok": true, "cancelled": 0,
            "public": {"on": false, "configured": true, "runs": 0, "refused": 0, "trusted_proxies": ["172.21.0.2"]}})),
    ));
    assert!(message(&app).starts_with("public access OFF"));
    let seen = screen(&app, 80, 24);
    assert!(seen.lines().next().unwrap().contains("public OFF") && seen.contains("public access OFF"), "{seen}");
    // Off: p asks, y switches on. From the Tunnel and the Settings tab too.
    for tab in ['5', '6', '1'] {
        app.on_key(Key::Char(tab));
        app.on_key(Key::Char('p'));
        assert!(matches!(app.mode, Mode::Confirm(Confirm::Public(true))), "tab {tab}");
        app.on_key(Key::Esc);
    }
    app.on_key(Key::Char('p'));
    assert_eq!(app.on_key(Key::Char('y')), action(json!({"cmd": "set_public", "on": true})));
    // Public runs are going: after the y, what becomes of them is asked, with three answers.
    for (answer, jobs, mode_stays) in [
        (Key::Char('y'), off(true), false),
        (Key::Char('n'), off(false), false),
        (Key::Esc, vec![], false),
        (Key::Enter, vec![], true),
        (Key::Char('x'), vec![], true),
    ] {
        let mut app = with_tunnel(true, true, 2);
        app.on_key(Key::Char('p'));
        assert!(app.on_key(Key::Char('y')).is_empty(), "the first y only leads to the second question");
        assert!(matches!(app.mode, Mode::Confirm(Confirm::CancelPublic(2))));
        let seen = screen(&app, 80, 24);
        assert!(seen.contains("2 runs that came in through the tunnel are still going"), "{seen}");
        assert!(
            seen.contains("[y] switch off and cancel them") && seen.contains("[esc] leave public access on"),
            "{seen}"
        );
        assert_eq!(app.on_key(answer), jobs, "{answer:?}");
        assert_eq!(matches!(app.mode, Mode::Confirm(Confirm::CancelPublic(2))), mode_stays, "{answer:?}");
    }
    // Not on the tabs that have nothing to do with it.
    for tab in ['2', '3', '4', '7'] {
        let mut app = with_tunnel(true, true, 0);
        app.on_key(Key::Char(tab));
        app.on_key(Key::Char('p'));
        assert!(matches!(app.mode, Mode::Normal), "tab {tab}");
    }
    // Without a trusted proxy there is nothing to switch, and that is said instead of asked.
    for on in [true, false] {
        let mut app = with_tunnel(false, on, 0);
        assert!(app.on_key(Key::Char('p')).is_empty());
        assert!(matches!(app.mode, Mode::Normal), "there is nothing to confirm");
        assert!(message(&app).contains("no trusted proxy configured, nothing is public"));
        for tab in [OVERVIEW, TUNNEL] {
            app.tab = tab;
            assert!(screen(&app, 140, 40).contains("no trusted proxy configured, nothing is public"), "tab {tab}");
        }
        assert!(screen(&app, 80, 24).lines().next().unwrap().contains("public n/a"));
    }
}

#[test]
fn filters_narrow_a_list_and_what_is_done_is_done_to_what_is_shown() {
    let mut app = full();
    app.on_key(Key::Char('2'));
    app.on_key(Key::Down);
    app.on_key(Key::Char('/'));
    assert!(matches!(app.mode, Mode::Filter));
    typed(&mut app, "dIRect");
    assert_eq!(app.runs_filter, "dIRect");
    assert_eq!(app.runs_view().len(), 2, "by any field, whatever the case");
    assert_eq!(app.run_sel, 0, "the selection starts at the top of what is left");
    let seen = screen(&app, 80, 24);
    assert!(seen.contains("filter: dIRect_ (2 of 3)") && !seen.contains("9e777fbd"), "{seen}");
    // While typing, letters are text: q does not quit, numbers do not change tabs.
    typed(&mut app, "q1");
    assert!(!app.quit && app.tab == RUNS && app.runs_view().is_empty());
    assert!(screen(&app, 80, 24).contains("No run matches the filter"));
    app.on_key(Key::Backspace);
    app.on_key(Key::Backspace);
    app.on_key(Key::Enter);
    assert!(matches!(app.mode, Mode::Normal) && app.runs_filter == "dIRect");
    assert!(screen(&app, 80, 24).contains("filter: dIRect (2 of 3; esc clears)"));
    // The second of the two that are shown is cancelled, not the second of all.
    app.on_key(Key::Down);
    app.on_key(Key::Char('c'));
    assert!(matches!(app.mode, Mode::Confirm(Confirm::Cancel(ref id)) if id == "cccc3333"));
    app.on_key(Key::Esc);
    // The Overview shows every run whatever the Runs tab's filter is.
    app.on_key(Key::Char('1'));
    assert!(screen(&app, 80, 24).contains("9e777fbd"));
    app.on_key(Key::Char('2'));
    app.on_key(Key::Esc);
    assert!(app.runs_filter.is_empty() && app.runs_view().len() == 3);
    // Esc while typing clears it too.
    app.on_key(Key::Char('/'));
    typed(&mut app, "zzz");
    app.on_key(Key::Esc);
    assert!(app.runs_filter.is_empty() && matches!(app.mode, Mode::Normal));
    // Keys, the Tunnel tab's two lists (each its own), the log.
    app.on_key(Key::Char('3'));
    app.on_key(Key::Char('/'));
    typed(&mut app, "revoked");
    app.on_key(Key::Enter);
    assert_eq!(app.keys_view().iter().map(|k| k.label.as_str()).collect::<Vec<_>>(), ["old-tablet"]);
    app.on_key(Key::Char('5'));
    app.on_key(Key::Char('/'));
    typed(&mut app, "blocked");
    app.on_key(Key::Enter);
    assert_eq!(app.recent_view().len(), 2, "by its state too");
    app.on_key(Key::Tab);
    app.on_key(Key::Char('/'));
    typed(&mut app, "2001");
    app.on_key(Key::Enter);
    assert_eq!((app.blocked_view(), app.recent_view().len()), (vec![net("2001:db8:1:2::/64")], 2));
    app.on_key(Key::Char('7'));
    app.on_key(Key::Char('/'));
    typed(&mut app, "locked out");
    app.on_key(Key::Enter);
    assert_eq!(app.log_view().len(), 1);
    let seen = screen(&app, 80, 24);
    assert!(seen.contains("filter: locked out (1 of 33; esc clears)") && !seen.contains("POST"), "{seen}");
    // Where there is no list to narrow, / does nothing.
    for tab in ['1', '4', '6'] {
        app.on_key(Key::Char(tab));
        app.on_key(Key::Char('/'));
        assert!(matches!(app.mode, Mode::Normal), "tab {tab}");
    }
}

#[test]
fn details_show_everything_of_a_row_and_nothing_of_a_request() {
    let mut app = full();
    app.on_key(Key::Char('2'));
    app.on_key(Key::Down);
    app.on_key(Key::Enter);
    let Mode::Details(title, lines) = &app.mode else { panic!("no details") };
    assert_eq!(title, "Run bbbb2222");
    for (name, value) in [
        ("model", "claude-sonnet-4-5"),
        ("key", "claude-code-laptop"),
        ("came in", "directly (LAN or this machine)"),
        ("waiting for tool results", "for 3m"),
        ("tools offered", "41"),
        ("system prompt, bytes", "18234"),
    ] {
        assert!(lines.contains(&(name.to_string(), value.to_string())), "{name}: {lines:?}");
    }
    let seen = screen(&app, 80, 24);
    assert!(
        seen.contains("key: claude-code-laptop") && seen.contains("model: claude-sonnet-4-5"),
        "whole, where the list had to shorten them: {seen}"
    );
    assert!(
        app.on_key(Key::Char('c')).is_empty() && matches!(app.mode, Mode::Normal),
        "any key closes it and does nothing else"
    );
    app.on_key(Key::Home);
    app.on_key(Key::Enter);
    assert!(
        matches!(&app.mode, Mode::Details(_, lines) if lines.contains(&("came in".to_string(), "through the tunnel (a trusted proxy)".to_string())))
    );
    app.on_key(Key::Esc);
    // An address: when, how often, what it showed, and whether it is blocked.
    app.on_key(Key::Char('5'));
    app.on_key(Key::Down);
    app.on_key(Key::Enter);
    let Mode::Details(title, lines) = &app.mode else { panic!("no details") };
    assert_eq!(title, "Address 2001:db8:1:2::/64");
    assert!(lines.contains(&("locked out by the gateway".to_string(), "yes, now".to_string())));
    assert!(lines.contains(&("blocked at Cloudflare".to_string(), "yes, by 2001:db8:1:2::/64".to_string())));
    assert!(
        lines
            .iter()
            .any(|(name, value)| name == "last seen" && value.starts_with("2026-11-") && value.ends_with("(60s ago)")),
        "{lines:?}"
    );
    app.on_key(Key::Esc);
    app.on_key(Key::Tab);
    app.on_key(Key::Enter);
    assert!(matches!(&app.mode, Mode::Details(title, lines) if title == "Blocked 198.51.100.0/24"
        && lines.contains(&("recent addresses it covers".to_string(), "1".to_string()))));
    app.on_key(Key::Esc);
    // Usage: the exact numbers behind the short ones.
    app.on_key(Key::Char('4'));
    app.on_key(Key::Enter);
    assert!(matches!(&app.mode, Mode::Details(title, lines) if title.starts_with("Usage of total")
        && lines.contains(&("cache-read tokens".to_string(), "7924000".to_string()))));
    app.on_key(Key::Esc);
    // The config and how clients connect; the key is a placeholder, never a real one.
    app.on_key(Key::Char('6'));
    app.on_key(Key::Char('i'));
    let Mode::Details(_, lines) = &app.mode else { panic!("no config") };
    assert!(lines.contains(&(
        "Claude Code".to_string(),
        "ANTHROPIC_BASE_URL=http://192.168.1.3:18090 ANTHROPIC_API_KEY=<your key> claude".to_string()
    )));
    assert!(lines.contains(&(
        "OpenAI clients".to_string(),
        "base URL http://192.168.1.3:18090/v1, API key <your key>".to_string()
    )));
    assert!(lines
        .iter()
        .any(|(name, value)| name == "limits" && value.contains("max-body 33554432") && value.contains("lockout 300")));
    assert!(lines.contains(&("trusted proxies".to_string(), "172.21.0.2".to_string())));
    // From the Overview, enter goes to the runs.
    app.on_key(Key::Esc);
    app.on_key(Key::Char('1'));
    app.on_key(Key::Enter);
    assert_eq!(app.tab, RUNS);
}

#[test]
fn self_tests_ask_first_and_a_restart_starts_the_log_anew() {
    let mut app = full();
    app.on_key(Key::Char('6'));
    assert_eq!(app.on_key(Key::Char('v')), vec![admin(Tag::Health, json!({"cmd": "health"}))]);
    app.apply(Reply::Admin(Tag::Health, Ok(json!({"cli_version": "2.1.0 (Claude Code)"}))));
    assert!(screen(&app, 80, 24).contains("CLI version 2.1.0 (Claude Code)"));
    assert!(app.on_key(Key::Char('T')).is_empty(), "a real model call is asked for first");
    assert!(matches!(app.mode, Mode::Confirm(Confirm::SelfTest("tools"))));
    assert!(flat(&screen(&app, 80, 24)).contains("It is a real model call (a tool round) and uses a slot."));
    assert!(app.on_key(Key::Char('n')).is_empty());
    app.on_key(Key::Char('t'));
    assert_eq!(app.on_key(Key::Char('y')), vec![admin(Tag::SelfTest, json!({"cmd": "selftest", "kind": "text"}))]);
    assert!(app.selftest_running && flat(&screen(&app, 70, 40)).contains("self-test running, up to two minutes"));
    // A second one is not started beside it.
    app.on_key(Key::Char('T'));
    assert!(matches!(app.mode, Mode::Normal) && message(&app).contains("running already"));
    app.apply(Reply::Admin(
        Tag::SelfTest,
        Ok(json!({"pass": true, "why": "the model answered", "millis": 812, "model": "haiku"})),
    ));
    assert_eq!(app.message, Some(("self-test passed: the model answered (812 ms)".to_string(), Level::Good)));
    assert!(
        !app.selftest_running
            && flat(&screen(&app, 70, 40)).contains("self-test passed with haiku in 812 ms (the model answered)")
    );
    app.apply(Reply::Admin(
        Tag::SelfTest,
        Ok(json!({"pass": false, "why": "the run could not start (Busy)", "millis": 3, "model": "haiku"})),
    ));
    assert_eq!(app.message.as_ref().unwrap().1, Level::Bad);
    assert!(
        flat(&screen(&app, 70, 40)).contains("self-test FAILED with haiku in 3 ms (the run could not start (Busy))")
    );
    // The log of one gateway ...
    let status_of = |pid: u64| {
        let mut st = status();
        st["pid"] = json!(pid);
        Reply::Admin(Tag::Status, Ok(st))
    };
    let mut app = App::default();
    app.apply(status_of(100));
    app.apply(Reply::Admin(Tag::Logs, Ok(json!({"lines": [[1, "a"], [2, "b"], [900, "c"]]}))));
    app.apply(status_of(100));
    assert_eq!(app.logs.len(), 3);
    // ... and a late answer never puts old lines after new ones.
    app.apply(Reply::Admin(Tag::Logs, Ok(json!({"lines": [[2, "b"], [901, "d"]]}))));
    assert_eq!(app.logs.iter().map(|(n, _)| *n).collect::<Vec<_>>(), [1, 2, 900, 901]);
    // The gateway was restarted: its lines count from 1 again, and they are asked for from
    // the start and shown.
    app.apply(status_of(200));
    assert!(app.logs.is_empty() && app.samples.len() == 1);
    let jobs = app.poll(false);
    assert!(jobs.contains(&admin(Tag::Logs, json!({"cmd": "logs", "after": 0}))), "{jobs:?}");
    app.apply(Reply::Admin(Tag::Logs, Ok(json!({"lines": [[1, "new gateway"], [2, "second"]]}))));
    assert_eq!(app.logs.last().unwrap().1, "second");
}

#[test]
fn rates_come_from_what_the_panel_has_watched() {
    let mut app = App::default();
    let start = Instant::now();
    let at = |app: &mut App, secs: u64, requests: u64, errors: u64| {
        let mut st = status();
        st["stats"]["requests"] = json!(requests);
        st["stats"]["errors"] = json!({"invalid_api_key": errors});
        app.apply_at(Reply::Admin(Tag::Status, Ok(st)), start + Duration::from_secs(secs));
    };
    at(&mut app, 0, 100, 0);
    assert!(app.rates().is_none(), "one look is no rate");
    at(&mut app, 1, 101, 0);
    assert!(app.rates().is_none());
    at(&mut app, 30, 130, 3);
    let (requests, errors) = app.rates().unwrap();
    assert!((requests - 60.0).abs() < 0.01 && (errors - 6.0).abs() < 0.01, "{requests} {errors}");
    assert_eq!(app.activity(10), [1, 29]);
    // Only the last minute counts.
    at(&mut app, 120, 130, 3);
    at(&mut app, 150, 140, 3);
    let (requests, errors) = app.rates().unwrap();
    assert!((requests - 20.0).abs() < 0.01 && errors == 0.0, "{requests} {errors}");
    assert_eq!(app.activity(2), [0, 10]);
    // And it stays bounded.
    for i in 0..1000 {
        at(&mut app, 200 + i, 140, 3);
    }
    assert!(app.samples.len() <= 240);
}

#[test]
fn blocking_at_cloudflare_says_what_will_change_and_asks() {
    let mut app = full();
    app.on_key(Key::Char('5'));
    // The selected recent address: the question is the sentence of what will change.
    assert!(app.on_key(Key::Char('b')).is_empty(), "b alone changes nothing");
    let Mode::Confirm(Confirm::Block { net: asked, sentence, overwrite: false }) = &app.mode else {
        panic!("{:?}", app.mode)
    };
    assert_eq!(*asked, net("203.0.113.9"));
    assert!(sentence.starts_with("Block 203.0.113.9 at Cloudflare? This changes the gateway's rule in zone 0123456789abcdef0123456789abcdef from 2 addresses to 3 addresses"), "{sentence}");
    assert!(sentence.ends_with("The zone's 1 other custom rule is not touched."), "{sentence}");
    let seen = screen(&app, 80, 24);
    assert!(
        seen.contains("from 2 addresses to 3 addresses") && seen.contains("custom rule is not touched."),
        "the whole sentence is on the screen: {seen}"
    );
    assert!(app.on_key(Key::Enter).is_empty() && matches!(app.mode, Mode::Normal), "enter is a no");
    app.on_key(Key::Char('b'));
    assert_eq!(app.on_key(Key::Char('y')), [Job::CfChange { net: net("203.0.113.9"), block: true, overwrite: false }]);
    assert!(app.cf.busy);
    // While that is under way nothing else is started.
    app.on_key(Key::Char('b'));
    assert!(matches!(app.mode, Mode::Normal) && message(&app).contains("one moment"));
    // What Cloudflare holds afterwards is what is shown.
    let after = snapshot(&["198.51.100.0/24", "203.0.113.9", "2001:db8:1:2::/64"]);
    assert!(app.apply(Reply::CfChanged { net: net("203.0.113.9"), block: true, result: Ok(after) }).is_empty());
    assert_eq!(
        app.message,
        Some(("blocked 203.0.113.9 at Cloudflare, which now holds 3 blocked addresses".to_string(), Level::Good))
    );
    assert!(!app.cf.busy && app.blocked_view().len() == 3);
    assert!(screen(&app, 80, 24).contains("Blocked at Cloudflare (3)"));
    // It is blocked now: said, not asked.
    app.on_key(Key::Char('b'));
    assert!(matches!(app.mode, Mode::Normal) && message(&app) == "203.0.113.9 is blocked already");
    app.on_key(Key::Down);
    app.on_key(Key::Char('b'));
    assert_eq!(message(&app), "2001:db8:1:2::/64 is blocked already");
    app.on_key(Key::Down);
    app.on_key(Key::Char('b'));
    assert_eq!(message(&app), "198.51.100.4 is blocked already, by 198.51.100.0/24");
    // The proxy's own address is no client.
    app.on_key(Key::End);
    app.on_key(Key::Char('b'));
    assert!(matches!(app.mode, Mode::Normal) && message(&app).contains("the trusted proxy's own address"));
    // An address typed in: checked, made plain, asked.
    app.on_key(Key::Char('a'));
    assert!(matches!(app.mode, Mode::Input(Input::Address, _)));
    typed(&mut app, "example.org");
    app.on_key(Key::Enter);
    assert!(
        matches!(app.mode, Mode::Normal)
            && message(&app).starts_with("an address is an IPv4 or IPv6 address or a CIDR")
    );
    app.on_key(Key::Char('a'));
    typed(&mut app, " 192.0.2.77/24 ");
    assert!(app.on_key(Key::Enter).is_empty());
    assert!(
        matches!(&app.mode, Mode::Confirm(Confirm::Block { net: n, sentence, .. }) if *n == net("192.0.2.0/24") && sentence.starts_with("Block 192.0.2.0/24 "))
    );
    assert_eq!(app.on_key(Key::Char('y')), [Job::CfChange { net: net("192.0.2.0/24"), block: true, overwrite: false }]);
    // It failed: said, and what Cloudflare holds is read again rather than assumed.
    let jobs = app.apply(Reply::CfChanged { net: net("192.0.2.0/24"), block: true, result: Err("Cloudflare refused the change (403): the API token may read the zone's custom rules but not change them. Give the token the permission Zone > Zone WAF > Edit for this zone.".into()) });
    assert_eq!(jobs, [Job::CfRead]);
    assert_eq!(app.message.as_ref().unwrap().1, Level::Bad);
    let seen = screen(&app, 80, 24);
    assert!(flat(&seen).contains("not blocked: Cloudflare refused the change (403): the API token may read the zone's custom rules but not change them. Give the token the permission Zone > Zone WAF > Edit for this zone."), "a long message takes the lines it needs: {seen}");
    app.apply(Reply::Cf(Ok(snapshot(&["198.51.100.0/24", "203.0.113.9"]))));
    // Unblock: the selected blocked address, asked, and the last one deletes the rule.
    app.on_key(Key::Char('u'));
    assert!(matches!(app.mode, Mode::Confirm(Confirm::Unblock { .. })), "u works on the blocked list from either list");
    app.on_key(Key::Esc);
    app.on_key(Key::Tab);
    app.on_key(Key::Down);
    app.on_key(Key::Char('u'));
    let Mode::Confirm(Confirm::Unblock { net: asked, sentence }) = &app.mode else { panic!("{:?}", app.mode) };
    assert!(*asked == net("203.0.113.9") && sentence.contains("from 2 addresses to 1 address"), "{sentence}");
    assert_eq!(app.on_key(Key::Char('y')), [Job::CfChange { net: net("203.0.113.9"), block: false, overwrite: false }]);
    app.apply(Reply::CfChanged { net: net("203.0.113.9"), block: false, result: Ok(snapshot(&["198.51.100.0/24"])) });
    assert_eq!(message(&app), "unblocked 203.0.113.9 at Cloudflare, which now holds 1 blocked address");
    app.on_key(Key::Char('u'));
    assert!(
        matches!(&app.mode, Mode::Confirm(Confirm::Unblock { sentence, .. }) if sentence.contains("deletes the gateway's rule"))
    );
    app.on_key(Key::Char('y'));
    app.apply(Reply::CfChanged { net: net("198.51.100.0/24"), block: false, result: Ok(snapshot(&[])) });
    app.on_key(Key::Char('u'));
    assert!(matches!(app.mode, Mode::Normal) && message(&app).contains("no blocked address is selected"));
    assert!(screen(&app, 80, 24).contains("No address is blocked at Cloudflare"));
    // r reads again, both the addresses and Cloudflare.
    app.waiting.clear();
    let jobs = app.on_key(Key::Char('r'));
    assert!(jobs.contains(&Job::CfRead) && jobs.contains(&admin(Tag::Recent, json!({"cmd": "recent"}))), "{jobs:?}");
}

#[test]
fn without_cloudflare_or_with_a_rule_changed_by_hand_nothing_is_changed_blindly() {
    // Not set up: the tab works, says in one line how to set it up, and b, a, u, r say it again.
    let mut app = full();
    app.cf_settings = None;
    app.cf_note = crate::cloudflare::HOW_TO_ENABLE.to_string();
    app.cf = Cf::default();
    app.on_key(Key::Char('5'));
    let seen = screen(&app, 140, 40);
    assert!(seen.contains("Cloudflare to block addresses at Cloudflare give --cloudflare-zone <zone id>"), "{seen}");
    assert!(
        seen.contains("public access ON") && seen.contains("203.0.113.9"),
        "the switch and the addresses are there all the same"
    );
    for key in ['b', 'a', 'u', 'r'] {
        let jobs = app.on_key(Key::Char(key));
        assert!(!jobs.iter().any(|j| matches!(j, Job::CfRead | Job::CfChange { .. })), "{key}");
        assert!(
            matches!(app.mode, Mode::Normal) && message(&app).contains("--cloudflare-zone"),
            "{key}: {}",
            message(&app)
        );
    }
    // Set up wrongly: the reason stands in the same place.
    app.cf_note = "--cloudflare-zone is the zone's id: 32 hex digits (the zone's Overview page shows it)".into();
    assert!(flat(&screen(&app, 80, 24))
        .contains("Blocking is not set up: --cloudflare-zone is the zone's id: 32 hex digits"));
    // What Cloudflare holds could not be read: shown in the list's place, and nothing is changed blindly.
    let mut app = full();
    app.on_key(Key::Char('5'));
    app.apply(Reply::Cf(Err("Cloudflare refused to show the zone's custom rules (403): the API token lacks the permission Zone > Zone WAF > Edit for this zone (or the zone id is another zone's).".into())));
    let seen = screen(&app, 80, 24);
    assert!(seen.contains("could not be read (see below; r reads again)") && flat(&seen).contains("the API token lacks the permission Zone > Zone WAF > Edit for this zone (or the zone id is another zone's)."), "{seen}");
    app.on_key(Key::Char('b'));
    assert!(matches!(app.mode, Mode::Normal) && message(&app).contains("could not be read"));
    // The rule was changed by hand: it is shown, and replacing it takes two questions.
    let mut app = full();
    app.on_key(Key::Char('5'));
    let edited = Snapshot {
        ruleset: "r1".into(),
        others: 1,
        rule: Rule::Edited {
            id: "x1".into(),
            expression: "(ip.src eq 1.2.3.4)".into(),
            why: "it does not start as the gateway writes it".into(),
        },
    };
    app.apply(Reply::Cf(Ok(edited)));
    let seen = screen(&app, 80, 24);
    assert!(
        seen.contains("the gateway's rule was changed by hand")
            && flat(&seen).contains(
                "is not overwritten: it does not start as the gateway writes it. Its expression: (ip.src eq 1.2.3.4) ."
            ),
        "{seen}"
    );
    app.on_key(Key::Char('u'));
    assert!(matches!(app.mode, Mode::Normal), "there is no list to unblock from");
    app.on_key(Key::Char('b'));
    assert!(
        matches!(&app.mode, Mode::Confirm(Confirm::Block { overwrite: true, sentence, .. }) if sentence.contains("REPLACES") && sentence.contains("(ip.src eq 1.2.3.4)"))
    );
    assert!(app.on_key(Key::Char('y')).is_empty(), "the first y only leads to the second question");
    assert!(
        matches!(&app.mode, Mode::Confirm(Confirm::Overwrite { expression, .. }) if expression == "(ip.src eq 1.2.3.4)")
    );
    let seen = screen(&app, 80, 24);
    assert!(flat(&seen).contains("Once more, because it cannot be undone from here: replace the rule that was changed by hand? Its expression, (ip.src eq 1.2.3.4) , is lost and the rule will block only 203.0.113.9."), "{seen}");
    assert!(app.on_key(Key::Enter).is_empty() && matches!(app.mode, Mode::Normal), "and enter is still a no");
    app.on_key(Key::Char('b'));
    app.on_key(Key::Char('y'));
    assert_eq!(app.on_key(Key::Char('y')), [Job::CfChange { net: net("203.0.113.9"), block: true, overwrite: true }]);
}

#[test]
fn the_mouse_goes_where_the_keys_go() {
    let mut app = full();
    let click = |app: &mut App, find: &dyn Fn(&Hits) -> ratatui::layout::Rect| {
        let (_, hits) = screen_with(app, 80, 24, &Theme::default());
        let r = find(&hits);
        app.on_mouse(Mouse::Click(r.x + 1, r.y), &hits)
    };
    // A click on a tab goes there (and asks what the tab needs, as the key does).
    let jobs = click(&mut app, &|h| h.tabs.iter().find(|(_, tab)| *tab == TUNNEL).unwrap().0);
    assert_eq!(app.tab, TUNNEL);
    assert!(jobs.contains(&admin(Tag::Recent, json!({"cmd": "recent"}))));
    // A click on a row selects it, in the list it belongs to.
    click(&mut app, &|h| h.rows.iter().find(|(_, id, n)| *id == ListId::Blocked && *n == 1).unwrap().0);
    assert_eq!((app.focus, app.blocked_sel), (Focus::Blocked, 1));
    click(&mut app, &|h| h.rows.iter().find(|(_, id, n)| *id == ListId::Recent && *n == 3).unwrap().0);
    assert_eq!((app.focus, app.recent_sel), (Focus::Recent, 3));
    // The wheel moves in the list under it, three rows a notch, and keeps what was said on the screen.
    app.message = Some(("blocked".into(), Level::Good));
    let (_, hits) = screen_with(&app, 80, 24, &Theme::default());
    let over = |id: ListId| hits.lists.iter().find(|(_, list)| *list == id).unwrap().0;
    app.on_mouse(Mouse::WheelUp(over(ListId::Recent).x + 3, over(ListId::Recent).y + 2), &hits);
    assert_eq!(app.recent_sel, 0);
    app.on_mouse(Mouse::WheelDown(over(ListId::Blocked).x + 3, over(ListId::Blocked).y + 1), &hits);
    assert_eq!((app.focus, app.blocked_sel, app.recent_sel), (Focus::Blocked, 1, 0));
    assert!(app.message.is_some());
    // A question's choices can be clicked; a click anywhere else answers nothing.
    app.on_key(Key::Char('u'));
    assert!(matches!(app.mode, Mode::Confirm(_)));
    let (_, hits) = screen_with(&app, 80, 24, &Theme::default());
    assert_eq!(hits.buttons.len(), 2);
    assert!(app.on_mouse(Mouse::Click(0, 0), &hits).is_empty() && matches!(app.mode, Mode::Confirm(_)));
    assert!(app.on_mouse(Mouse::WheelDown(5, 5), &hits).is_empty() && matches!(app.mode, Mode::Confirm(_)));
    let no = hits.buttons.iter().find(|(_, key)| *key == Key::Char('n')).unwrap().0;
    app.on_mouse(Mouse::Click(no.x + 2, no.y), &hits);
    assert!(matches!(app.mode, Mode::Normal) && message(&app) == "left as it was");
    app.on_key(Key::Char('u'));
    let (_, hits) = screen_with(&app, 80, 24, &Theme::default());
    let yes = hits.buttons.iter().find(|(_, key)| *key == Key::Char('y')).unwrap().0;
    assert_eq!(
        app.on_mouse(Mouse::Click(yes.x + 2, yes.y), &hits),
        [Job::CfChange { net: net("2001:db8:1:2::/64"), block: false, overwrite: false }]
    );
    // Every list row that is drawn is found again by its place.
    for (tab, id, sel) in
        [(RUNS, ListId::Runs, 2), (KEYS, ListId::Keys, 3), (USAGE, ListId::Usage, 1), (SETTINGS, ListId::Limits, 14)]
    {
        app.tab = tab;
        click(&mut app, &|h| h.rows.iter().find(|(_, list, n)| *list == id && *n == sel).unwrap().0);
        let now = [app.run_sel, app.key_sel, app.usage_sel, app.limit_sel];
        assert!(now.contains(&sel), "{id:?}");
    }
}

// ---- what is drawn ----

/// The text of a screen without its frames and line ends, so that a sentence that was wrapped
/// reads as one.
fn flat(text: &str) -> String {
    let edge = |c: char| c == '│' || c == '|' || c.is_whitespace();
    text.lines().map(|l| l.trim_matches(edge)).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ")
}

/// The rows where text was shortened: nothing is ever cut without the mark, so a screen
/// without the mark has everything it was given.
fn shortened(text: &str) -> Vec<&str> {
    text.lines().filter(|l| l.contains('…')).collect()
}

#[test]
fn every_tab_fits_an_80x24_window_and_a_wide_one() {
    let app = full();
    let at = |tab: usize, width: u16, height: u16| {
        let mut app = full();
        app.tab = tab;
        let text = screen(&app, width, height);
        let rows: Vec<&str> = text.lines().collect();
        assert_eq!(rows.len(), height as usize);
        // The frame: the state in the first line, every tab's name in the second, the keys in the last.
        assert!(
            rows[0].contains("UP 3h12m")
                && rows[0].contains("public ON")
                && rows[0].contains("runs 3/8")
                && rows[0].contains("waiting 1")
                && rows[0].contains("lockouts 1"),
            "{}",
            rows[0]
        );
        for (i, name) in TABS.iter().enumerate() {
            assert!(rows[1].contains(&format!("{} {name}", i + 1)), "{}", rows[1]);
        }
        assert!(rows[1].contains(&format!("[{} {}]", tab + 1, TABS[tab])));
        assert!(rows[height as usize - 1].ends_with("? help  q quit"), "{}", rows[height as usize - 1]);
        // Every key of the tab is in the footer, by its own words.
        for hint in tab_hints(tab) {
            assert!(
                text.contains(&format!("{} {}", hint.key, hint.short)),
                "tab {tab} at {width}: {} {}\n{text}",
                hint.key,
                hint.short
            );
        }
        text
    };
    let _ = &app;
    for (width, height) in [(80u16, 24u16), (140, 40)] {
        let wide = width >= 140;
        // Overview: is it healthy, who is using it, is anything stuck.
        let text = at(OVERVIEW, width, height);
        for part in [
            "● UP 3h12m",
            "version 0.1.0",
            "pid 45884",
            "listen http://192.168.1.3:18090/v1",
            "public access ON",
            "through 172.21.0.2",
            "public runs 1",
            "runs 3 of 8 in use",
            "waiting for tool results 1 (longest 3m)",
            "locked-out addresses 1",
            "keys required: 3 named, 0 unnamed",
            "requests 412",
            "runs started 97",
            "busy (429) 2",
            "errors 9: invalid_api_key 7, rate_limit_exceeded 2",
            "36 requests/min, 0 errors/min",
            "Runs in progress (3)",
            "9e777fbd",
            "tunnel",
            "direct",
            "phone",
            "haiku",
            "messages",
            "15m",
            "3m",
            "responses",
        ] {
            assert!(text.contains(part), "overview at {width}x{height}: {part}\n{text}");
        }
        if wide {
            assert!(
                text.contains("claude-code-laptop") && text.contains("claude-sonnet-4-5") && text.contains("anthropic")
            );
            assert!(
                text.contains("why runs ended: cancelled 3, done 90")
                    && text.contains("runs by model: haiku 60, sonnet 37")
            );
            assert!(shortened(&text).is_empty(), "{:?}", shortened(&text));
        } else {
            // Only the two long names in the list give way, visibly; enter on the Runs tab shows them whole.
            assert_eq!(shortened(&text).len(), 1, "{:?}", shortened(&text));
            assert!(text.contains("claude-code-…") && text.contains("claude-sonne…"));
        }
        let text = at(RUNS, width, height);
        for part in ["Runs (3)", "▶ 9e777fbd", "bbbb2222", "cccc3333", "waiting", "via", "route"] {
            assert!(text.contains(part), "runs at {width}: {part}\n{text}");
        }
        assert_eq!(shortened(&text).len(), usize::from(!wide));
        let text = at(KEYS, width, height);
        for part in [
            "Keys (4)",
            "The keys file /home/me/.config/model-gateway/keys.json",
            "8868ca11",
            "phone",
            "live",
            "expires 2100-01-01",
            "revoked 2026-11-18",
            "old-tablet",
            "its own limits",
        ] {
            assert!(text.contains(part), "keys at {width}: {part}\n{text}");
        }
        if wide {
            assert!(
                text.contains("max 2 runs; routes chat,responses")
                    && text.contains("models haiku,sonnet")
                    && text.contains("claude-code-laptop")
            );
            assert!(shortened(&text).is_empty());
        }
        let text = at(USAGE, width, height);
        for part in [
            "Usage by key, the last 14 days (UTC), live",
            "requests",
            "cached",
            "total",
            "412",
            "97",
            "phone",
            "300",
            "20m",
        ] {
            assert!(text.contains(part), "usage at {width}: {part}\n{text}");
        }
        // Exact numbers where there is room, short ones where there is not.
        assert!(
            text.contains(if wide { "7924000" } else { "7.9M" })
                && text.contains(if wide { "105332" } else { "105.3k" }),
            "{text}"
        );
        let text = at(TUNNEL, width, height);
        for part in [
            "public access ON",
            "requests through 172.21.0.2 are let in",
            "public runs now 1",
            "Cloudflare zone 0123456789abcdef0123456789abcdef for gateway.example.org",
            "blocked 2; 1 other rule in the zone, never touched",
            "▶ Recent public addresses (5; in memory only, the last 256)",
            "203.0.113.9",
            "212",
            "phone",
            "2001:db8:1:2::/64",
            "locked out",
            "LOCKED BLOCKED",
            "198.51.100.4",
            "wrong key",
            "BLOCKED",
            "192.0.2.77",
            "not asked",
            "172.21.0.2",
            "no key",
            "proxy",
            "2h46m",
            "Blocked at Cloudflare (2)",
            "198.51.100.0/24",
            "1 recent",
        ] {
            assert!(text.contains(part), "tunnel at {width}: {part}\n{text}");
        }
        assert!(shortened(&text).is_empty(), "{:?}", shortened(&text));
        let text = at(SETTINGS, width, height);
        for (name, value) in app.live_limits() {
            assert!(
                text.lines().any(|l| l.contains(&name) && l.contains(&value)),
                "settings at {width}: {name} {value}\n{text}"
            );
        }
        for part in [
            "Live limits",
            "▶ max-runs",
            "new runs taken (d drains)",
            "CLI /home/me/.local/bin/claude",
            "CLI version not asked (v asks)",
            "self-test not run",
        ] {
            assert!(text.contains(part), "settings at {width}: {part}\n{text}");
        }
        assert!(shortened(&text).is_empty());
        let text = at(LOG, width, height);
        for part in [
            "Log (following)",
            "an address was locked out after too many wrong keys",
            "2026-12-02T09:42:29Z api POST /v1/chat/completions 200 1234ms 345B",
            "sys=120 fmt=no",
        ] {
            assert!(text.contains(part), "log at {width}: {part}\n{text}");
        }
        assert_eq!(text.contains("older"), !wide, "what is above is said where there is something above");
        assert!(shortened(&text).is_empty(), "long lines are wrapped, not cut");
    }
}

#[test]
fn lists_scroll_with_the_selection_and_say_what_is_out_of_sight() {
    let mut app = full();
    let run = |n: usize| json!({"id": format!("{n:08x}"), "model": "haiku", "route": "chat", "protocol": "openai", "key": format!("key-{n}"), "age_secs": n, "parked_secs": null, "public": n < 20});
    app.status["runs"] = json!((0..40).map(run).collect::<Vec<_>>());
    // The Overview shows the first of them and says how many more there are, and where.
    let text = screen(&app, 80, 24);
    assert!(text.contains("Runs in progress (40)") && text.contains("more (2 Runs shows all)"), "{text}");
    app.on_key(Key::Char('2'));
    let text = screen(&app, 80, 24);
    assert!(text.contains("▶ 00000000") && text.contains(" more ") && !text.contains("above"), "{text}");
    app.on_key(Key::PageDown);
    app.on_key(Key::PageDown);
    let text = screen(&app, 80, 24);
    assert!(text.contains("▶ 00000014") && text.contains(" above") && text.contains("↓ 19 more"), "{text}");
    app.on_key(Key::End);
    let text = screen(&app, 80, 24);
    assert!(text.contains("▶ 00000027") && text.contains(" above") && !text.contains("more"), "{text}");
    // The log: wrapped lines, read upward, with what is above and below.
    app.on_key(Key::Char('7'));
    for _ in 0..5 {
        app.on_key(Key::Up);
    }
    let text = screen(&app, 80, 24);
    assert!(
        text.contains("Log (5 lines up; f follows)") && text.contains("↓ 5 newer") && text.contains("older"),
        "{text}"
    );
    assert!(!text.contains("locked out after"), "the newest line is out of sight now");
    // The help is longer than a small window: it scrolls, and says that there is more.
    app.on_key(Key::Char('5'));
    app.on_key(Key::Char('?'));
    let text = screen(&app, 80, 24);
    assert!(text.contains("Help: Tunnel") && text.contains("more lines: down scrolls"), "{text}");
    assert!(text.contains("On the Tunnel tab") && text.contains(&tab_hints(TUNNEL)[0].long[..30]), "{text}");
    app.on_key(Key::PageDown);
    app.on_key(Key::PageDown);
    app.on_key(Key::PageDown);
    assert!(matches!(app.mode, Mode::Help));
    let text = screen(&app, 80, 24);
    assert!(flat(&text).contains("the gateway gives the panel none.") && !text.contains("more lines"), "{text}");
    app.on_key(Key::Char('x'));
    assert!(matches!(app.mode, Mode::Normal));
    // In a tall window it is all there at once, for every tab.
    for tab in 0..TABS.len() {
        app.tab = tab;
        app.on_key(Key::Char('?'));
        let text = screen(&app, 84, 60);
        for hint in tab_hints(tab).iter().chain(GLOBAL.iter()) {
            assert!(text.contains(&hint.long[..hint.long.len().min(40)]), "tab {tab}: {}\n{text}", hint.key);
        }
        assert!(flat(&text).contains("y does it; n, esc and enter do not."));
        app.on_key(Key::Esc);
    }
}

#[test]
fn without_a_gateway_every_tab_says_what_is_the_matter_and_what_to_do() {
    for (error, says) in [
        (
            "no gateway is running with this state directory",
            vec![
                "The gateway is not running",
                "No gateway answers for the state directory",
                "/home/me/.local/state/model-gateway",
                "systemctl --user start model-gateway",
                "asks again by itself",
            ],
        ),
        (
            "unauthorized",
            vec![
                "The admin channel refused the panel",
                "does not let this panel in: unauthorized",
                "same user as the gateway",
                "--state-dir",
            ],
        ),
    ] {
        let mut app = App::default();
        // Before any answer: connecting, on every tab, never an empty screen.
        for tab in [OVERVIEW, RUNS, SETTINGS, LOG] {
            app.tab = tab;
            let text = screen(&app, 80, 24);
            assert!(
                text.lines().next().unwrap().contains("CONNECTING") && text.contains("Asking the gateway ..."),
                "{text}"
            );
        }
        app.apply(Reply::Admin(Tag::Status, Err(error.into())));
        app.apply(Reply::Keys(Ok(key_rows())));
        app.apply(Reply::UsageFile(usage_value()["usage"].clone()));
        for (width, height) in [(80, 24), (140, 40)] {
            for tab in [OVERVIEW, RUNS, SETTINGS, LOG] {
                app.tab = tab;
                let text = screen(&app, width, height);
                for part in &says {
                    assert!(text.contains(part), "{error}, tab {tab} at {width}: {part}\n{text}");
                }
                assert!(shortened(&text).is_empty());
                assert!(text.ends_with("? help  q quit"), "the keys that still work: {text}");
            }
            // The Keys and Usage tabs work from the files; the Tunnel tab says what it cannot know.
            app.tab = KEYS;
            assert!(screen(&app, width, height).contains("claude-code-l"));
            app.tab = USAGE;
            assert!(screen(&app, width, height).contains("Usage by key, the last 14 days (UTC), from the usage file"));
            assert!(!screen(&app, width, height).lines().nth(2).unwrap().contains('…'), "the title is whole");
            app.tab = TUNNEL;
            let text = screen(&app, width, height);
            assert!(
                text.contains("public access not known: the gateway is")
                    && text.contains("No gateway answers: the addresses are kept by the running gateway"),
                "{text}"
            );
        }
    }
    // A gateway on another machine: where it is, and that ssh is what does not get there.
    let mut app = App { remote: Some("me@server".into()), ..App::default() };
    assert!(screen(&app, 80, 24).contains("Asking the gateway on me@server (through ssh) ..."));
    app.apply(Reply::Admin(Tag::Status, Err("remote: ssh to me@server failed: ssh: connect to host server port 22: Connection timed out (trying again in 4 s)".into())));
    let text = screen(&app, 80, 24);
    for part in [
        "model-gateway @ me@server",
        "UNREACHABLE",
        "The gateway's machine cannot be reached",
        "Connection timed out (trying again in 4 s)",
        "with a growing wait",
    ] {
        assert!(flat(&text).contains(part), "{part}\n{text}");
    }
    app.apply(Reply::Admin(Tag::Status, Err("no gateway is running with this state directory".into())));
    let text = screen(&app, 80, 24);
    assert!(
        flat(&text).contains("ssh reaches me@server, but no gateway answers there")
            && text.contains("--remote-state-dir"),
        "{text}"
    );
    app.tab = KEYS;
    assert!(flat(&screen(&app, 80, 24)).contains("the keys of a gateway on another machine are read through it"));
    app.apply(Reply::Admin(Tag::Status, Ok(status())));
    let text = flat(&screen(&app, 80, 24));
    assert!(
        text.contains("The keys file of the gateway on me@server: /home/me/.config/model-gateway/keys.json"),
        "{text}"
    );
}

#[test]
fn without_colour_and_in_ascii_nothing_is_lost() {
    let plain = Theme { color: false, ascii: true };
    let mut app = full();
    for tab in 0..TABS.len() {
        app.tab = tab;
        for mode in [None, Some(Key::Char('?'))] {
            if let Some(key) = mode {
                app.on_key(key);
            }
            let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
            let mut hits = Hits::default();
            terminal.draw(|f| draw(f, &app, &info(), &plain, &mut hits)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            for y in 0..24 {
                for x in 0..80 {
                    let cell = &buffer[(x, y)];
                    assert!(cell.symbol().is_ascii(), "tab {tab} at {x},{y}: {:?}", cell.symbol());
                    assert!(
                        matches!(cell.fg, ratatui::style::Color::Reset)
                            && matches!(cell.bg, ratatui::style::Color::Reset),
                        "tab {tab} at {x},{y}: a colour"
                    );
                }
            }
            app.on_key(Key::Esc);
        }
    }
    // What colour says is also said in words and marks.
    app.tab = TUNNEL;
    let text = screen_with(&app, 80, 24, &plain).0.join("\n");
    for part in [
        "* UP 3h12m",
        "public ON",
        "[5 Tunnel]",
        "+ > Recent public addresses",
        "| > 203.0.113.9",
        "LOCKED BLOCKED",
        "+ Blocked at Cloudflare (2) -",
    ] {
        assert!(text.contains(part), "{part}\n{text}");
    }
    app.tab = RUNS;
    let text = screen_with(&app, 80, 24, &plain).0.join("\n");
    assert!(text.contains("claude-code-~") && text.contains("| > 9e777fbd"), "{text}");
    app.status["draining"] = json!(true);
    app.status["public"]["on"] = json!(false);
    app.tab = OVERVIEW;
    let text = screen_with(&app, 80, 24, &plain).0.join("\n");
    assert!(
        text.contains("* DRAINING: new runs are refused, follow-ups go on") && text.contains("public access OFF"),
        "{text}"
    );
    // With colour, the same screens differ only in colour and symbols: the words are the same.
    let coloured = screen(&app, 80, 24);
    assert!(
        coloured.contains("● DRAINING: new runs are refused, follow-ups go on")
            && coloured.contains("public access OFF")
    );
}

#[test]
fn every_tab_and_popup_is_drawn_in_terminals_down_to_almost_nothing() {
    let key = Secret::new(format!("kweb_0123abcd_{}", "f".repeat(64)));
    let block = Confirm::Block {
        net: net("203.0.113.9"),
        sentence: "Block 203.0.113.9 at Cloudflare? ".repeat(8),
        overwrite: false,
    };
    for theme in [Theme::default(), Theme { color: false, ascii: true }] {
        for base in [App::default(), full()] {
            let mut app = base;
            app.message =
                Some(("a message that is rather long, as the ones from Cloudflare are ".repeat(6), Level::Bad));
            for (width, height) in [(80, 24), (60, 20), (40, 12), (30, 8), (20, 6), (10, 4), (3, 2), (1, 1)] {
                for mode in [
                    Mode::Normal,
                    Mode::Help,
                    Mode::Filter,
                    Mode::Shown(key.clone(), "phone".into()),
                    Mode::Confirm(Confirm::NewKey("phone --max-runs 1 --routes chat,messages".into())),
                    Mode::Confirm(Confirm::SetLimit("max-runs".into(), "3".into())),
                    Mode::Confirm(Confirm::SelfTest("text")),
                    Mode::Confirm(Confirm::Public(false)),
                    Mode::Confirm(Confirm::CancelPublic(2)),
                    Mode::Confirm(block.clone()),
                    Mode::Confirm(Confirm::Overwrite { net: net("203.0.113.9"), expression: "x".repeat(600) }),
                    Mode::Input(Input::KeyLabel, "x".repeat(200)),
                    Mode::Input(Input::Limit("run-timeout".into()), String::new()),
                    Mode::Input(Input::Address, "2001:db8:1:2::/64".into()),
                    Mode::Details("Run bbbb2222".into(), vec![("a name that is long".into(), "v".repeat(300)); 30]),
                ] {
                    app.mode = mode;
                    for tab in 0..TABS.len() {
                        app.tab = tab;
                        let (rows, _) = screen_with(&app, width, height, &theme);
                        assert!(rows.iter().all(|r| r.chars().count() == width as usize));
                        // A key is on the screen whole or not at all, whatever the size.
                        let text = rows.concat();
                        assert!(!text.contains("kweb_") || text.contains(key.expose()), "{width}x{height}");
                    }
                }
            }
        }
    }
}

#[test]
fn what_does_not_fit_is_marked_never_just_cut() {
    use super::draw::{chip, flow, marked, wrapped};
    use ratatui::text::{Line, Span};
    let theme = Theme::default();
    let width_of = |line: &Line| line.width();
    // A line that is too long ends with the mark; one that fits is left as it is.
    let long = Line::from(vec![Span::raw("abcdef"), Span::raw("ghijkl")]);
    let out = marked(vec![long.clone(), Line::from("fits")], 8, &theme);
    assert_eq!(out[0].spans.iter().map(|s| s.content.as_ref()).collect::<String>(), "abcdefg…");
    assert_eq!(out[1], Line::from("fits"));
    assert_eq!(marked(vec![long.clone()], 12, &theme)[0], long);
    assert!(marked(vec![long.clone()], 0, &theme)[0].width() == 0);
    // Facts flow over as many lines as they need; none is dropped and none is longer than the width.
    for width in [1usize, 5, 12, 30, 80] {
        let chips = vec![
            chip("errors ", "9: invalid_api_key 7, rate_limit_exceeded 2, server_error 1", theme.bad()),
            chip("listen ", "http://192.168.1.3:18090/v1", theme.accent()),
            chip("", "UP", theme.good()),
        ];
        let lines = flow(chips, width, &theme);
        assert!(lines.iter().all(|l| width_of(l) <= width), "{width}: {lines:?}");
        let text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.to_string()))
            .collect::<String>()
            .replace(' ', "");
        for part in
            ["errors9:invalid_api_key7,rate_limit_exceeded2,server_error1", "listenhttp://192.168.1.3:18090/v1", "UP"]
        {
            assert!(text.contains(part), "{width}: {part} in {text}");
        }
        assert!(wrapped(&"word ".repeat(40), width, theme.plain()).iter().all(|l| width_of(l) <= width));
    }
}

// ---- the work behind it ----

#[test]
fn the_worker_makes_and_revokes_keys_on_the_file() {
    use super::work::{work, Backend};
    let dir = std::env::temp_dir().join(format!("gateway-tui-{}", crate::secret::random_hex(6).unwrap()));
    let backend = Backend {
        link: std::sync::Arc::new(crate::remote::Link::local(&dir.join("state"))),
        state_dir: Some(dir.join("state")),
        keys_path: dir.join("keys.json"),
        cloudflare: None,
        transport: std::sync::Arc::new(crate::cloudflare::Curl::default()),
    };
    let Reply::Made(Ok((secret, label))) = work(&backend, Job::NewKey("phone --routes messages".into())) else {
        panic!("no key made");
    };
    assert_eq!(label, "phone");
    assert!(secret.expose().starts_with("kweb_"));
    assert!(matches!(work(&backend, Job::NewKey("two words".into())), Reply::Made(Err(_))));
    assert!(matches!(work(&backend, Job::NewKey("x --routes admin".into())), Reply::Made(Err(_))));
    let Reply::Keys(Ok(keys)) = work(&backend, Job::ListKeys) else { panic!("no list") };
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].routes, Some(vec!["messages".to_string()]));
    assert!(keys[0].live() && keys[0].state() == "live" && keys[0].limits() == "routes messages");
    let Reply::Note(note) = work(&backend, Job::Revoke(keys[0].id.clone())) else { panic!("no note") };
    assert!(note.starts_with("revoked phone"));
    let Reply::UsageFile(u) = work(&backend, Job::UsageFile(7)) else { panic!("no usage") };
    assert_eq!(u["total"]["requests"], 0);
    assert!(matches!(work(&backend, Job::Admin(Tag::Status, json!({"cmd": "status"}))), Reply::Admin(_, Err(_))));
    // Without the Cloudflare settings nothing is asked of Cloudflare, and the answer says how to set them.
    let Reply::Cf(Err(why)) = work(&backend, Job::CfRead) else { panic!("asked Cloudflare") };
    assert!(why.contains("is not set up") && why.contains("--cloudflare-zone"), "{why}");
    let change = Job::CfChange { net: net("203.0.113.9"), block: true, overwrite: false };
    assert!(matches!(work(&backend, change), Reply::CfChanged { result: Err(_), .. }));
    let _ = std::fs::remove_dir_all(dir);
}
