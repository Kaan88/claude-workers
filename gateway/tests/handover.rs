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
    json!({"scenarios": [
        // The process it leaves behind keeps the CLI's output open: the gateway has sent the
        // whole answer and still waits for that output's end before it ends the run.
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

/// The child that the CLI which answered `leave a child` left behind.
#[cfg(unix)]
fn child_of(g: &Gateway) -> u32 {
    let child = g.records().iter().find_map(|r| r["child_pid"].as_u64()).expect("the child's pid");
    u32::try_from(child).unwrap()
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

#[test]
fn a_request_right_after_an_answer_waits_for_the_slot_of_the_run_that_gave_it() {
    let dir = Dir(unique_dir());
    let (g, key) = with_key(&dir.0, 1, &["--max-runs", "1"]);
    for round in 0..2 {
        let first = post(&g, &key, "", &ask("leave a child"));
        assert_eq!(first.status, 200, "{round}: {}", first.body);
        let next = post(&g, &key, "", &ask("hello"));
        assert_eq!(next.status, 200, "{round}: {}", next.body);
    }
    // One slot, one process at a time: all that was left of the first run was gone first.
    #[cfg(unix)]
    assert!(!pid_alive(child_of(&g)), "the next run started beside the one that was ending");
    g.assert_no_cli_left();
    assert_eq!(free(&g), 1);
}

#[test]
fn a_waiting_run_is_not_ended_while_another_is_giving_its_slot_back() {
    let g = Gateway::start(scenarios(), &["--max-runs", "2"], Some(KEY));
    let first = vec![user("lookup")];
    let calls = calls_of_whole(&post(&g, KEY, "", &ask("lookup")).json());
    assert_eq!(post(&g, KEY, "", &ask("leave a child")).status, 200);
    assert_eq!(post(&g, KEY, "", &ask("hello")).status, 200);
    let answer = post(&g, KEY, "", &follow_up(&first, &calls, &[(0, "found")], false));
    assert_eq!(answer.json()["choices"][0]["message"]["content"], "ok", "{}", answer.body);
    assert_eq!(g.records().len(), 3, "the waiting run was ended: {}", g.log());
    g.assert_no_cli_left();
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
    use std::io::{Read, Write};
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
    let read = |mut stream: std::net::TcpStream| {
        let mut raw = Vec::new();
        stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        stream.read_to_end(&mut raw).unwrap();
        parse_response(&raw)
    };
    let start = Instant::now();
    let mut ended_for_it = 0;
    // The run at work gives up after 20 s.
    while ended_for_it < 25 && start.elapsed() < Duration::from_secs(12) {
        let opened = post(&g, &key, SESSION, &ask("lookup"));
        assert_eq!(opened.status, 200, "{}", opened.body);
        let calls = calls_of_whole(&opened.json());
        let mut successor = follow_up(&[user("lookup")], &calls, &[(0, "found")], false);
        successor["model"] = json!("sonnet");
        let before = restarts();
        // Written while the gateway is stopped, so that it finds them all at the same moment.
        let connect = || std::net::TcpStream::connect(g.addr).unwrap();
        let mut streams: Vec<_> = (0..12).map(|_| connect()).collect();
        signal("-STOP");
        streams[0].write_all(request(SESSION, &successor).as_bytes()).unwrap();
        for other in &mut streams[1..] {
            other.write_all(request("", &ask("work a while")).as_bytes()).unwrap();
        }
        signal("-CONT");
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
            let others: Vec<_> = streams.into_iter().map(|s| scope.spawn(|| read(s))).collect();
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
    assert_eq!(free(&g), 12);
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
            let asked = || std::fs::read_to_string(g.dir.join("catalogs.log")).unwrap_or_default().lines().count();
            let before = asked();
            std::fs::write(g.dir.join("catalog-hold"), "").unwrap();
            let headers = format!("Authorization: Bearer {key}\r\n{SESSION}");
            let client =
                send_with(g.addr, "POST", "/v1/chat/completions", &headers, Some(&successor.to_string()), false);
            let start = Instant::now();
            while asked() == before {
                assert!(start.elapsed() < Duration::from_secs(20), "{}", g.log());
                std::thread::sleep(Duration::from_millis(10));
            }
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
    assert_eq!(free(&g), 1);
}
