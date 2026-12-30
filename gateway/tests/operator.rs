//! The operator's side, against the real gateway: named keys from a file, the admin channel and
//! the `keys`, `status` and `usage` commands.

mod support;

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use support::*;

fn ctl(args: &[&str], keys: &Path, state: &Path) -> (bool, String, String) {
    let out = operator_command().args(args).arg("--keys").arg(keys).arg("--state-dir").arg(state).output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn hello() -> Value {
    json!({"model": "haiku", "messages": [user("Say hello")]})
}

/// Sends one raw line to the admin channel and reads the answer.
fn raw_admin(state: &Path, line: &str) -> Value {
    use std::io::{BufRead, BufReader, Write};
    let info: Value = serde_json::from_str(&std::fs::read_to_string(state.join("admin.json")).unwrap()).unwrap();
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

fn with_model_keys(test: impl FnOnce(&Gateway, &str, &str, &Path, &Path)) {
    let files = unique_dir();
    let keys = files.join("keys.json");
    let state = files.join("state");
    let new = |args: &[&str]| {
        let (ok, out, err) = ctl(args, &keys, &state);
        assert!(ok, "{err}");
        out.lines().next().unwrap().to_owned()
    };
    let limited = new(&["keys", "new", "limited", "--models", "opus,haiku,extra"]);
    let full = new(&["keys", "new", "full"]);
    let gateway = Gateway::start(
        json!({"scenarios": []}),
        &[
            "--keys",
            keys.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--model",
            "extra",
            "--model",
            "tail",
        ],
        None,
    );
    test(&gateway, &limited, &full, &keys, &state);
    drop(gateway);
    let _ = std::fs::remove_dir_all(files);
}

fn model_headers(key: &str) -> [String; 2] {
    [format!("Authorization: Bearer {key}\r\n"), format!("x-api-key: {key}\r\nanthropic-version: 2023-06-01\r\n")]
}

#[test]
fn model_limits_apply_before_paging_and_change_on_the_next_request() {
    with_model_keys(|gateway, limited, full, keys, state| {
        let page = |headers: &str, query: &str, ids: &[&str], more: bool| {
            let resp = request_with(gateway.addr, "GET", &format!("/v1/models{query}"), headers, None);
            assert_eq!(resp.status, 200);
            let body = resp.json();
            let actual: Vec<_> = body["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
            assert_eq!(actual, ids);
            assert_eq!(body["has_more"], more);
            assert_eq!(body.get("first_id"), Some(&json!(ids.first())));
            assert_eq!(body.get("last_id"), Some(&json!(ids.last())));
        };
        for h in model_headers(full) {
            page(&h, "", &["default", "haiku", "sonnet", "opus", "fable", "extra", "tail"], false);
        }
        for h in model_headers(limited) {
            page(&h, "", &["haiku", "opus", "extra"], false);
            page(&h, "?limit=2", &["haiku", "opus"], true);
            page(&h, "?after_id=opus&limit=1", &["extra"], false);
            page(&h, "?before_id=extra&limit=1", &["opus"], true);
            page(&h, "?after_id=sonnet", &[], false);
        }
        for (models, expected) in [("sonnet", &["sonnet"][..]), ("unregistered", &[][..])] {
            let (ok, _, err) = ctl(&["keys", "set", "limited", "--models", models], keys, state);
            assert!(ok, "{err}");
            for h in model_headers(limited) {
                page(&h, "", expected, false);
            }
        }
    });
}

#[test]
fn model_limits_hide_single_models_like_unknown_ids() {
    with_model_keys(|gateway, limited, full, _, _| {
        for (h, unrestricted) in model_headers(limited).iter().zip(model_headers(full)) {
            let get =
                |headers: &str, id: &str| request_with(gateway.addr, "GET", &format!("/v1/models/{id}"), headers, None);
            assert_eq!(get(h, "haiku").json()["id"], "haiku");
            assert_eq!(get(&unrestricted, "sonnet").status, 200);
            let missing = get(h, "unknown");
            let hidden = get(h, "s%6Fnnet");
            assert_eq!((hidden.status, missing.status), (404, 404));
            assert_eq!(hidden.json()["error"], missing.json()["error"]);
        }
    });
}

#[test]
fn model_limits_apply_to_token_counts_and_generation_after_a_live_edit() {
    with_model_keys(|gateway, limited, full, keys, state| {
        let count =
            |key: &str| gateway.request("POST", "/v1/messages/count_tokens", Some(key), Some(&hello().to_string()));
        assert_eq!(count(limited).status, 200);
        let (ok, _, err) = ctl(&["keys", "set", "limited", "--models", "opus"], keys, state);
        assert!(ok, "{err}");
        assert_eq!(count(limited).status, 403);
        assert_eq!(count(full).status, 200);
        assert_eq!(gateway.chat(Some(limited), &hello()).status, 403);
        assert!(gateway.records().is_empty());
    });
}

#[test]
fn named_keys_admin_channel_and_operator_commands() {
    let files = unique_dir();
    let keys = files.join("keys.json");
    let early_state = files.join("unused-state");

    // Keys are made before the gateway first starts, straight in the file.
    let (ok, out, err) =
        ctl(&["keys", "new", "phone", "--max-runs", "1", "--routes", "chat,responses"], &keys, &early_state);
    assert!(ok, "{err}");
    let phone = out.lines().next().unwrap().to_string();
    assert!(phone.starts_with("kweb_") && out.contains("shown only now"));
    let (ok, out, _) = ctl(&["keys", "new", "laptop", "--models", "sonnet"], &keys, &early_state);
    assert!(ok);
    let laptop = out.lines().next().unwrap().to_string();
    let text = std::fs::read_to_string(&keys).unwrap();
    assert!(!text.contains(&phone) && !text.contains(&laptop), "the file holds only hashes");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&keys).unwrap().permissions().mode() & 0o777, 0o600);
    }

    let gateway = Gateway::start(
        json!({"scenarios": [{"when": "Say hello", "steps": [{"text": "Hello."}]}]}),
        &["--keys", keys.to_str().unwrap(), "--state-dir", files.join("state").to_str().unwrap()],
        None,
    );
    let state = files.join("state");

    // The keys are required now, even on loopback, and each one keeps to its own limits.
    assert_eq!(gateway.chat(None, &hello()).status, 401);
    assert_eq!(gateway.chat(Some(&phone), &hello()).status, 200);
    let refused = messages(
        gateway.addr,
        Some(&phone),
        &json!({"model": "haiku", "max_tokens": 50, "messages": [user("Say hello")]}),
    );
    assert_eq!(refused.status, 403, "the phone's key is for chat and responses only");
    // Counting tokens is part of the Messages route: the same key may not do that either.
    let count = json!({"model": "haiku", "messages": [user("Say hello")]}).to_string();
    assert_eq!(gateway.request("POST", "/v1/messages/count_tokens", Some(&phone), Some(&count)).status, 403);
    assert_eq!(gateway.request("POST", "/v1/messages/count_tokens/", Some(&phone), Some(&count)).status, 403);
    assert_eq!(gateway.chat(Some(&laptop), &hello()).status, 403, "the laptop's key is for sonnet only");
    let start = Instant::now();
    while !gateway.log().contains("key=phone") {
        assert!(start.elapsed() < Duration::from_secs(10), "the log names the key");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!gateway.log().contains(&phone));

    // The admin channel refuses a wrong token, and holds no secret in what it says.
    assert_eq!(raw_admin(&state, "{\"token\":\"wrong\",\"cmd\":\"status\"}\n")["error"], "unauthorized");
    assert_eq!(raw_admin(&state, "not json\n")["ok"], false);

    let (ok, out, err) = ctl(&["status"], &keys, &state);
    assert!(ok, "{err}");
    assert!(out.contains("keys: required") && out.contains("2 named live"), "{out}");
    let (ok, out, _) = ctl(&["status", "--json"], &keys, &state);
    assert!(ok && !out.contains(&phone) && !out.contains(KEY));
    let status: Value = serde_json::from_str(&out).unwrap();
    assert!(status["stats"]["requests"].as_u64().unwrap() >= 4);

    let (ok, out, _) = ctl(&["usage"], &keys, &state);
    assert!(ok && out.contains("from the running gateway") && out.contains("phone"), "{out}");
    // Refused requests are counted too, as errors: the phone's on the Messages route (before its
    // model was read, so under the model "-") and the laptop's for a model it may not name.
    let (ok, out, _) = ctl(&["usage", "--json", "--days", "1"], &keys, &state);
    assert!(ok, "{out}");
    let usage: Value = serde_json::from_str(&out).unwrap();
    let row = |list: &str, name: &str| {
        usage[list].as_array().unwrap().iter().find(|r| r["name"] == name).cloned().unwrap_or(Value::Null)
    };
    assert_eq!(
        (row("by_key", "phone")["requests"].as_u64(), row("by_key", "phone")["errors"].as_u64()),
        (Some(2), Some(1))
    );
    assert_eq!(
        (row("by_key", "laptop")["requests"].as_u64(), row("by_key", "laptop")["errors"].as_u64()),
        (Some(1), Some(1))
    );
    assert_eq!(row("by_model", "-")["errors"], 1);
    assert_eq!(usage["total"]["runs"], 1, "only the phone's hello started a run");

    // The state directory belongs to this gateway: a second one with the same directory refuses
    // to start, and the first goes on untouched.
    let (code, said) = start_fails(&["--keys", keys.to_str().unwrap(), "--state-dir", state.to_str().unwrap()], None);
    assert_ne!(code, Some(0));
    assert!(said.contains("another gateway is running with this state directory"), "{said}");
    assert!(ctl(&["status"], &keys, &state).0, "the first gateway still answers");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&state), 0o700);
        assert_eq!(mode(&state.join("admin.sock")), 0o600);
        assert_eq!(mode(&state.join("admin.json")), 0o600);
        assert_eq!(mode(&state.join("gateway.lock")), 0o600);
    }

    // Revoking takes effect at once, without a restart.
    let (ok, out, _) = ctl(&["keys", "revoke", "phone"], &keys, &state);
    assert!(ok && out.contains("has read the keys file again"), "{out}");
    assert_eq!(gateway.chat(Some(&phone), &hello()).status, 401);
    // A key made while the gateway runs works at once too.
    let (ok, out, _) = ctl(&["keys", "new", "tablet"], &keys, &state);
    assert!(ok);
    let tablet = out.lines().next().unwrap().to_string();
    assert_eq!(gateway.chat(Some(&tablet), &hello()).status, 200);
    let (_, list, _) = ctl(&["keys", "list"], &keys, &state);
    assert!(list.contains("revoked") && list.contains("tablet") && !list.contains(&tablet));
    // A rotated key works, the one before it does not; pruning takes the revoked ones out.
    let (ok, out, err) = ctl(&["keys", "rotate", "tablet", "--expires", "30"], &keys, &state);
    assert!(ok && out.contains("The old key is revoked") && out.contains("The new key expires"), "{out}{err}");
    let old_tablet = tablet;
    let tablet = out.lines().next().unwrap().to_string();
    assert_eq!(gateway.chat(Some(&old_tablet), &hello()).status, 401);
    assert_eq!(gateway.chat(Some(&tablet), &hello()).status, 200);
    let (ok, out, _) = ctl(&["keys", "prune"], &keys, &state);
    assert!(ok && out.starts_with("removed 2 revoked keys"), "{out}");
    let (_, list, _) = ctl(&["keys", "list"], &keys, &state);
    assert!(!list.contains("revoked") && list.contains("tablet") && list.contains("laptop"), "{list}");
    assert_eq!(gateway.chat(Some(&tablet), &hello()).status, 200);
    assert_eq!(gateway.chat(Some(&old_tablet), &hello()).status, 401, "a pruned key is still refused");

    // Live limits change through the channel and are checked as on the command line.
    let client = model_gateway::admin::Client::new(&state).unwrap();
    assert!(client.call(json!({"cmd": "set", "name": "max-runs", "value": "3"})).is_ok());
    assert!(client.call(json!({"cmd": "set", "name": "max-body", "value": "3"})).is_err());
    assert_eq!(client.call(json!({"cmd": "status"})).unwrap()["slots"]["max"], 3);
    assert!(client.call(json!({"cmd": "drain", "on": true})).is_ok());
    assert_eq!(gateway.chat(Some(&tablet), &hello()).status, 503, "draining refuses new runs");
    assert!(client.call(json!({"cmd": "drain", "on": false})).is_ok());
    assert_eq!(client.call(json!({"cmd": "evict", "run": 5})).unwrap_err(), "run must be a run id");
    // No trusted proxy: nothing is public, so the table of recent public addresses is empty, and says why.
    let recent = client.call(json!({"cmd": "recent"})).unwrap();
    assert_eq!(
        (recent["recent"].clone(), recent["configured"].clone(), recent["max"].clone()),
        (json!([]), json!(false), json!(256))
    );
    let logs = client.call(json!({"cmd": "logs", "after": 0})).unwrap();
    assert!(logs["lines"].as_array().unwrap().iter().any(|l| l[1].as_str().unwrap_or("").contains("key=tablet")));

    // A gateway that stops in order saves its usage and takes its admin file away.
    #[cfg(unix)]
    {
        let status = std::process::Command::new("kill").args(["-TERM", &gateway.pid().to_string()]).status().unwrap();
        assert!(status.success());
        gateway.wait_exit(Duration::from_secs(20)).expect("the gateway did not stop");
        assert!(!state.join("admin.json").exists(), "the admin file goes with the gateway");
        let (ok, out, _) = ctl(&["usage"], &keys, &state);
        assert!(ok && out.contains("from the usage file") && out.contains("tablet"), "{out}");
    }
    #[cfg(not(unix))]
    gateway.stop();
    let (ok, _, err) = ctl(&["status"], &keys, &state);
    // After a kill the admin file is left behind; the command still says plainly that none runs.
    assert!(!ok && (err.contains("no gateway") || err.contains("does not answer")), "{err}");
    let _ = std::fs::remove_dir_all(files);
}

/// A named key's own limit: at it, the key's own longest-waiting run is ended for the new
/// request (as the client needs: it stops a chat by never sending the tool results), a run of
/// another key is never touched, and a key whose runs are all at work is refused. A key without
/// a limit of its own may have half the gateway's runs.
#[test]
fn a_keys_limit_ends_its_own_waiting_run_and_no_other() {
    let files = unique_dir();
    let (keys, state) = (files.join("keys.json"), files.join("state"));
    let key = |args: &[&str]| {
        let mut all = vec!["keys", "new"];
        all.extend(args);
        let (ok, out, err) = ctl(&all, &keys, &files.join("unused-state"));
        assert!(ok, "{err}");
        out.lines().next().unwrap().to_string()
    };
    let phone = key(&["phone", "--max-runs", "1"]);
    let desk = key(&["desk", "--max-runs", "1"]);
    let free = key(&["free"]);
    let gateway = Gateway::start(
        json!({"scenarios": [
            {"when": "Find my invoices", "steps": two_tool_steps()},
            {"when": "Say hello", "steps": [{"text": "Hello."}]},
            {"when": "Work a while", "steps": [{"text": "Working. "}, {"sleep_ms": 3000}, {"text": "Done."}]},
        ]}),
        &["--keys", keys.to_str().unwrap(), "--state-dir", state.to_str().unwrap(), "--max-runs", "4"],
        None,
    );
    let ask = json!({"model": "haiku", "messages": [user("Find my invoices")], "tools": tools()});
    let client = model_gateway::admin::Client::new(&state).unwrap();
    let runs_of = |label: &str| {
        let status = client.call(json!({"cmd": "status"})).unwrap();
        status["runs"].as_array().unwrap().iter().filter(|r| r["key"] == label).count()
    };
    assert_eq!(client.call(json!({"cmd": "status"})).unwrap()["slots"]["per_key_default"], 2);

    // The phone and the desk each leave a run waiting for tool results.
    let phone_first = gateway.chat(Some(&phone), &ask);
    assert_eq!(phone_first.status, 200, "{}", phone_first.body);
    let desk_first = gateway.chat(Some(&desk), &ask);
    assert_eq!(desk_first.status, 200);
    assert_eq!((runs_of("phone"), runs_of("desk")), (1, 1));
    // The phone asks something new, at its limit of one: its own waiting run makes room.
    let again = gateway.chat(Some(&phone), &hello());
    assert_eq!(again.status, 200, "{}", again.body);
    let start = Instant::now();
    while !gateway.log().contains("needed its slot (key phone") {
        assert!(start.elapsed() < Duration::from_secs(10), "{}", gateway.log());
        std::thread::sleep(Duration::from_millis(50));
    }
    // The desk's waiting run was not touched: its results still continue that same run.
    assert_eq!(runs_of("desk"), 1);
    let follow =
        follow_up(&[user("Find my invoices")], &calls_of_whole(&desk_first.json()), &[(0, "A"), (1, "B")], false);
    let continued = gateway.chat(Some(&desk), &follow);
    assert_eq!(continued.status, 200, "{}", continued.body);
    let text = continued.json()["choices"][0]["message"]["content"].as_str().unwrap().to_string();
    assert!(text.starts_with("search_mail=A;list_folders=B;"), "{text}");
    assert!(!gateway.log().contains("(key desk, chat)") || !gateway.log().contains("needed its slot (key desk"));

    // A key whose one run is at work, not waiting: the second request is refused, to try again.
    std::thread::scope(|scope| {
        let busy =
            scope.spawn(|| gateway.chat(Some(&phone), &json!({"model": "haiku", "messages": [user("Work a while")]})));
        let start = Instant::now();
        while runs_of("phone") == 0 {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(50));
        }
        let refused = gateway.chat(Some(&phone), &hello());
        assert_eq!(refused.status, 429, "{}", refused.body);
        assert!(refused.json()["error"]["message"].as_str().unwrap().contains("this key has as many runs"));
        // Another key is not held up by that.
        assert_eq!(gateway.chat(Some(&desk), &hello()).status, 200);
        let done = busy.join().unwrap();
        assert_eq!(done.json()["choices"][0]["message"]["content"], "Working. Done.");
    });

    // A key without a limit of its own: half of the gateway's four runs. Two wait; the third
    // request ends the one that has waited longest and is answered.
    assert_eq!(gateway.chat(Some(&free), &ask).status, 200);
    assert_eq!(gateway.chat(Some(&free), &ask).status, 200);
    assert_eq!(runs_of("free"), 2);
    assert_eq!(gateway.chat(Some(&free), &hello()).status, 200);
    assert_eq!(runs_of("free"), 1, "one of its two waiting runs made room, the other still waits");
    // Many at once never take the key over its limit.
    std::thread::scope(|scope| {
        let all: Vec<_> = (0..6).map(|_| scope.spawn(|| gateway.chat(Some(&free), &ask).status)).collect();
        let codes: Vec<u16> = all.into_iter().map(|t| t.join().unwrap()).collect();
        assert!(codes.iter().all(|c| *c == 200 || *c == 429), "{codes:?}");
    });
    assert!(runs_of("free") <= 2, "{}", runs_of("free"));
    assert_eq!(runs_of("phone"), 0);
    gateway.stop();
    let _ = std::fs::remove_dir_all(files);
}

/// The request log and the status say what a request was in numbers and flags (tools, images,
/// stream, messages, bytes of system prompt, JSON mode) and nothing of what it said: text placed
/// in the system prompt, the user's message, a tool's name, description and schema, and a
/// response format's schema appears in no log line and in no status output.
#[test]
fn the_log_and_the_status_hold_a_requests_numbers_and_none_of_its_text() {
    const SECRETS: [&str; 7] = [
        "SYSTEM-SECRET-41c7",
        "USER-SECRET-9d02",
        "tool_secret_77aa",
        "DESCRIPTION-SECRET-5be1",
        "property_secret_c3f0",
        "ENUM-SECRET-08d4",
        "FORMAT-SECRET-6a19",
    ];
    let files = unique_dir();
    let (keys, state) = (files.join("keys.json"), files.join("state"));
    let gateway = Gateway::start(
        json!({"scenarios": [
            {"when": "Find my invoices", "steps": [{"tools": [{"name": "tool_secret_77aa", "input": {}}]}, {"echo": true}]},
            {"when": "Say hello", "steps": [{"text": "{\"hello\": 1}"}]},
        ]}),
        &["--state-dir", state.to_str().unwrap()],
        None,
    );
    let system = format!("Be brief. {}", SECRETS[0]);
    let offered = json!([
        {"type": "function", "function": {"name": SECRETS[2], "description": format!("Searches. {}", SECRETS[3]),
            "parameters": {"type": "object", "additionalProperties": false, "required": [SECRETS[4]],
                "properties": {SECRETS[4]: {"type": "string", "enum": [SECRETS[5]], "description": SECRETS[3]}}}}},
        {"type": "function", "function": {"name": "list_folders", "description": "List the folders.",
            "parameters": {"type": "object", "properties": {}}}}
    ]);
    // Whole, with tools: the run waits for the tool's result, so the status shows it.
    let first = gateway.chat(
        None,
        &json!({"model": "haiku", "tools": offered, "messages": [
            {"role": "system", "content": system}, user(&format!("Find my invoices {}", SECRETS[1]))]}),
    );
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(first.json()["choices"][0]["finish_reason"], "tool_calls", "{}", first.body);
    let numbers = format!("tools=2 images=0 stream=no msgs=2 sys={} fmt=no", system.len());

    let (ok, text, err) = ctl(&["status"], &keys, &state);
    assert!(ok, "{err}");
    assert!(text.contains(&format!("; {numbers}\n")), "{text}");
    let (ok, as_json, err) = ctl(&["status", "--json"], &keys, &state);
    assert!(ok, "{err}");
    let status: Value = serde_json::from_str(&as_json).unwrap();
    let run = &status["runs"][0];
    assert_eq!(
        json!([run["tools"], run["images"], run["stream"], run["msgs"], run["sys"], run["fmt"]]),
        json!([2, 0, false, 2, system.len(), false]),
        "{run}"
    );
    assert!(!run["parked_secs"].is_null(), "the run waits for its tool result: {run}");

    // Streamed, without tools, in JSON mode with a schema.
    let second = gateway.chat(
        None,
        &json!({"model": "haiku", "stream": true,
            "response_format": {"type": "json_schema", "json_schema": {"name": "x", "schema":
                {"type": "object", "properties": {SECRETS[6]: {"type": "string"}}}}},
            "messages": [{"role": "system", "content": system}, user("first"),
                {"role": "assistant", "content": format!("an earlier answer {}", SECRETS[1])},
                user(&format!("Say hello {}", SECRETS[1]))]}),
    );
    assert_eq!(second.status, 200, "{}", second.body);
    let streamed = format!("tools=0 images=0 stream=yes msgs=4 sys={} fmt=yes", system.len());
    // A request that was not read (not JSON) has no numbers in its line.
    assert_eq!(gateway.request("POST", "/v1/chat/completions", None, Some(SECRETS[1])).status, 400);

    let start = Instant::now();
    loop {
        let log = gateway.log();
        if log.contains(&numbers) && log.contains(&streamed) && log.contains(" 400 ") {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{log}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let log = gateway.log();
    let line_of = |what: &str| log.lines().find(|l| l.contains(what)).unwrap_or_default().to_string();
    assert!(line_of(&numbers).contains("api POST /v1/chat/completions 200 "), "{log}");
    assert!(line_of(&streamed).ends_with(&streamed), "{log}");
    assert!(!line_of(" 400 ").contains("tools="), "{log}");

    // The log tail of the admin channel is the same log.
    let client = model_gateway::admin::Client::new(&state).unwrap();
    let tail = client.call(json!({"cmd": "logs", "after": 0})).unwrap().to_string();
    assert!(tail.contains(&streamed), "{tail}");
    let (_, text_again, _) = ctl(&["status"], &keys, &state);
    let (_, json_again, _) = ctl(&["status", "--json"], &keys, &state);
    for (name, output) in [
        ("log", &log),
        ("log tail", &tail),
        ("status", &text),
        ("status --json", &as_json),
        ("status", &text_again),
        ("status --json", &json_again),
    ] {
        for secret in SECRETS {
            assert!(!output.contains(secret), "{secret} is in the {name}: {output}");
        }
    }
    gateway.stop();
}

/// On Unix the state directory must be the user's own and closed to others before the admin
/// socket is made in it.
#[cfg(unix)]
#[test]
fn a_loose_state_directory_is_closed_or_refused() {
    use std::os::unix::fs::PermissionsExt;
    let files = unique_dir();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    // Somebody's shared directory: refused, and left as it is.
    let shared = files.join("shared");
    std::fs::create_dir(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (code, said) = start_fails(&["--state-dir", shared.to_str().unwrap()], None);
    assert_ne!(code, Some(0));
    assert!(said.contains("open to group or others; chmod 700 it"), "{said}");
    assert_eq!(mode(&shared), 0o755);
    assert!(!shared.join("admin.sock").exists());
    // The gateway's own directory, opened up: closed again, and said in the log.
    let own = files.join("model-gateway");
    std::fs::create_dir(&own).unwrap();
    std::fs::set_permissions(&own, std::fs::Permissions::from_mode(0o755)).unwrap();
    let gateway = Gateway::start(json!({"scenarios": []}), &["--state-dir", own.to_str().unwrap()], None);
    assert_eq!(mode(&own), 0o700);
    assert_eq!(mode(&own.join("admin.sock")), 0o600);
    let log = gateway.stop();
    assert!(log.contains("it is now mode 700"), "{log}");
    let _ = std::fs::remove_dir_all(files);
}

/// A named key cannot hold the whole body budget with bodies that never finish: it has a share
/// (a body per run it may have, and one more), beyond which its own requests get 429 while
/// another key's request is read and answered.
#[test]
fn one_key_cannot_hold_every_place_for_a_request_body() {
    let files = unique_dir();
    let (keys, state) = (files.join("keys.json"), files.join("state"));
    let key = |label: &str| {
        let (ok, out, err) = ctl(&["keys", "new", label], &keys, &files.join("unused-state"));
        assert!(ok, "{err}");
        out.lines().next().unwrap().to_string()
    };
    let (slow, other) = (key("slow"), key("other"));
    // Room for three bodies of at most 1000 bytes; a key without a limit of its own may have one
    // run of the two, so two bodies.
    let args = ["--keys", keys.to_str().unwrap(), "--state-dir", state.to_str().unwrap()];
    let gateway = Gateway::start(
        json!({"scenarios": [{"when": "Say hello", "steps": [{"text": "Hello."}]}]}),
        &[&args[..], &["--max-body", "1000", "--max-runs", "2"]].concat(),
        None,
    );
    let held = || {
        use std::io::Write;
        let mut s = std::net::TcpStream::connect(gateway.addr).unwrap();
        let head = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {slow}\r\n\
             Content-Type: application/json\r\nContent-Length: 1000\r\n\r\n{{"
        );
        s.write_all(head.as_bytes()).unwrap();
        s
    };
    let (a, b) = (held(), held());
    std::thread::sleep(Duration::from_millis(300));
    let third = gateway.chat(Some(&slow), &hello());
    assert_eq!(third.status, 429, "{}", third.body);
    assert_eq!(third.json()["error"]["message"], "the gateway's own capacity limit was reached; try again shortly");
    let answered = gateway.chat(Some(&other), &hello());
    assert_eq!(answered.status, 200, "{}", answered.body);
    // Its share comes back with its connections.
    drop((a, b));
    let start = Instant::now();
    while gateway.chat(Some(&slow), &hello()).status != 200 {
        assert!(start.elapsed() < Duration::from_secs(10), "the key's share never came back");
        std::thread::sleep(Duration::from_millis(200));
    }
    gateway.stop();
    let _ = std::fs::remove_dir_all(files);
}

/// A call id of another key's waiting run is, to a request, an id that names nothing: the
/// request starts a fresh run of its own and the waiting run is neither ended nor continued,
/// whatever the request says (plain results, another model, the user's words after them).
#[test]
fn another_keys_call_ids_neither_end_nor_continue_a_waiting_run() {
    let files = unique_dir();
    let (keys, state) = (files.join("keys.json"), files.join("state"));
    let key = |label: &str| {
        let (ok, out, err) = ctl(&["keys", "new", label], &keys, &files.join("unused-state"));
        assert!(ok, "{err}");
        out.lines().next().unwrap().to_string()
    };
    let (owner, stranger) = (key("owner"), key("stranger"));
    let gateway = Gateway::start(
        json!({"scenarios": [
            {"when": "Earlier in this conversation", "steps": [{"text": "A fresh run."}]},
            {"when": "Find my invoices", "steps": two_tool_steps()},
        ]}),
        &["--keys", keys.to_str().unwrap(), "--state-dir", state.to_str().unwrap()],
        None,
    );
    let client = model_gateway::admin::Client::new(&state).unwrap();
    let waiting = || client.call(json!({"cmd": "status"})).unwrap()["parked"].as_u64().unwrap();
    let first = [user("Find my invoices")];
    let asked = gateway.chat(Some(&owner), &json!({"model": "haiku", "messages": first, "tools": tools()}));
    assert_eq!(asked.status, 200, "{}", asked.body);
    let calls = calls_of_whole(&asked.json());
    assert_eq!((calls.len(), waiting()), (2, 1));

    // The stranger sends the owner's ids: as results, with another model, and with a new turn.
    let plain = follow_up(&first, &calls, &[(0, "X"), (1, "Y")], false);
    let mut other_model = plain.clone();
    other_model["model"] = json!("sonnet");
    let mut new_turn = plain.clone();
    new_turn["messages"].as_array_mut().unwrap().push(user("And now something else"));
    for body in [&plain, &other_model, &new_turn] {
        let theirs = gateway.chat(Some(&stranger), body);
        assert_eq!(theirs.status, 200, "{}", theirs.body);
        assert_eq!(theirs.json()["choices"][0]["message"]["content"], "A fresh run.", "the stranger's own run");
    }
    let log = gateway.log();
    assert!(!log.contains("a follow-up did not match") && !log.contains("(key owner"), "{log}");
    // The owner's run still waits, and the owner's results continue it.
    let start = Instant::now();
    while waiting() != 1 {
        assert!(start.elapsed() < Duration::from_secs(10), "the stranger's own runs did not end");
        std::thread::sleep(Duration::from_millis(50));
    }
    let continued = gateway.chat(Some(&owner), &follow_up(&first, &calls, &[(0, "A"), (1, "B")], false));
    assert_eq!(continued.status, 200, "{}", continued.body);
    assert_eq!(continued.json()["choices"][0]["message"]["content"], "search_mail=A;list_folders=B;");
    gateway.stop();
    let _ = std::fs::remove_dir_all(files);
}

/// After `max-runs` was lowered, a run that ends frees no slot: a key at its own limit then
/// keeps its waiting run, and the new request is told to try again.
#[test]
fn a_keys_waiting_run_is_not_ended_for_a_slot_that_goes_to_no_one() {
    let files = unique_dir();
    let (keys, state) = (files.join("keys.json"), files.join("state"));
    let key = |label: &str| {
        let (ok, out, err) = ctl(&["keys", "new", label, "--max-runs", "1"], &keys, &files.join("unused-state"));
        assert!(ok, "{err}");
        out.lines().next().unwrap().to_string()
    };
    let (phone, desk) = (key("phone"), key("desk"));
    let gateway = Gateway::start(
        json!({"scenarios": [
            {"when": "Find my invoices", "steps": two_tool_steps()},
            {"when": "Say hello", "steps": [{"text": "Hello."}]},
        ]}),
        &["--keys", keys.to_str().unwrap(), "--state-dir", state.to_str().unwrap(), "--max-runs", "2"],
        None,
    );
    let ask = json!({"model": "haiku", "messages": [user("Find my invoices")], "tools": tools()});
    let first = gateway.chat(Some(&phone), &ask);
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(gateway.chat(Some(&desk), &ask).status, 200);
    let client = model_gateway::admin::Client::new(&state).unwrap();
    client.call(json!({"cmd": "set", "name": "max-runs", "value": "1"})).unwrap();
    let refused = gateway.chat(Some(&phone), &hello());
    assert_eq!(refused.status, 429, "{}", refused.body);
    let follow = follow_up(&[user("Find my invoices")], &calls_of_whole(&first.json()), &[(0, "A"), (1, "B")], false);
    let continued = gateway.chat(Some(&phone), &follow);
    assert_eq!(continued.status, 200, "{}", continued.body);
    let text = continued.json()["choices"][0]["message"]["content"].as_str().unwrap_or_default().to_string();
    assert!(text.starts_with("search_mail=A;list_folders=B;"), "{}", continued.body);
    gateway.stop();
    let _ = std::fs::remove_dir_all(files);
}
