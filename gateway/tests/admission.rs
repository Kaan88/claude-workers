//! A waiting run is ended only for a request that can start a run of its own.

mod support;

use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use model_gateway::admin::Client;
use model_gateway::keys::{KeyFile, KeyOptions};
use serde_json::{json, Value};
use support::*;

/// Every way a request can take the place of a run that waits, and whether it names a session.
const CASES: [(&str, bool); 6] = [
    ("a new question", true),
    ("results and an edited history", true),
    ("results and new words", true),
    ("an idle session", true),
    ("results and new words", false),
    ("results and other tools", false),
];

fn scenarios() -> Value {
    json!({"scenarios": [
        {"when": "lookup", "steps": [{"tools": [{"name": "search_mail", "input": {}}]}, {"text": "ok"}]},
        {"when": "work a while", "steps": [{"wait_for_release": true}, {"text": "done"}]},
    ]})
}

struct Setup {
    g: Gateway,
    phone: String,
    desk: String,
    work: PathBuf,
}

impl Setup {
    fn client(&self) -> Client {
        Client::new(&self.g.dir.join("state")).unwrap()
    }

    fn set_max_runs(&self, n: &str) {
        self.client().call(json!({"cmd": "set", "name": "max-runs", "value": n})).unwrap();
    }

    fn phone_runs(&self) -> Vec<String> {
        let status = self.client().call(json!({"cmd": "status"})).unwrap();
        let runs = status["runs"].as_array().unwrap().iter().filter(|r| r["key"] == "phone");
        runs.map(|r| r["id"].as_str().unwrap().to_string()).collect()
    }

    fn post(&self, body: &Value, session: bool) -> Resp {
        let session = if session { "model-gateway-session: one\r\n" } else { "" };
        let headers = format!("Authorization: Bearer {}\r\nmodel-gateway-account: work\r\n{session}", self.phone);
        request_with(self.g.addr, "POST", "/v1/chat/completions", &headers, Some(&body.to_string()))
    }
}

/// The phone's run waits, `block` makes a fresh run impossible, and a request that needs one is
/// refused with `status`: the run must still be there, and the request that fits it goes on.
fn the_run_stays(max_runs: &str, cap: Option<usize>, status: u16, block: impl Fn(&Setup) -> Option<TcpStream>) {
    let mut lost = vec![];
    for (case, session) in CASES {
        let (dir, work) = (unique_dir(), unique_dir());
        let path = dir.join("keys.json");
        let mut keys = KeyFile::default();
        let (phone, record) = keys.generate("phone", KeyOptions { max_runs: cap, ..Default::default() }).unwrap();
        let (desk, _) = keys.generate("desk", KeyOptions { max_runs: Some(1), ..Default::default() }).unwrap();
        keys.save(&path).unwrap();
        std::fs::write(work.join("script.json"), scenarios().to_string()).unwrap();
        let account = format!("work:{}={}", record.id, work.display());
        let g = Gateway::start(
            scenarios(),
            &["--keys", path.to_str().unwrap(), "--claude-account", &account, "--max-runs", max_runs],
            None,
        );
        let s = Setup { g, phone: phone.expose().into(), desk: desk.expose().into(), work };

        let idle = case == "an idle session";
        let first = vec![user(if idle { "hello" } else { "lookup" })];
        let ask = |messages: Vec<Value>| json!({"model": "haiku", "messages": messages, "tools": tools()});
        let opened = s.post(&ask(first.clone()), session);
        assert_eq!(opened.status, 200, "{case}: {}", opened.body);
        let opened = opened.json();
        let goes_on = if idle {
            ask(vec![first[0].clone(), opened["choices"][0]["message"].clone(), user("next")])
        } else {
            let calls = calls_of_whole(&opened);
            assert_eq!(calls.len(), 1, "{case}: {opened}");
            follow_up(&first, &calls, &[(0, "found")], false)
        };
        let mut other = goes_on.clone();
        match case {
            "a new question" | "an idle session" => other = ask(vec![user("other")]),
            "results and an edited history" => other["messages"][0] = user("a summary"),
            "results and new words" => other["messages"].as_array_mut().unwrap().push(user("other")),
            _ => other["tools"][0]["function"]["description"] = json!("another tool"),
        }
        let held = block(&s);
        let before = s.phone_runs();
        assert!(!before.is_empty());
        let start = Instant::now();
        let refused = s.post(&other, session);
        assert_eq!(refused.status, status, "{case}: {}", refused.body);
        let slow = start.elapsed() > Duration::from_secs(10);
        let answer = s.post(&goes_on, session);
        // Without a session the run ends with its answer.
        let same = !session || s.phone_runs() == before;
        if slow || answer.status != 200 || !same || (!idle && answer.json()["choices"][0]["message"]["content"] != "ok")
        {
            lost.push(format!("{case}, session={session}: slow={slow} {} same={same}", answer.status));
        }
        std::fs::write(s.g.dir.join("release"), "ok").unwrap();
        drop(held);
        s.client().call(json!({"cmd": "evict"})).unwrap();
        s.g.assert_no_cli_left();
        let work = s.work.clone();
        drop(s);
        for dir in [dir, work.with_extension("gone"), work] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
    assert!(lost.is_empty(), "{lost:#?}");
}

#[test]
fn a_run_stays_when_its_account_folder_is_gone() {
    the_run_stays("2", Some(1), 502, |s| {
        std::fs::rename(&s.work, s.work.with_extension("gone")).unwrap();
        None
    });
}

#[test]
fn a_run_stays_when_its_slot_would_go_to_no_one() {
    the_run_stays("2", Some(1), 429, |s| {
        let body = json!({"model": "haiku", "messages": [user("lookup")], "tools": tools()});
        assert_eq!(s.g.chat(Some(&s.desk), &body).status, 200);
        s.set_max_runs("1");
        None
    });
}

/// A key without a limit of its own has half of `max-runs`: lowered, its busy run fills that.
#[test]
fn a_run_stays_when_the_keys_other_runs_fill_its_limit() {
    the_run_stays("4", None, 429, |s| {
        let body = json!({"model": "haiku", "messages": [user("work a while")]}).to_string();
        let busy = send(s.g.addr, "POST", "/v1/chat/completions", Some(&s.phone), Some(&body), false);
        s.g.wait_records(1);
        s.set_max_runs("2");
        Some(busy)
    });
}

/// `max-runs` is lowered while a run is being started, and its client leaves: the slot it had
/// taken is one of those to be taken back.
#[test]
fn a_client_that_leaves_during_the_start_pays_the_slot_that_is_owed() {
    let mut args = codex_args().to_vec();
    args.extend(["--max-runs", "2"]);
    let g = Gateway::start(scenarios(), &args, Some(KEY));
    let client = Client::new(&g.dir.join("state")).unwrap();
    let free = || client.call(json!({"cmd": "status"})).unwrap()["slots"]["free"].as_u64().unwrap();
    let waiting = json!({"model": "haiku", "messages": [user("lookup")], "tools": tools()});
    assert_eq!(g.chat(Some(KEY), &waiting).status, 200);
    let asked = || std::fs::read_to_string(g.dir.join("catalogs.log")).unwrap_or_default().lines().count();
    let before = asked();
    std::fs::write(g.dir.join("catalog-hold"), "").unwrap();
    let body = json!({"model": CODEX_MODEL, "messages": [user("hello")]}).to_string();
    let starting = send(g.addr, "POST", "/v1/chat/completions", Some(KEY), Some(&body), false);
    let start = Instant::now();
    while asked() == before {
        assert!(start.elapsed() < Duration::from_secs(20), "{}", g.log());
        std::thread::sleep(Duration::from_millis(20));
    }
    client.call(json!({"cmd": "set", "name": "max-runs", "value": "1"})).unwrap();
    drop(starting);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        assert_eq!(free(), 0, "the waiting run has the only slot");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::fs::remove_file(g.dir.join("catalog-hold")).unwrap();
    // Nothing is owed any more: the next request may take the waiting run's slot.
    let next = g.chat(Some(KEY), &json!({"model": "haiku", "messages": [user("hello")]}));
    assert_eq!(next.status, 200, "{}", next.body);
    g.assert_no_cli_left();
    assert_eq!(free(), 1);
}
