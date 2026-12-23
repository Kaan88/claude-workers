//! The slot of a run that is over, or that was ended for a request, reaches the next request.

mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use model_gateway::admin::Client;
use model_gateway::keys::{KeyFile, KeyOptions};
use serde_json::{json, Value};
use support::*;

const SESSION: &str = "model-gateway-session: one\r\n";

fn scenarios() -> Value {
    json!({"count_beside": true, "scenarios": [
        // The gateway has sent the whole answer and gives the CLI 2 seconds to end by itself.
        {"when": "slow exit", "steps": [{"text": "answered"}, {"slow_exit": true}]},
        // The same by a process it leaves behind, which keeps its output open.
        {"when": "leave a child", "steps": [{"spawn_child": true}, {"text": "answered"}]},
        {"when": "work a while", "steps": [{"wait_for_release": true}, {"text": "done"}]},
        // The fresh run of a successor, made from the history.
        {"when": "The conversation continues after the tool results", "steps": [{"text": "fresh"}]},
        {"when": "lookup", "steps": [{"tools": [{"name": "search_mail", "input": {}}]}, {"text": "ok"}]},
    ]})
}

fn ask(text: &str) -> Value {
    json!({"model": "haiku", "messages": [user(text)], "tools": tools()})
}

fn post(g: &Gateway, key: &str, headers: &str, body: &Value) -> Resp {
    let headers = format!("Authorization: Bearer {key}\r\n{headers}");
    request_with(g.addr, "POST", "/v1/chat/completions", &headers, Some(&body.to_string()))
}

fn admin(g: &Gateway, command: Value) -> Value {
    Client::new(&g.dir.join("state")).unwrap().call(command).unwrap()
}

fn free(g: &Gateway) -> u64 {
    admin(g, json!({"cmd": "status"}))["slots"]["free"].as_u64().unwrap()
}

/// Every slot comes back. A run gives its own back last, after its process is gone and its end is
/// in the log.
fn all_free(g: &Gateway, slots: u64) {
    let start = Instant::now();
    while free(g) != slots {
        assert!(start.elapsed() < Duration::from_secs(20), "{} of {slots} slots came back: {}", free(g), g.log());
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The child that the CLI which answered `leave a child` left behind.
#[cfg(unix)]
fn child_of(g: &Gateway) -> u32 {
    let child = g.records().iter().find_map(|r| r["child_pid"].as_u64()).expect("the child's pid");
    u32::try_from(child).unwrap()
}

/// How many other CLIs there were when each one started.
fn beside(g: &Gateway) -> Vec<u64> {
    g.records().iter().map(|r| r["beside"].as_u64().unwrap()).collect()
}

/// A request that finds no room and waits. There is nothing to see of that from outside: one
/// that comes late is refused at the door for the same reason as one that waited.
fn waits(g: &Gateway, key: &str, body: &Value) -> std::net::TcpStream {
    let waiting = send(g.addr, "POST", "/v1/chat/completions", Some(key), Some(&body.to_string()), true);
    std::thread::sleep(Duration::from_millis(400));
    waiting
}

fn read(mut stream: std::net::TcpStream) -> Resp {
    use std::io::Read;
    let mut raw = Vec::new();
    stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    stream.read_to_end(&mut raw).unwrap();
    parse_response(&raw)
}

/// A directory of the test's, there as long as the gateway that reads it.
struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A gateway with one named key of at most `cap` runs, whose keys file is in `dir`.
fn with_key(dir: &Path, cap: usize, args: &[&str]) -> (Gateway, String) {
    let path = dir.join("keys.json");
    let mut keys = KeyFile::default();
    let (key, _) = keys.generate("phone", KeyOptions { max_runs: Some(cap), ..Default::default() }).unwrap();
    keys.save(&path).unwrap();
    let g = Gateway::start(scenarios(), &[&["--keys", path.to_str().unwrap()], args].concat(), None);
    (g, key.expose().into())
}

/// At the gateway's limit and at the key's, which has a slot to spare: the process of the run that
/// answered is gone when the next one starts, however often the client asks again.
#[test]
fn a_request_right_after_an_answer_waits_for_the_slot_of_the_run_that_gave_it() {
    for slots in ["1", "2"] {
        let dir = Dir(unique_dir());
        let (g, key) = with_key(&dir.0, 1, &["--max-runs", slots]);
        for round in 0..3 {
            let answer = post(&g, &key, "", &ask("slow exit"));
            assert_eq!(answer.status, 200, "{slots} slots, {round}: {}", answer.body);
        }
        assert_eq!(beside(&g), [0, 0, 0], "{slots} slots: a run started beside one that was ending");
        g.assert_no_cli_left();
        all_free(&g, slots.parse().unwrap());
    }
}

#[test]
fn a_waiting_run_is_not_ended_while_another_is_giving_its_slot_back() {
    let g = Gateway::start(scenarios(), &["--max-runs", "2"], Some(KEY));
    let first = vec![user("lookup")];
    let calls = calls_of_whole(&post(&g, KEY, "", &ask("lookup")).json());
    assert_eq!(post(&g, KEY, "", &ask("slow exit")).status, 200);
    assert_eq!(post(&g, KEY, "", &ask("hello")).status, 200);
    let answer = post(&g, KEY, "", &follow_up(&first, &calls, &[(0, "found")], false));
    assert_eq!(answer.json()["choices"][0]["message"]["content"], "ok", "{}", answer.body);
    assert_eq!(g.records().len(), 3, "the waiting run was ended: {}", g.log());
    assert!(beside(&g).iter().all(|n| *n <= 1), "more processes than slots");
    g.assert_no_cli_left();
}

/// The key's limit is lowered while its request waits for a slot: the new one holds.
#[test]
fn a_limit_lowered_while_a_request_waits_holds_for_it() {
    let dir = Dir(unique_dir());
    let path = dir.0.join("keys.json");
    let mut keys = KeyFile::default();
    let mut key = |label: &str| {
        let (key, record) = keys.generate(label, KeyOptions { max_runs: Some(2), ..Default::default() }).unwrap();
        keys.save(&path).unwrap();
        (key.expose().to_string(), record.id)
    };
    let ((phone, id), (tablet, _)) = (key("phone"), key("tablet"));
    let g = Gateway::start(scenarios(), &["--keys", path.to_str().unwrap(), "--max-runs", "2"], None);
    let busy = send(g.addr, "POST", "/v1/chat/completions", Some(&phone), Some(&ask("work a while").to_string()), true);
    g.wait_records(1);
    assert_eq!(post(&g, &tablet, "", &ask("slow exit")).status, 200);
    let waiting = waits(&g, &phone, &ask("hello"));
    let limits =
        json!({"cmd": "key_set", "name": id, "max_runs": 1, "models": null, "routes": null, "expires": "keep"});
    assert_eq!(admin(&g, limits)["max_runs"], 1);
    let refused = read(waiting);
    assert_eq!(refused.status, 429, "{}", refused.body);
    assert!(refused.body.contains("this key has as many runs as it may have"), "{}", refused.body);
    std::fs::write(g.dir.join("release"), "ok").unwrap();
    assert_eq!(read(busy).status, 200);
    g.assert_no_cli_left();
    assert_eq!(g.records().len(), 2);
    all_free(&g, 2);
}

/// How often Codex was asked for its list of models, which happens between the slot and the process.
fn asked(g: &Gateway) -> usize {
    std::fs::read_to_string(g.dir.join("catalogs.log")).unwrap_or_default().lines().count()
}

fn wait_asked(g: &Gateway, before: usize) {
    let start = Instant::now();
    while asked(g) == before {
        assert!(start.elapsed() < Duration::from_secs(20), "{}", g.log());
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Two keys of at most two runs each, and the first one's id.
fn two_keys(dir: &Path, slots: &str) -> (Gateway, String, String, String) {
    let path = dir.join("keys.json");
    let mut keys = KeyFile::default();
    let limit = || KeyOptions { max_runs: Some(2), ..Default::default() };
    let (phone, record) = keys.generate("phone", limit()).unwrap();
    let (tablet, _) = keys.generate("tablet", limit()).unwrap();
    keys.save(&path).unwrap();
    let args = [&codex_args()[..], &["--keys", path.to_str().unwrap(), "--max-runs", slots]].concat();
    (Gateway::start(scenarios(), &args, None), phone.expose().into(), tablet.expose().into(), record.id)
}

fn limit_to_one(g: &Gateway, id: &str) {
    let limits =
        json!({"cmd": "key_set", "name": id, "max_runs": 1, "models": null, "routes": null, "expires": "keep"});
    assert_eq!(admin(g, limits)["max_runs"], 1);
}

/// The key's limit is lowered when its request has a slot and only the process is still to come.
#[test]
fn a_limit_lowered_while_a_run_is_being_started_holds_for_it() {
    let dir = Dir(unique_dir());
    let (g, phone, _, id) = two_keys(&dir.0, "4");
    let busy = send(g.addr, "POST", "/v1/chat/completions", Some(&phone), Some(&ask("work a while").to_string()), true);
    g.wait_records(1);
    std::fs::write(g.dir.join("catalog-hold"), "").unwrap();
    let mut body = ask("hello");
    body["model"] = json!(CODEX_MODEL);
    let before = asked(&g);
    let starting = send(g.addr, "POST", "/v1/chat/completions", Some(&phone), Some(&body.to_string()), true);
    wait_asked(&g, before);
    limit_to_one(&g, &id);
    std::fs::remove_file(g.dir.join("catalog-hold")).unwrap();
    let refused = read(starting);
    assert_eq!(refused.status, 429, "{}", refused.body);
    assert_eq!(g.records().len(), 1, "a run started over the limit");
    std::fs::write(g.dir.join("release"), "ok").unwrap();
    assert_eq!(read(busy).status, 200);
    g.assert_no_cli_left();
    all_free(&g, 4);
}

/// The key's limit is lowered while its request waits for a slot, and its waiting run goes for the
/// place: that run's slot is free for all while the request, which has one, is still starting.
#[test]
fn a_request_that_has_a_slot_keeps_no_second_one_while_it_starts() {
    for attempt in 0.. {
        let dir = Dir(unique_dir());
        let (g, phone, tablet, id) = two_keys(&dir.0, "2");
        assert_eq!(post(&g, &phone, "", &ask("lookup")).status, 200);
        std::fs::write(g.dir.join("catalog-hold"), "").unwrap();
        // For 2 seconds its slot is what the next request waits for.
        assert_eq!(post(&g, &tablet, "", &ask("slow exit")).status, 200);
        let mut body = ask("hello");
        body["model"] = json!(CODEX_MODEL);
        let before = asked(&g);
        let starting = waits(&g, &phone, &body);
        let in_time = asked(&g) == before;
        limit_to_one(&g, &id);
        wait_asked(&g, before);
        // On a machine that stands still that long the request had its slot before the change.
        let in_time = in_time && g.wait_log("a new request needed its slot");
        if in_time {
            all_free(&g, 1);
        }
        std::fs::remove_file(g.dir.join("catalog-hold")).unwrap();
        let answer = read(starting);
        if in_time {
            assert_eq!(answer.status, 200, "{}", answer.body);
            return;
        }
        assert!(attempt < 5, "it was never in time: {}", g.log());
    }
}

/// The gateway starts to drain, or public access is switched off, while a request waits for a
/// slot or for what comes between the slot and its process (here Codex's own list of models).
#[test]
fn a_request_that_waited_does_not_start_after_draining_or_public_off() {
    let refuse = |g: &Gateway, how: &str| {
        let command = match how {
            "draining" => json!({"cmd": "drain", "on": true}),
            _ => json!({"cmd": "set_public", "on": false, "cancel_public": true}),
        };
        admin(g, command);
    };
    for how in ["draining", "public_access_off"] {
        for before_the_slot in [true, false] {
            let args = [&codex_args()[..], &["--max-runs", "1", "--trusted-proxy", "127.0.0.1"]].concat();
            let g = Gateway::start(scenarios(), &args, Some(KEY));
            let refused = if before_the_slot {
                assert_eq!(post(&g, KEY, "", &ask("slow exit")).status, 200);
                let waiting = waits(&g, KEY, &ask("hello"));
                refuse(&g, how);
                read(waiting)
            } else {
                std::fs::write(g.dir.join("catalog-hold"), "").unwrap();
                let mut body = ask("hello");
                body["model"] = json!(CODEX_MODEL);
                let before = asked(&g);
                let body = body.to_string();
                let waiting = send(g.addr, "POST", "/v1/chat/completions", Some(KEY), Some(&body), true);
                wait_asked(&g, before);
                refuse(&g, how);
                std::fs::remove_file(g.dir.join("catalog-hold")).unwrap();
                read(waiting)
            };
            assert_eq!(refused.status, 503, "{how}, {before_the_slot}: {}", refused.body);
            assert_eq!(refused.json()["error"]["code"], how);
            assert_eq!(refused.head.contains("x-should-retry: true"), how == "draining", "{}", refused.head);
            g.assert_no_cli_left();
            assert_eq!(g.records().len(), usize::from(before_the_slot), "{how}: a run started");
            all_free(&g, 1);
        }
    }
}

/// Its client leaves while the request still waits for the key's place or for a slot.
#[test]
fn a_request_that_leaves_while_it_waits_leaves_nothing_behind() {
    for slots in ["1", "2"] {
        let dir = Dir(unique_dir());
        let (g, key) = with_key(&dir.0, 1, &["--max-runs", slots]);
        assert_eq!(post(&g, &key, "", &ask("slow exit")).status, 200);
        drop(waits(&g, &key, &ask("gone by now")));
        let next = post(&g, &key, "", &ask("hello"));
        assert_eq!(next.status, 200, "{}", next.body);
        g.assert_no_cli_left();
        assert_eq!(g.records().len(), 2, "the request that left was answered");
        all_free(&g, slots.parse().unwrap());
    }
}

/// The gateway is told to stop while a run is ending and a request waits for its slot.
#[cfg(unix)]
#[test]
fn a_shutdown_ends_a_run_that_is_ending_and_starts_none() {
    let g = Gateway::start(scenarios(), &["--max-runs", "1"], Some(KEY));
    assert_eq!(post(&g, KEY, "", &ask("leave a child")).status, 200);
    let child = child_of(&g);
    let body = ask("hello").to_string();
    let waiting = send(g.addr, "POST", "/v1/chat/completions", Some(KEY), Some(&body), false);
    let pid = g.pid().to_string();
    assert!(std::process::Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
    let log = g.wait_exit(Duration::from_secs(20)).expect("the gateway did not stop");
    assert!(log.contains("stopped"), "{log}");
    assert!(wait_gone(child, Duration::from_secs(1)), "a process outlived the gateway");
    drop(waiting);
}

/// Requests of the same key arrive just as a run is ended for its successor. The key has one
/// more place, and a run at work holds that one: whoever took the place of the run that ends
/// would leave the successor without any.
#[cfg(unix)]
#[test]
fn no_other_request_takes_the_place_a_successor_was_given() {
    use std::io::Write;
    let dir = Dir(unique_dir());
    let (g, key) = with_key(&dir.0, 2, &["--max-runs", "12"]);
    let busy = send(g.addr, "POST", "/v1/chat/completions", Some(&key), Some(&ask("work a while").to_string()), false);
    g.wait_records(1);
    let runs = || {
        let status = admin(&g, json!({"cmd": "status"}));
        status["runs"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    let at_work = runs();
    let signal = |name: &str| {
        assert!(std::process::Command::new("kill").args([name, &g.pid().to_string()]).status().unwrap().success());
    };
    let request = |headers: &str, body: &Value| {
        let body = body.to_string();
        format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {key}\r\n{headers}\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            g.addr,
            body.len()
        )
    };
    let restarts = || g.log().matches("run restart: model changed").count();
    let start = Instant::now();
    let mut ended_for_it = 0;
    // The others come at the same moment as the successor, or later by a head start that differs
    // from round to round, to meet each moment of the change. The head start grows until the
    // successor was the first of them once, however busy the machine is. The run at work gives up
    // after 60 s.
    let long_enough = |ended| start.elapsed() >= Duration::from_secs(if ended == 0 { 45 } else { 12 });
    for round in 0.. {
        if ended_for_it == 25 || long_enough(ended_for_it) {
            break;
        }
        let head_start = Duration::from_micros([0, 50, 100, 200, 400, 800, 1600, 3200][round % 8]);
        let head_start = if ended_for_it == 0 { head_start * (1 + round as u32 / 8) } else { head_start };
        let opened = post(&g, &key, SESSION, &ask("lookup"));
        assert_eq!(opened.status, 200, "{}", opened.body);
        let calls = calls_of_whole(&opened.json());
        let mut successor = follow_up(&[user("lookup")], &calls, &[(0, "found")], false);
        successor["model"] = json!("sonnet");
        let before = restarts();
        // Without a head start they are written while the gateway is stopped, so that it finds them
        // all at the same moment.
        let connect = || std::net::TcpStream::connect(g.addr).unwrap();
        let mut streams: Vec<_> = (0..12).map(|_| connect()).collect();
        if head_start.is_zero() {
            signal("-STOP");
        }
        streams[0].write_all(request(SESSION, &successor).as_bytes()).unwrap();
        let written = Instant::now();
        while written.elapsed() < head_start {
            std::hint::spin_loop();
        }
        for other in &mut streams[1..] {
            other.write_all(request("", &ask("work a while")).as_bytes()).unwrap();
        }
        if head_start.is_zero() {
            signal("-CONT");
        }
        // One that has a place keeps it.
        let answer = read(streams.remove(0));
        // Another request may have come first and ended the run for itself, as it may.
        if restarts() > before {
            ended_for_it += 1;
            assert_eq!(answer.status, 200, "its place went to another, time {ended_for_it}: {}", answer.body);
            assert_eq!(answer.json()["choices"][0]["message"]["content"], "fresh");
        }
        // Every other request is answered before the next round, those that run by their end.
        std::thread::scope(|scope| {
            let others: Vec<_> = streams.into_iter().map(|s| scope.spawn(move || read(s))).collect();
            let since = Instant::now();
            while runs() != at_work || others.iter().any(|other| !other.is_finished()) {
                assert!(since.elapsed() < Duration::from_secs(10), "{}", g.log());
                for run in runs().into_iter().filter(|run| !at_work.contains(run)) {
                    // It may be gone by now.
                    let _ = Client::new(&g.dir.join("state")).unwrap().call(json!({"cmd": "cancel", "run": run}));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
    }
    std::fs::write(g.dir.join("release"), "ok").unwrap();
    drop(busy);
    assert!(ended_for_it > 0, "no run was ended for its successor");
    g.assert_no_cli_left();
    all_free(&g, 12);
}

/// The successor's CLI cannot be started, or its client leaves while it is being started: what
/// it had of the run that was ended for it is there for the next request.
#[test]
fn a_successor_that_never_runs_gives_everything_back() {
    let dir = Dir(unique_dir());
    let codex = dir.0.join(format!("codex-of-this-test{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_fake-codex"), &codex).unwrap();
    let args = ["--max-runs", "1", "--codex", codex.to_str().unwrap(), "--codex-model", CODEX_MODEL];
    let (g, key) = with_key(&dir.0, 1, &args);
    for case in ["cancelled", "not started"] {
        let calls = calls_of_whole(&post(&g, &key, SESSION, &ask("lookup")).json());
        let mut successor = follow_up(&[user("lookup")], &calls, &[(0, "found")], false);
        successor["model"] = json!(CODEX_MODEL);
        if case == "cancelled" {
            let before = asked(&g);
            std::fs::write(g.dir.join("catalog-hold"), "").unwrap();
            let headers = format!("Authorization: Bearer {key}\r\n{SESSION}");
            let client =
                send_with(g.addr, "POST", "/v1/chat/completions", &headers, Some(&successor.to_string()), false);
            wait_asked(&g, before);
            drop(client);
            let start = Instant::now();
            while free(&g) == 0 {
                assert!(start.elapsed() < Duration::from_secs(20), "the slot was lost");
                std::thread::sleep(Duration::from_millis(10));
            }
            std::fs::remove_file(g.dir.join("catalog-hold")).unwrap();
        } else {
            std::fs::remove_file(&codex).unwrap();
            assert_eq!(post(&g, &key, SESSION, &successor).status, 502);
        }
        // The key's only place and the only slot are both free: no run is ended for this one.
        let next = post(&g, &key, "", &ask("hello"));
        assert_eq!(next.status, 200, "{case}: {}", next.body);
    }
    g.assert_no_cli_left();
    all_free(&g, 1);
}
