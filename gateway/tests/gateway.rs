//! The real gateway, on an ephemeral port, with fake-claude standing in for the CLI.

mod support;

use std::io::Read;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use support::*;

fn script(scenarios: Value) -> Value {
    json!({ "scenarios": scenarios })
}

fn plain_script() -> Value {
    script(json!([
        {"when": "Say hello", "steps": [{"text": "Hello from the fake CLI."}]},
        {"when": "fail please", "steps": [{"text": "partial "}, {"error": "CLI-INTERNAL-ERROR-TEXT"}]},
    ]))
}

#[test]
fn models_are_listed() {
    let gateway = Gateway::start(plain_script(), &["--model", "claude-haiku-5-5"], None);
    let resp = gateway.request("GET", "/v1/models", None, None);
    assert_eq!(resp.status, 200);
    let ids: Vec<String> =
        resp.json()["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(ids, ["default", "haiku", "sonnet", "opus", "fable", "claude-haiku-5-5"]);
    assert_eq!(resp.json()["object"], "list");
    // The public port never serves the MCP endpoint.
    assert_eq!(gateway.request("POST", "/mcp/abc", None, Some("{}")).status, 404);
}

#[test]
fn plain_answers_stream_and_whole_with_a_safe_cli() {
    let gateway = Gateway::start(plain_script(), &[], None);
    let messages = json!([{"role": "system", "content": "Be brief."}, user("Say hello")]);

    let resp = gateway.chat(None, &json!({"model": "haiku", "stream": true, "messages": messages}));
    assert_eq!(resp.status, 200);
    assert!(resp.head.to_ascii_lowercase().contains("text/event-stream"));
    let s = read_sse(&resp.body);
    assert_eq!(s.text, "Hello from the fake CLI.");
    assert_eq!(s.finish.as_deref(), Some("stop"));
    assert!(s.done && s.error.is_none() && s.calls.is_empty());

    let resp = gateway.chat(None, &json!({"model": "default", "messages": messages}));
    assert_eq!(resp.status, 200);
    let v = resp.json();
    assert_eq!(v["choices"][0]["message"]["content"], "Hello from the fake CLI.");
    assert_eq!(v["choices"][0]["finish_reason"], "stop");

    let records = gateway.wait_records(2);
    assert_eq!(records.len(), 2);
    for r in &records {
        let args: Vec<&str> = r["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
        let after = |flag: &str| args.iter().position(|a| *a == flag).map(|i| args[i + 1]);
        assert_eq!(after("--tools"), Some(""));
        assert_eq!(after("--setting-sources"), Some(""));
        assert_eq!(after("--thinking-display"), Some("summarized"));
        assert!(args.contains(&"--strict-mcp-config"));
        assert!(args.contains(&"--no-session-persistence"));
        assert!(!args.contains(&"--mcp-config"), "no MCP server without tools");
        assert!(after("--system-prompt-file").is_some(), "the system prompt travels in a file");
        assert!(!args.iter().any(|a| a.contains("Be brief")), "the system prompt is never on the command line");
        assert!(!args.iter().any(|a| a.contains("Say hello")), "the prompt is never on the command line");
        assert_eq!(r["prompt"], "Say hello");
        assert_eq!(r["cwd_entries"], 0, "the working directory is empty");
        let env: Vec<&str> = r["env"].as_array().unwrap().iter().map(|e| e.as_str().unwrap()).collect();
        assert!(!env.iter().any(|e| e.eq_ignore_ascii_case(CANARY)));
        assert!(!env.iter().any(|e| e.eq_ignore_ascii_case("MODEL_GATEWAY_KEY")));
        assert!(env.iter().any(|e| e.eq_ignore_ascii_case("ANTHROPIC_API_KEY")));
        assert!(!env.iter().any(|e| e.eq_ignore_ascii_case("CLAUDE_CODE_OAUTH_TOKEN")), "exactly one credential");
        assert!(r["mcp_tool_timeout"].as_str().is_some());
    }
    let models: Vec<bool> =
        records.iter().map(|r| r["args"].as_array().unwrap().iter().any(|a| a == "haiku")).collect();
    assert!(models.contains(&true) && models.contains(&false), "--model only for a named model");
    gateway.assert_no_cli_left();
}

#[test]
fn a_cli_error_is_reported_in_the_gateways_own_words() {
    let gateway = Gateway::start(plain_script(), &[], None);
    let body = json!({"model": "haiku", "stream": true, "messages": [user("fail please")]});
    let s = read_sse(&gateway.chat(None, &body).body);
    assert_eq!(s.error.as_deref(), Some("the Claude CLI reported an error"));
    assert!(s.done);
    let body = json!({"model": "haiku", "messages": [user("fail please")]});
    let resp = gateway.chat(None, &body);
    assert_eq!(resp.status, 502);
    assert!(!resp.body.contains("CLI-INTERNAL-ERROR-TEXT"));
    gateway.assert_no_cli_left();
    assert!(!gateway.stop().contains("CLI-INTERNAL-ERROR-TEXT"));
}

fn tool_gateway(extra: &[&str]) -> Gateway {
    Gateway::start(script(json!([{"when": "Find my invoices", "steps": two_tool_steps()}])), extra, None)
}

#[test]
fn a_tool_turn_is_parked_and_continued_streaming() {
    // Long enough for the look at the process list between the two requests on a busy machine.
    let gateway = tool_gateway(&["--followup-timeout", "8"]);
    let first = vec![user("Find my invoices")];
    let resp = gateway.chat(None, &json!({"model": "haiku", "stream": true, "messages": first, "tools": tools()}));
    assert_eq!(resp.status, 200);
    let s = read_sse(&resp.body);
    assert_eq!(s.text, "Let me look. ");
    assert_eq!(s.finish.as_deref(), Some("tool_calls"));
    assert!(s.done);
    assert_eq!(s.calls.len(), 2);
    assert!(s.calls.iter().all(|c| c.0.starts_with("call_") && c.0.len() == 29));
    assert!(s.calls.iter().all(|c| c.0[5..].chars().all(|c| c.is_ascii_alphanumeric())));
    assert_eq!(s.calls[0].1, "search_mail");
    assert_eq!(serde_json::from_str::<Value>(&s.calls[0].2).unwrap(), json!({"query": "invoice"}));
    assert_eq!(s.calls[1].1, "list_folders");
    assert_eq!(s.calls[1].2, "{}");

    // The CLI is parked, alive, and asked the gateway for the right tools.
    let records = gateway.wait_records(1);
    let pid = records[0]["pid"].as_u64().unwrap() as u32;
    assert!(pid_alive(pid));
    assert_eq!(records[0]["tools"], json!(["search_mail", "list_folders"]));
    assert_eq!(records[0]["handshake"], json!([200, 200, 202, 405]));

    // Results in reverse order: each must reach its own call.
    let body = follow_up(&first, &s.calls, &[(1, "Inbox, Archive"), (0, "2 invoices")], true);
    let resp = gateway.chat(None, &body);
    assert_eq!(resp.status, 200);
    let s2 = read_sse(&resp.body);
    assert_eq!(s2.text, "search_mail=2 invoices;list_folders=Inbox, Archive;");
    assert_eq!(s2.finish.as_deref(), Some("stop"));
    assert!(s2.done);
    let record = &gateway.records()[0];
    let calls = record["calls"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!((calls[0]["name"].as_str(), calls[0]["text"].as_str()), (Some("search_mail"), Some("2 invoices")));
    assert_eq!(calls[1]["text"], "Inbox, Archive");
    assert_eq!(calls[0]["is_error"], false);
    assert_eq!(gateway.records().len(), 1, "the same run was continued");
    gateway.assert_no_cli_left();

    // The ids were single-use: sending the same follow-up again starts a fresh run instead.
    let again = gateway.chat(None, &body);
    assert_eq!(again.status, 200);
    assert_eq!(gateway.wait_records(2).len(), 2);
    gateway.assert_no_cli_left();
}

#[test]
fn a_tool_turn_is_parked_and_continued_whole() {
    let gateway = tool_gateway(&[]);
    let first = vec![user("Find my invoices")];
    let resp = gateway.chat(None, &json!({"model": "haiku", "messages": first, "tools": tools()}));
    assert_eq!(resp.status, 200);
    let v = resp.json();
    assert_eq!(v["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(v["choices"][0]["message"]["content"], "Let me look. ");
    let calls = calls_of_whole(&v);
    assert_eq!(calls.len(), 2);
    let body = follow_up(&first, &calls, &[(0, "R0"), (1, "R1")], false);
    let resp = gateway.chat(None, &body);
    assert_eq!(resp.status, 200);
    let v = resp.json();
    assert_eq!(v["choices"][0]["message"]["content"], "search_mail=R0;list_folders=R1;");
    assert_eq!(v["choices"][0]["finish_reason"], "stop");
    gateway.assert_no_cli_left();
}

#[test]
fn a_second_tool_round_continues_the_same_run() {
    let steps = json!([
        {"tools": [{"name": "search_mail", "input": {"query": "a"}}]},
        {"tools": [{"name": "list_folders", "input": {}}]},
        {"echo": true}
    ]);
    let gateway = Gateway::start(script(json!([{"when": "two rounds", "steps": steps}])), &[], None);
    let first = vec![user("two rounds")];
    let s = read_sse(
        &gateway.chat(None, &json!({"model": "haiku", "stream": true, "messages": first, "tools": tools()})).body,
    );
    assert_eq!(s.calls.len(), 1);
    assert_eq!(s.calls[0].1, "search_mail");
    let body = follow_up(&first, &s.calls, &[(0, "first result")], true);
    let s2 = read_sse(&gateway.chat(None, &body).body);
    assert_eq!(s2.finish.as_deref(), Some("tool_calls"));
    assert_eq!(s2.calls.len(), 1);
    assert_eq!(s2.calls[0].1, "list_folders");
    assert_ne!(s2.calls[0].0, s.calls[0].0);
    // The client appends the second round to the conversation.
    let mut messages = body["messages"].as_array().unwrap().clone();
    messages
        .push(json!({"role": "assistant", "content": null, "tool_calls": [{"id": s2.calls[0].0, "type": "function",
        "function": {"name": "list_folders", "arguments": "{}"}}]}));
    messages.push(json!({"role": "tool", "tool_call_id": s2.calls[0].0, "content": "second result"}));
    let s3 = read_sse(
        &gateway.chat(None, &json!({"model": "haiku", "stream": true, "messages": messages, "tools": tools()})).body,
    );
    assert_eq!(s3.text, "list_folders=second result;");
    assert_eq!(s3.finish.as_deref(), Some("stop"));
    let records = gateway.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["calls"][0]["text"], "first result");
    gateway.assert_no_cli_left();
}

#[test]
fn a_follow_up_that_leaves_a_call_out_continues_with_an_error_for_it() {
    let gateway = tool_gateway(&[]);
    let first = vec![user("Find my invoices")];
    let s = read_sse(
        &gateway.chat(None, &json!({"model": "haiku", "stream": true, "messages": first, "tools": tools()})).body,
    );
    assert_eq!(s.calls.len(), 2);
    // The client takes fewer calls of a turn than the model made when it is over its own limit.
    let body = follow_up(&first, &s.calls[..1], &[(0, "only one")], true);
    let s2 = read_sse(&gateway.chat(None, &body).body);
    assert_eq!(s2.text, "search_mail=only one;list_folders!=the client sent no result for this call;");
    assert_eq!(gateway.records().len(), 1, "the same run was continued");
    gateway.assert_no_cli_left();
}

#[test]
fn a_follow_up_naming_a_call_of_no_turn_is_refused_and_ends_the_run() {
    let gateway = tool_gateway(&[]);
    let first = vec![user("Find my invoices")];
    let s = read_sse(
        &gateway.chat(None, &json!({"model": "haiku", "stream": true, "messages": first, "tools": tools()})).body,
    );
    let mut calls = s.calls.clone();
    calls[1].0 = "call_not_from_this_turn".into();
    let resp = gateway.chat(None, &follow_up(&first, &calls, &[(0, "a"), (1, "b")], true));
    assert_eq!(resp.status, 409);
    assert!(!resp.body.contains("call_not"));
    gateway.assert_no_cli_left();
}

#[test]
fn many_calls_in_one_turn_go_out_together_and_come_back_in_one_follow_up() {
    let calls: Vec<Value> =
        (0..12).map(|i| json!({"name": "search_mail", "input": {"query": format!("q{i}")}})).collect();
    let steps = json!([{"tools": calls}, {"echo": true}]);
    let gateway = Gateway::start(script(json!([{"when": "many", "steps": steps}])), &[], None);
    let first = vec![user("many")];
    let s = read_sse(
        &gateway.chat(None, &json!({"model": "haiku", "stream": true, "messages": first, "tools": tools()})).body,
    );
    assert_eq!(s.calls.len(), 12, "more than the client's 8 is not the gateway's business");
    // The client answers the first 8 and leaves the rest out.
    let results: Vec<(usize, String)> = (0..8).map(|i| (i, format!("r{i}"))).collect();
    let results: Vec<(usize, &str)> = results.iter().map(|(i, t)| (*i, t.as_str())).collect();
    let s2 = read_sse(&gateway.chat(None, &follow_up(&first, &s.calls[..8], &results, true)).body);
    assert!(s2.text.starts_with("search_mail=r0;search_mail=r1;"), "{}", s2.text);
    assert_eq!(s2.text.matches("search_mail!=").count(), 4);
    let record = &gateway.records()[0];
    assert_eq!(record["calls"].as_array().unwrap().len(), 12);
    gateway.assert_no_cli_left();
}

#[test]
fn a_follow_up_with_another_model_is_refused() {
    let gateway = tool_gateway(&[]);
    let first = vec![user("Find my invoices")];
    let s = read_sse(
        &gateway.chat(None, &json!({"model": "haiku", "stream": true, "messages": first, "tools": tools()})).body,
    );
    let mut body = follow_up(&first, &s.calls, &[(0, "a"), (1, "b")], true);
    body["model"] = json!("sonnet");
    assert_eq!(gateway.chat(None, &body).status, 409);
    gateway.assert_no_cli_left();
}

#[test]
fn unknown_ids_start_a_fresh_run_with_the_history_as_data() {
    let gateway = Gateway::start(
        script(
            json!([{"when": "The conversation continues after the tool results", "steps": [{"text": "fresh answer"}]}]),
        ),
        &[],
        None,
    );
    let first = vec![user("Find my invoices")];
    let calls =
        vec![("call_from_an_old_gateway".to_string(), "search_mail".to_string(), "{\"query\":\"x\"}".to_string())];
    let body = follow_up(&first, &calls, &[(0, "OLD RESULT TEXT")], true);
    let s = read_sse(&gateway.chat(None, &body).body);
    assert_eq!(s.text, "fresh answer");
    let records = gateway.wait_records(1);
    let prompt = records[0]["prompt"].as_str().unwrap();
    assert!(prompt.contains("Find my invoices"));
    assert!(prompt.contains("<tool_call id=\"call_from_an_old_gateway\" name=\"search_mail\""));
    assert!(prompt.contains("OLD RESULT TEXT\n</tool_result k=\""));
    gateway.assert_no_cli_left();
}

#[test]
fn a_parked_run_is_killed_when_the_follow_up_does_not_come() {
    let gateway = tool_gateway(&["--followup-timeout", "1"]);
    let first = vec![user("Find my invoices")];
    let s = read_sse(
        &gateway.chat(None, &json!({"model": "haiku", "stream": true, "messages": first, "tools": tools()})).body,
    );
    assert_eq!(s.calls.len(), 2);
    let pid = gateway.wait_records(1)[0]["pid"].as_u64().unwrap() as u32;
    let deadline = Instant::now() + Duration::from_secs(10);
    assert!(wait_gone(pid, Duration::from_secs(10)), "the parked CLI was not killed");
    // The gateway reaps the child and cleans up its directory before logging the reason.
    while !gateway.log().contains("run ended: no tool results in time") {
        assert!(Instant::now() < deadline, "missing follow-up timeout in gateway log: {}", gateway.log());
        std::thread::sleep(Duration::from_millis(50));
    }
    // The ids are gone with the run: a late follow-up becomes a fresh run.
    let late = gateway.chat(None, &follow_up(&first, &s.calls, &[(0, "a"), (1, "b")], true));
    assert_eq!(late.status, 200);
    assert_eq!(gateway.wait_records(2).len(), 2);
    gateway.assert_no_cli_left();
}

#[test]
fn a_client_that_goes_away_ends_the_run() {
    let steps = json!([{"text": "first words"}, {"hang_ms": 30000}, {"text": "never"}]);
    let gateway = Gateway::start(script(json!([{"when": "hang", "steps": steps}])), &["--heartbeat", "1"], None);
    let body = json!({"model": "haiku", "stream": true, "messages": [user("hang")]}).to_string();
    let mut stream = send(gateway.addr, "POST", "/v1/chat/completions", None, Some(&body), false);
    let mut seen = Vec::new();
    let mut buf = [0u8; 4096];
    while !String::from_utf8_lossy(&seen).contains("\"content\"") {
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0);
        seen.extend_from_slice(&buf[..n]);
    }
    let pid = gateway.wait_records(1)[0]["pid"].as_u64().unwrap() as u32;
    assert!(pid_alive(pid));
    let dropped = Instant::now();
    drop(stream);
    assert!(wait_gone(pid, Duration::from_secs(10)), "the CLI outlived its client");
    assert!(dropped.elapsed() < Duration::from_secs(10));
    assert!(gateway.log().contains("run ended: the client went away"));
}

#[test]
fn the_run_cap_gives_429() {
    let steps = json!([{"text": "busy"}, {"hang_ms": 30000}]);
    let gateway = Gateway::start(
        script(json!([{"when": "hang", "steps": steps}, {"when": "quick", "steps": [{"text": "ok"}]}])),
        &["--max-runs", "1", "--heartbeat", "1"],
        None,
    );
    let body = json!({"model": "haiku", "stream": true, "messages": [user("hang")]}).to_string();
    let mut first = send(gateway.addr, "POST", "/v1/chat/completions", None, Some(&body), false);
    let mut buf = [0u8; 4096];
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("\"content\"") {
        let n = first.read(&mut buf).unwrap();
        assert!(n > 0);
        seen.extend_from_slice(&buf[..n]);
    }
    let resp = gateway.chat(None, &json!({"model": "haiku", "messages": [user("quick")]}));
    assert_eq!(resp.status, 429);
    assert_eq!(resp.json()["error"]["message"], "the gateway's own capacity limit was reached; try again shortly");
    drop(first);
    gateway.assert_no_cli_left();
    // The slot comes back.
    let start = Instant::now();
    loop {
        let resp = gateway.chat(None, &json!({"model": "haiku", "messages": [user("quick")]}));
        if resp.status == 200 {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "the slot never came back");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// A request through a proxy at 127.0.0.1 that names `client` in X-Forwarded-For.
fn via_proxy(gateway: &Gateway, path: &str, key: Option<&str>, client: &str) -> Resp {
    let mut headers = format!("X-Forwarded-For: {client}\r\n");
    if let Some(k) = key {
        headers.push_str(&format!("Authorization: Bearer {k}\r\n"));
    }
    request_with(gateway.addr, "GET", path, &headers, None)
}

#[test]
fn wrong_keys_get_401_and_a_lockout() {
    let args = ["--auth-failures", "3", "--lockout", "3", "--trusted-proxy", "127.0.0.1"];
    let gateway = Gateway::start(plain_script(), &args, Some(KEY));
    let ok = gateway.request("GET", "/v1/models", Some(KEY), None);
    assert_eq!(ok.status, 200);
    let none = gateway.request("GET", "/v1/models", None, None);
    assert_eq!(none.status, 401);
    assert_eq!(
        none.json(),
        json!({"error": {"message": "unauthorized", "type": "invalid_request_error", "param": null,
            "code": "invalid_api_key"}})
    );
    assert_eq!(header(&none, "x-should-retry"), Some("false"));
    let started = Instant::now();
    let wrong = gateway.request("POST", "/v1/chat/completions", Some("wrong-key"), Some("{}"));
    assert_eq!(wrong.status, 401);
    assert!(started.elapsed() >= Duration::from_millis(200), "refusals are delayed");

    let client = "203.0.113.9";
    // Not counted: a missing key, an unknown path (404 before the key is looked at).
    for _ in 0..5 {
        assert_eq!(via_proxy(&gateway, "/v1/models", None, client).status, 401);
        assert_eq!(via_proxy(&gateway, "/nothing", Some("wrong"), client).status, 404);
    }
    assert_eq!(via_proxy(&gateway, "/v1/models", Some(KEY), client).status, 200);
    // Three wrong keys that were sent: now even the right key is refused from that client.
    for _ in 0..3 {
        assert_eq!(via_proxy(&gateway, "/v1/models", Some("wrong"), client).status, 401);
    }
    let locked_at = Instant::now();
    assert_eq!(via_proxy(&gateway, "/v1/models", Some(KEY), client).status, 401);
    // Another client behind the proxy, and the proxy itself, are not locked.
    assert_eq!(via_proxy(&gateway, "/v1/models", Some(KEY), "198.51.100.7").status, 200);
    assert_eq!(gateway.request("GET", "/v1/models", Some(KEY), None).status, 200);
    // The client cannot get out by writing another address on the left: the rightmost address
    // the proxy did not add is the one that counts.
    let spoofed = format!("198.51.100.20, {client}");
    assert_eq!(via_proxy(&gateway, "/v1/models", Some(KEY), &spoofed).status, 401);
    // Tries while locked do not make the lockout longer: it ends 3 s after it began.
    while locked_at.elapsed() < Duration::from_millis(2500) {
        assert_eq!(via_proxy(&gateway, "/v1/models", Some("wrong"), client).status, 401);
        std::thread::sleep(Duration::from_millis(300));
    }
    while locked_at.elapsed() < Duration::from_millis(3300) {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(via_proxy(&gateway, "/v1/models", Some(KEY), client).status, 200);
    assert!(gateway.records().is_empty());
}

#[test]
fn loopback_is_never_locked_out_and_any_presented_key_may_be_the_right_one() {
    let gateway = Gateway::start(plain_script(), &["--auth-failures", "2", "--lockout", "60"], Some(KEY));
    for _ in 0..4 {
        assert_eq!(gateway.request("GET", "/v1/models", Some("wrong"), None).status, 401);
    }
    assert_eq!(gateway.request("GET", "/v1/models", Some(KEY), None).status, 200);
    // A placeholder in one header and the key in the other: let in.
    let both = format!("Authorization: Bearer placeholder\r\nx-api-key: {KEY}\r\n");
    assert_eq!(request_with(gateway.addr, "GET", "/v1/models", &both, None).status, 200);
    let both = format!("Authorization: Bearer {KEY}\r\nx-api-key: placeholder\r\n");
    assert_eq!(request_with(gateway.addr, "GET", "/v1/models", &both, None).status, 200);
}

#[test]
fn bodies_that_are_too_large_get_413() {
    let gateway = Gateway::start(plain_script(), &["--max-body", "1000"], None);
    let body = json!({"model": "haiku", "messages": [user(&"x".repeat(2000))]});
    let resp = gateway.chat(None, &body);
    assert_eq!(resp.status, 413);
    assert!(!resp.body.contains("xxxx"));
    assert!(gateway.records().is_empty());
}

#[test]
fn models_off_the_list_are_refused() {
    let gateway = Gateway::start(plain_script(), &["--model", "my-model"], None);
    let resp = gateway.chat(None, &json!({"model": "--dangerously-skip-permissions", "messages": [user("Say hello")]}));
    assert_eq!(resp.status, 404);
    assert_eq!(resp.json()["error"]["message"], "this model is not offered by the gateway");
    assert_eq!(resp.json()["error"]["code"], "model_not_found");
    assert_eq!(resp.json()["error"]["param"], "model");
    let resp = gateway.chat(None, &json!({"model": "gpt-4o", "messages": [user("Say hello")]}));
    assert_eq!(resp.status, 404);
    assert!(gateway.records().is_empty(), "no CLI was started");
    let resp = gateway.chat(None, &json!({"model": "my-model", "messages": [user("Say hello")]}));
    assert_eq!(resp.status, 200);
    let records = gateway.wait_records(1);
    assert!(records[0]["args"].as_array().unwrap().iter().any(|a| a == "my-model"));
    let bad_tool = json!([{"type": "function", "function": {"name": "../../etc"}}]);
    let resp = gateway.chat(None, &json!({"model": "haiku", "messages": [user("Say hello")], "tools": bad_tool}));
    assert_eq!(resp.status, 400);
}

#[test]
fn refuses_to_start_on_a_private_or_public_address_without_what_it_needs() {
    let (code, err) = start_fails(&["--host", "192.168.1.10"], None);
    assert_ne!(code, Some(0));
    assert!(err.contains("without a key"), "{err}");
    let (code, err) = start_fails(&["--host", "10.8.0.1"], None);
    assert_ne!(code, Some(0));
    assert!(err.contains("without a key"), "{err}");
    let (code, err) = start_fails(&["--host", "0.0.0.0"], Some(KEY));
    assert_ne!(code, Some(0));
    assert!(err.contains("--allow-public"), "{err}");
    let (code, err) = start_fails(&["--key", KEY], None);
    assert_ne!(code, Some(0));
    assert!(!err.contains(KEY));
}

#[test]
fn the_mcp_port_answers_nothing_without_the_run_secret() {
    let gateway = tool_gateway(&["--followup-timeout", "3"]);
    let first = vec![user("Find my invoices")];
    let s = read_sse(
        &gateway.chat(None, &json!({"model": "haiku", "stream": true, "messages": first, "tools": tools()})).body,
    );
    assert_eq!(s.calls.len(), 2);
    let record = &gateway.wait_records(1)[0];
    let url = record["mcp_url"].as_str().unwrap();
    let secret = record["mcp_secret"].as_str().unwrap();
    let rest = url.strip_prefix("http://").unwrap();
    let (host, path) = rest.split_once('/').unwrap();
    let mcp: std::net::SocketAddr = host.parse().unwrap();
    assert!(mcp.ip().is_loopback());
    assert_ne!(mcp.port(), gateway.addr.port());
    let path = format!("/{path}");
    let list = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
    for (key, p) in [
        (None, path.as_str()),
        (Some("wrong"), path.as_str()),
        (Some(KEY), path.as_str()),
        (None, "/"),
        (None, "/mcp/x"),
    ] {
        let resp = request(mcp, "POST", p, key, Some(list));
        assert_eq!(resp.status, 401);
        assert_eq!(resp.body, "");
    }
    let resp = request(mcp, "POST", &path, Some(secret), Some(list));
    assert_eq!(resp.status, 200);
    assert_eq!(resp.json()["result"]["tools"][1]["name"], "list_folders");
    // Without this the CLI replaces a result over 50,000 characters with a note.
    assert_eq!(resp.json()["result"]["tools"][1]["_meta"]["anthropic/maxResultSizeChars"], 500_000);
    // Another run's secret does not open this run: the secret is per run.
    let second = vec![user("Find my invoices again")];
    let s = read_sse(
        &gateway.chat(None, &json!({"model": "haiku", "stream": true, "messages": second, "tools": tools()})).body,
    );
    assert_eq!(s.calls.len(), 2);
    let records = gateway.wait_records(2);
    // The records come in directory order, not in the order the runs started: take the other run's.
    let other = records.iter().find(|r| r["mcp_secret"].as_str() != Some(secret)).expect("a second run's record");
    let other_secret = other["mcp_secret"].as_str().unwrap();
    let other_path =
        format!("/{}", other["mcp_url"].as_str().unwrap().split_once("//").unwrap().1.split_once('/').unwrap().1);
    assert_ne!(other_secret, secret);
    assert_ne!(other_path, path);
    assert_eq!(request(mcp, "POST", &path, Some(other_secret), Some(list)).status, 401);
    assert_eq!(request(mcp, "POST", &other_path, Some(secret), Some(list)).status, 401);
    assert_eq!(request(mcp, "POST", &other_path, Some(other_secret), Some(list)).status, 200);
    gateway.assert_no_cli_left();
}

#[test]
fn nothing_of_a_request_answer_key_or_secret_reaches_the_log_or_an_error() {
    let steps = json!([
        {"text": "SECRET-ANSWER-TEXT "},
        {"tools": [{"name": "search_mail", "input": {"query": "SECRET-ARGUMENT"}}]},
        {"echo": true}
    ]);
    let gateway = Gateway::start(
        script(json!([
            {"when": "SECRET-REQUEST-TEXT", "steps": steps},
            {"when": "please fail", "steps": [{"error": "SECRET-CLI-ERROR"}]},
        ])),
        &[],
        Some(KEY),
    );
    let first = vec![json!({"role": "system", "content": "SECRET-SYSTEM-TEXT"}), user("SECRET-REQUEST-TEXT")];
    let s = read_sse(
        &gateway.chat(Some(KEY), &json!({"model": "haiku", "stream": true, "messages": first, "tools": tools()})).body,
    );
    assert_eq!(s.calls.len(), 1);
    let body = follow_up(&first, &s.calls, &[(0, "SECRET-RESULT-TEXT")], false);
    let resp = gateway.chat(Some(KEY), &body);
    assert_eq!(resp.status, 200);
    assert!(resp.body.contains("SECRET-RESULT-TEXT"));
    let failed = gateway.chat(Some(KEY), &json!({"model": "haiku", "messages": [user("please fail")]}));
    assert_eq!(failed.status, 502);
    let mut error_bodies = vec![failed.body.clone()];
    error_bodies
        .push(gateway.chat(Some(KEY), &json!({"model": "nope", "messages": [user("SECRET-REQUEST-TEXT")]})).body);
    error_bodies.push(gateway.chat(Some("not-the-key"), &json!({"messages": [user("SECRET-REQUEST-TEXT")]})).body);
    let secret = gateway.records().iter().find_map(|r| r["mcp_secret"].as_str().map(str::to_owned)).unwrap();
    gateway.assert_no_cli_left();
    let log = gateway.stop();
    assert!(log.contains("api POST /v1/chat/completions 200"), "{log}");
    assert!(log.contains("mcp POST /mcp 200"), "{log}");
    for needle in [
        "SECRET-REQUEST-TEXT",
        "SECRET-SYSTEM-TEXT",
        "SECRET-ANSWER-TEXT",
        "SECRET-ARGUMENT",
        "SECRET-RESULT-TEXT",
        "SECRET-CLI-ERROR",
        KEY,
        &secret,
        API_KEY,
        "call_",
        "toolu_",
    ] {
        assert!(!log.contains(needle), "the log contains {needle}:\n{log}");
        for body in &error_bodies {
            assert!(!body.contains(needle), "an error contains {needle}: {body}");
        }
    }
}

/// Ctrl+C cannot be sent to a child process from a test on Windows; SIGTERM is checked on Unix.
#[cfg(unix)]
#[test]
fn sigterm_kills_every_run_and_stops() {
    let steps = json!([{"text": "started"}, {"hang_ms": 30000}]);
    let gateway = Gateway::start(script(json!([{"when": "hang", "steps": steps}])), &[], None);
    let body = json!({"model": "haiku", "stream": true, "messages": [user("hang")]}).to_string();
    let mut stream = send(gateway.addr, "POST", "/v1/chat/completions", None, Some(&body), false);
    let mut seen = Vec::new();
    let mut buf = [0u8; 4096];
    while !String::from_utf8_lossy(&seen).contains("\"content\"") {
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0);
        seen.extend_from_slice(&buf[..n]);
    }
    let pid = gateway.wait_records(1)[0]["pid"].as_u64().unwrap() as u32;
    let status = std::process::Command::new("kill").args(["-TERM", &gateway.pid().to_string()]).status().unwrap();
    assert!(status.success());
    assert!(wait_gone(pid, Duration::from_secs(15)), "the CLI outlived the gateway");
    let log = gateway.wait_exit(Duration::from_secs(20)).expect("the gateway did not stop");
    assert!(log.contains("run ended: the gateway is shutting down"), "{log}");
    assert!(log.contains("stopped"), "{log}");
}

// ---- added: Anthropic Messages, usage, effort, health, attachments, room, config, unit ------

fn messages_request(gateway: &Gateway, body: &Value) -> Resp {
    messages(gateway.addr, None, body)
}

fn anthropic_tools() -> Value {
    json!([
        {"name": "search_mail", "description": "Search the mailbox.",
         "input_schema": {"type": "object", "properties": {"query": {"type": "string"}}}},
        {"name": "list_folders", "description": "List the folders.", "input_schema": {"type": "object"}}
    ])
}

#[test]
fn the_messages_endpoint_streams_parks_and_continues_with_error_results() {
    let gateway = Gateway::start(
        script(json!([
            {"when": "Find my invoices", "steps": two_tool_steps()},
            {"when": "Say hello", "steps": [{"text": "Hello from the fake CLI."}]},
        ])),
        &[],
        Some(KEY),
    );
    // A plain whole answer.
    let plain = json!({"model": "haiku", "max_tokens": 32000, "system": "Be brief.",
        "messages": [{"role": "user", "content": "Say hello"}]});
    let resp = messages(gateway.addr, Some(KEY), &plain);
    assert_eq!(resp.status, 200);
    let v = resp.json();
    assert_eq!(v["type"], "message");
    assert_eq!(v["content"][0]["text"], "Hello from the fake CLI.");
    assert_eq!(v["stop_reason"], "end_turn");
    assert_eq!(v["usage"]["output_tokens"], 9);
    // Ids as the Messages API writes them: `msg_01` and 22 letters and digits.
    let id = v["id"].as_str().unwrap();
    assert!(id.starts_with("msg_01") && id.len() == 28 && id[4..].chars().all(|c| c.is_ascii_alphanumeric()), "{id}");

    // A wrong key: Anthropic's error form.
    let refused = messages(gateway.addr, Some("wrong-key-0123456789abcdef0123456789"), &plain);
    assert_eq!(refused.status, 401);
    assert_eq!(refused.json()["type"], "error");
    assert_eq!(refused.json()["error"]["type"], "authentication_error");

    // Streamed, with tools.
    let first = json!([{"role": "user", "content": "Find my invoices"}]);
    let body = json!({"model": "haiku", "max_tokens": 32000, "stream": true, "messages": first,
        "tools": anthropic_tools(), "output_config": {"effort": "high"}});
    let resp = messages(gateway.addr, Some(KEY), &body);
    assert_eq!(resp.status, 200);
    let (s, usage) = read_anthropic_sse(&resp.body);
    assert_eq!(s.text, "Let me look. ");
    assert_eq!(s.finish.as_deref(), Some("tool_use"));
    assert!(s.done && s.error.is_none());
    assert_eq!(s.calls.len(), 2);
    assert_eq!(serde_json::from_str::<Value>(&s.calls[0].2).unwrap(), json!({"query": "invoice"}));
    // A tool use is named as the Messages API names one: `toolu_01` and 22 letters and digits.
    for (id, _, _) in &s.calls {
        assert!(id.starts_with("toolu_01") && id.len() == 30, "{id}");
        assert!(id[6..].chars().all(|c| c.is_ascii_alphanumeric()), "{id}");
    }
    assert_eq!(usage["output_tokens"], 7);
    let records = gateway.wait_records(2);
    let record = records.iter().find(|r| r["prompt"] == "Find my invoices").unwrap();
    let args: Vec<&str> = record["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
    assert!(args.windows(2).any(|w| w == ["--effort", "high"]), "{args:?}");

    // The follow-up as the client sends it: the assistant turn's blocks back, then tool_result
    // blocks; the second is an error.
    let assistant: Vec<Value> = std::iter::once(json!({"type": "text", "text": "Let me look. "}))
        .chain(s.calls.iter().map(|(id, name, input)| {
            json!({"type": "tool_use", "id": id, "name": name, "input": serde_json::from_str::<Value>(input).unwrap()})
        }))
        .collect();
    let mut list = first.as_array().unwrap().clone();
    list.push(json!({"role": "assistant", "content": assistant}));
    list.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": s.calls[0].0, "content": "2 invoices", "is_error": false},
        {"type": "tool_result", "tool_use_id": s.calls[1].0, "content": "folder list failed", "is_error": true}]}));
    let body =
        json!({"model": "haiku", "max_tokens": 32000, "stream": true, "messages": list, "tools": anthropic_tools()});
    let (s2, _) = read_anthropic_sse(&messages(gateway.addr, Some(KEY), &body).body);
    assert_eq!(s2.text, "search_mail=2 invoices;list_folders!=folder list failed;");
    assert_eq!(s2.finish.as_deref(), Some("end_turn"));
    assert!(s2.done);
    assert_eq!(gateway.records().len(), 2, "the same run was continued");
    gateway.assert_no_cli_left();
}

#[test]
fn usage_is_reported_and_effort_reaches_the_cli() {
    let gateway = tool_gateway(&["--effort", "low"]);
    let first = vec![user("Find my invoices")];
    let body = json!({"model": "haiku", "stream": true, "stream_options": {"include_usage": true},
        "messages": first, "tools": tools(), "reasoning_effort": "xhigh"});
    let resp = gateway.chat(None, &body);
    let s = read_sse(&resp.body);
    assert_eq!(s.calls.len(), 2);
    let usage_chunk = resp
        .body
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|d| *d != "[DONE]")
        .map(|d| serde_json::from_str::<Value>(d).unwrap())
        .find(|v| v["usage"].is_object())
        .expect("a usage chunk");
    assert_eq!(usage_chunk["choices"], json!([]));
    assert_eq!(usage_chunk["usage"]["prompt_tokens"], 110);
    assert_eq!(usage_chunk["usage"]["completion_tokens"], 7);
    let whole = gateway.chat(None, &follow_up(&first, &s.calls, &[(0, "a"), (1, "b")], false));
    assert_eq!(header(&whole, "x-effort-used"), Some("xhigh"));
    assert_eq!(whole.json()["usage"]["prompt_tokens"], 23);
    assert_eq!(whole.json()["usage"]["completion_tokens"], 9);
    // What the CLI passes on of the service's own usage reaches the client in each protocol's
    // words: the thinking's tokens, how long the cache writes are kept, the service tier.
    assert_eq!(whole.json()["usage"]["completion_tokens_details"]["reasoning_tokens"], 4);
    let answer =
        messages(gateway.addr, None, &json!({"model": "haiku", "max_tokens": 64, "messages": [user("Say hello")]}));
    assert_eq!(
        answer.json()["usage"],
        json!({"input_tokens": 20, "cache_creation_input_tokens": 3, "cache_read_input_tokens": 0, "output_tokens": 9,
            "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 3},
            "service_tier": "standard", "output_tokens_details": {"thinking_tokens": 4}})
    );
    let response = responses(&gateway, None, &json!({"model": "haiku", "input": "Say hello"}));
    assert_eq!(response.json()["usage"]["output_tokens_details"], json!({"reasoning_tokens": 4}));

    // The model default supersedes the legacy global fallback.
    let plain = gateway.chat(None, &json!({"model": "haiku", "messages": [user("no tools here")]}));
    assert_eq!(plain.status, 200);
    let records = gateway.wait_records(2);
    let efforts: Vec<String> = records
        .iter()
        .map(|r| {
            let args: Vec<&str> = r["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
            args.windows(2).find(|w| w[0] == "--effort").map(|w| w[1].to_string()).unwrap_or_default()
        })
        .collect();
    assert!(efforts.contains(&"xhigh".to_string()) && efforts.contains(&"medium".to_string()), "{efforts:?}");
    let bad = gateway.chat(None, &json!({"messages": [user("x")], "reasoning_effort": "--model"}));
    assert_eq!(bad.status, 400);
    gateway.assert_no_cli_left();
}

#[test]
fn health_needs_no_key_and_single_models_can_be_read() {
    let gateway = Gateway::start(plain_script(), &[], Some(KEY));
    let health = gateway.request("GET", "/health", None, None);
    assert_eq!(health.status, 204);
    assert_eq!(health.body, "");
    assert_eq!(gateway.request("GET", "/v1/models", None, None).status, 401);
    let one = gateway.request("GET", "/v1/models/haiku", Some(KEY), None);
    assert_eq!(one.status, 200);
    assert_eq!(one.json()["id"], "haiku");
    assert_eq!(gateway.request("GET", "/v1/models/gpt-4", Some(KEY), None).status, 404);
    // The list serves both kinds of client: OpenAI's fields and Anthropic's.
    let headers = format!("x-api-key: {KEY}\r\nanthropic-version: 2026-10-21\r\n");
    let list = request_with(gateway.addr, "GET", "/v1/models?limit=1000", &headers, None).json();
    assert_eq!(list["has_more"], false);
    assert_eq!(list["data"][1]["display_name"], "haiku");
    assert_eq!(list["data"][1]["capabilities"]["effort"]["max"]["supported"], true);
    assert!(gateway.log().contains("api GET /health 204"));
}

#[test]
fn attachments_that_cannot_be_carried_are_refused_in_fixed_words() {
    let gateway = Gateway::start(plain_script(), &[], None);
    let with = |part: Value| {
        json!({"model": "haiku", "messages": [{"role": "user", "content": [
        {"type": "text", "text": "Say hello"}, part]}]})
    };
    let cases = [
        (json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,SECRETPIXELS"}}), "invalid_image"),
        (
            json!({"type": "image_url", "image_url": {"url": "https://example.com/SECRETPIXELS.png"}}),
            "image_url_not_supported",
        ),
        (
            json!({"type": "input_audio", "input_audio": {"data": "SECRETPIXELS", "format": "wav"}}),
            "unsupported_content",
        ),
        (json!({"type": "file", "file": {"file_data": "SECRETPIXELS", "filename": "a.pdf"}}), "unsupported_content"),
    ];
    for (part, code) in cases {
        let resp = gateway.chat(None, &with(part));
        assert_eq!(resp.status, 400);
        assert_eq!(resp.json()["error"]["code"], code);
        assert_eq!(resp.json()["error"]["param"], "messages");
        assert!(!resp.body.contains("SECRETPIXELS"));
    }
    let url = gateway.chat(None, &with(json!({"type": "image_url", "image_url": {"url": "http://127.0.0.1:1/x.png"}})));
    assert_eq!(
        url.json()["error"]["message"],
        "the gateway does not fetch image URLs; send the image inline as a data:image/...;base64, URL"
    );
    let image = json!({"model": "haiku", "max_tokens": 10, "messages": [{"role": "user", "content": [
        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "SECRETPIXELS"}}]}]});
    let resp = messages(gateway.addr, None, &image);
    assert_eq!(resp.status, 400);
    assert_eq!(resp.json()["type"], "error");
    assert!(!resp.body.contains("SECRETPIXELS"));
    assert!(gateway.records().is_empty(), "no CLI was started");
    assert!(!gateway.stop().contains("SECRETPIXELS"));
}

/// A 1x1 PNG.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

fn args_of(record: &Value) -> Vec<String> {
    record["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect()
}

#[test]
fn an_image_request_reaches_the_cli_as_one_stream_json_user_message() {
    let gateway = Gateway::start(
        script(json!([{"when": "What colour", "steps": [{"text": "Red."}]},
            {"when": "Say hello", "steps": [{"text": "Hello."}]}])),
        &[],
        None,
    );
    let url = format!("data:image/png;base64,{PNG}");
    let body = json!({"model": "haiku", "stream": true, "messages": [
        {"role": "system", "content": "Be brief."},
        {"role": "user", "content": "Remember apple."},
        {"role": "assistant", "content": "OK."},
        {"role": "user", "content": [{"type": "text", "text": "What colour is this?"},
            {"type": "image_url", "image_url": {"url": url, "detail": "high"}}]}]});
    let s = read_sse(&gateway.chat(None, &body).body);
    assert_eq!(s.text, "Red.");
    assert_eq!(s.finish.as_deref(), Some("stop"));
    // A text-only request still goes as plain text.
    let plain = gateway.chat(None, &json!({"model": "haiku", "messages": [user("Say hello")]}));
    assert_eq!(plain.status, 200);
    let records = gateway.wait_records(2);
    let image_run = records.iter().find(|r| r["prompt"].as_str().unwrap().contains("What colour")).unwrap();
    let args = args_of(image_run);
    assert!(args.windows(2).any(|w| w == ["--input-format", "stream-json"]), "{args:?}");
    assert!(args.windows(2).any(|w| w == ["--output-format", "stream-json"]));
    assert_eq!(args[args.iter().position(|a| a == "--tools").unwrap() + 1], "");
    assert!(args.contains(&"--no-session-persistence".to_string()));
    assert!(!args.iter().any(|a| a.contains(PNG)), "the image is never on the command line");
    let lines = image_run["stdin_json"].as_array().unwrap();
    assert_eq!(lines.len(), 1, "the whole conversation is one user message");
    let line = &lines[0];
    assert_eq!(line["type"], "user");
    assert_eq!(line["message"]["role"], "user");
    let content = line["message"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "text");
    let text = content[0]["text"].as_str().unwrap();
    assert!(text.starts_with("Earlier in this conversation:"));
    assert!(text.contains("Remember apple."));
    assert!(text.ends_with(
        "The user now says:
What colour is this?"
    ));
    assert_eq!(
        content[1],
        json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}})
    );
    assert_eq!(image_run["system"], "Be brief.");
    let text_run = records.iter().find(|r| r["prompt"] == "Say hello").unwrap();
    assert!(!args_of(text_run).contains(&"--input-format".to_string()));
    assert_eq!(text_run["stdin_json"], json!([]));
    gateway.assert_no_cli_left();
    assert!(!gateway.stop().contains(&PNG[..40]), "image data never reaches the log");
}

#[test]
fn an_anthropic_image_request_with_tools_is_parked_and_continued() {
    let gateway = Gateway::start(script(json!([{"when": "Find my invoices", "steps": two_tool_steps()}])), &[], None);
    let first = json!([{"role": "user", "content": [
        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}},
        {"type": "text", "text": "Find my invoices like this one"}]}]);
    let body =
        json!({"model": "haiku", "max_tokens": 1000, "stream": true, "messages": first, "tools": anthropic_tools()});
    let (s, _) = read_anthropic_sse(&messages(gateway.addr, None, &body).body);
    assert_eq!(s.calls.len(), 2);
    let record = &gateway.wait_records(1)[0];
    let content = &record["stdin_json"][0]["message"]["content"];
    assert_eq!(content[0]["type"], "image");
    assert_eq!(content[1], json!({"type": "text", "text": "Find my invoices like this one"}));
    assert!(args_of(record).contains(&"--mcp-config".to_string()));
    let assistant: Vec<Value> = s.calls.iter().map(|(id, name, input)| {
        json!({"type": "tool_use", "id": id, "name": name, "input": serde_json::from_str::<Value>(input).unwrap()})
    }).collect();
    let mut list = first.as_array().unwrap().clone();
    list.push(json!({"role": "assistant", "content": assistant}));
    list.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": s.calls[0].0, "content": "A"},
        {"type": "tool_result", "tool_use_id": s.calls[1].0, "content": "B"}]}));
    let body =
        json!({"model": "haiku", "max_tokens": 1000, "stream": true, "messages": list, "tools": anthropic_tools()});
    let (s2, _) = read_anthropic_sse(&messages(gateway.addr, None, &body).body);
    assert_eq!(s2.text, "search_mail=A;list_folders=B;");
    assert_eq!(gateway.records().len(), 1, "the same run was continued");
    gateway.assert_no_cli_left();
}

#[test]
fn image_limits_hold() {
    let few = Gateway::start(plain_script(), &["--max-images", "1"], None);
    let small = Gateway::start(plain_script(), &["--max-image-bytes", "50"], None);
    let url = format!("data:image/png;base64,{PNG}");
    let image = json!({"type": "image_url", "image_url": {"url": url}});
    let two = json!({"model": "haiku", "messages": [{"role": "user", "content": [image, image]}]});
    let resp = few.chat(None, &two);
    assert_eq!((resp.status, resp.json()["error"]["code"].as_str()), (400, Some("too_many_images")));
    let one = json!({"model": "haiku", "messages": [{"role": "user", "content": [image]}]});
    assert_eq!(small.chat(None, &one).json()["error"]["code"], "image_too_large");
    let jpeg = json!({"model": "haiku", "messages": [{"role": "user", "content": [
        {"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{PNG}")}}]}]});
    assert_eq!(few.chat(None, &jpeg).json()["error"]["code"], "invalid_image", "declared JPEG, holds PNG");
    assert!(few.records().is_empty() && small.records().is_empty());
}

#[test]
fn max_tokens_ends_the_answer_at_the_first_cut_turn() {
    let gateway = Gateway::start(
        script(json!([{"when": "Count", "steps": [{"text": "one, two, "}, {"max_tokens": true}]}])),
        &[],
        None,
    );
    let body = json!({"model": "haiku", "stream": true, "max_completion_tokens": 7, "messages": [user("Count")]});
    let s = read_sse(&gateway.chat(None, &body).body);
    assert_eq!(s.text, "one, two, ");
    assert_eq!(s.finish.as_deref(), Some("length"));
    assert!(s.done && s.error.is_none());
    let whole = gateway.chat(None, &json!({"model": "haiku", "max_tokens": 9, "messages": [user("Count")]}));
    assert_eq!(whole.json()["choices"][0]["finish_reason"], "length");
    assert_eq!(whole.json()["choices"][0]["message"]["content"], "one, two, ");
    assert_eq!(whole.json()["usage"]["completion_tokens"], 12);
    let anthropic =
        messages(gateway.addr, None, &json!({"model": "haiku", "max_tokens": 11, "messages": [user("Count")]}));
    assert_eq!(anthropic.json()["stop_reason"], "max_tokens");
    let records = gateway.wait_records(3);
    let limits: Vec<String> = records.iter().map(|r| r["max_output_tokens"].as_str().unwrap().to_string()).collect();
    // The CLI's turns always get the gateway's budget, so thinking cannot use up a small limit.
    assert_eq!(limits, ["128000", "128000", "128000"]);
    gateway.assert_no_cli_left();
    let log = gateway.stop();
    assert!(log.contains("run ended: the answer reached a stop sequence or its token limit"), "{log}");
}

#[test]
fn a_small_max_tokens_cuts_the_visible_text_at_about_four_characters_a_token() {
    let steps = json!([{"text": "Hello from "}, {"text": "the fake CLI."}, {"hang_ms": 20000}]);
    let exact = json!([{"text": "12345678"}]);
    let gateway =
        Gateway::start(script(json!([{"when": "Hi", "steps": steps}, {"when": "Exactly", "steps": exact}])), &[], None);
    let whole = gateway.chat(None, &json!({"model": "haiku", "max_tokens": 2, "messages": [user("Hi")]}));
    assert_eq!(whole.json()["choices"][0]["message"]["content"], "Hello fr");
    assert_eq!(whole.json()["choices"][0]["finish_reason"], "length");
    // The turn was cut in its middle, so the service's own count for it never came: the usage is
    // the input the service named when the turn began (20 + 3 written to the cache + 3400 read
    // from it) and the output estimated from the text that was sent (8 characters, 2 tokens).
    let usage = &whole.json()["usage"];
    assert_eq!(usage["prompt_tokens"], 3423, "{usage}");
    assert_eq!(usage["prompt_tokens_details"]["cached_tokens"], 3400);
    assert_eq!(usage["completion_tokens"], 2);
    assert_eq!(usage["total_tokens"], 3425);
    // An answer that fits the limit exactly is not cut: it ends as the model ended it.
    let fits = gateway.chat(None, &json!({"model": "haiku", "max_tokens": 2, "messages": [user("Exactly")]}));
    assert_eq!(fits.json()["choices"][0]["message"]["content"], "12345678");
    assert_eq!(fits.json()["choices"][0]["finish_reason"], "stop");
    assert_eq!(fits.json()["usage"]["completion_tokens"], 9, "the service's own count of a whole turn");
    let body = json!({"model": "haiku", "stream": true, "max_tokens": 4, "messages": [user("Hi")]});
    let s = read_sse(&gateway.chat(None, &body).body);
    assert_eq!(s.text, "Hello from the f");
    assert_eq!(s.finish.as_deref(), Some("length"));
    let anthropic = messages(gateway.addr, None, &json!({"model": "haiku", "max_tokens": 3, "messages": [user("Hi")]}));
    assert_eq!(anthropic.json()["content"][0]["text"], "Hello from t");
    assert_eq!(anthropic.json()["stop_reason"], "max_tokens");
    let usage = &anthropic.json()["usage"];
    assert_eq!((usage["input_tokens"].as_u64(), usage["output_tokens"].as_u64()), (Some(20), Some(3)), "{usage}");
    assert_eq!(usage["cache_read_input_tokens"], 3400);
    // The hanging CLI is ended at once.
    gateway.assert_no_cli_left();
}

#[test]
fn stop_sequences_cut_the_answer() {
    let gateway = Gateway::start(
        script(json!([{"when": "Go", "steps": [{"text": "alpha beta STOP gamma"}, {"hang_ms": 20000}]}])),
        &[],
        None,
    );
    let s = read_sse(
        &gateway
            .chat(
                None,
                &json!({"model": "haiku", "stream": true, "stop": ["STOP", "zzz"],
        "messages": [user("Go")]}),
            )
            .body,
    );
    assert_eq!(s.text, "alpha beta ");
    assert_eq!(s.finish.as_deref(), Some("stop"));
    assert!(s.done);
    let whole = messages(
        gateway.addr,
        None,
        &json!({"model": "haiku", "max_tokens": 100, "stop_sequences": ["STOP"],
        "messages": [user("Go")]}),
    );
    let v = whole.json();
    assert_eq!(v["stop_reason"], "stop_sequence");
    assert_eq!(v["stop_sequence"], "STOP");
    assert_eq!(v["content"][0]["text"], "alpha beta ");
    // A stop sequence cuts the turn too: its input as named at its start, its output estimated
    // from the eleven characters sent.
    assert_eq!((v["usage"]["input_tokens"].as_u64(), v["usage"]["output_tokens"].as_u64()), (Some(20), Some(3)));
    // The CLI was hanging after the stop; it is ended at once.
    gateway.assert_no_cli_left();
}

#[test]
fn json_answers_are_asked_for_and_checked() {
    let gateway = Gateway::start(
        script(json!([
            {"when": "good", "steps": [{"text": "```json\n{\"a\": 1}\n```"}]},
            {"when": "bad", "steps": [{"text": "Sure! a=1"}]},
        ])),
        &[],
        None,
    );
    let schema = json!({"type": "object", "properties": {"a": {"type": "integer"}}});
    let body = json!({"model": "haiku", "messages": [{"role": "system", "content": "Be brief."}, user("good")],
        "response_format": {"type": "json_schema", "json_schema": {"name": "x", "schema": schema, "strict": true}}});
    let resp = gateway.chat(None, &body);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.json()["choices"][0]["message"]["content"], "{\"a\": 1}");
    let bad = gateway.chat(
        None,
        &json!({"model": "haiku", "messages": [user("bad")],
        "response_format": {"type": "json_object"}}),
    );
    // Not JSON: given as it is, as OpenAI's JSON mode does (the gateway asked for JSON).
    assert_eq!(bad.status, 200);
    assert_eq!(bad.json()["choices"][0]["message"]["content"], "Sure! a=1");
    // Streamed, the fence comes off as well.
    let mut streamed = body.clone();
    streamed["stream"] = json!(true);
    let s = read_sse(&gateway.chat(None, &streamed).body);
    assert_eq!(s.text, "{\"a\": 1}");
    assert!(s.done && s.error.is_none());
    let records = gateway.wait_records(3);
    let good = records.iter().find(|r| r["prompt"] == "good").unwrap();
    let system = good["system"].as_str().unwrap();
    assert!(system.starts_with("Be brief.\n\nAnswer with a single JSON object"), "{system}");
    assert!(system.contains(r#""properties":{"a":{"type":"integer"}}"#));
    // The Messages API's structured outputs (`output_config.format`) are asked for and tidied
    // the same way, whole and streamed.
    let body = json!({"model": "haiku", "max_tokens": 1024, "system": "Be exact.", "messages": [user("good")],
        "output_config": {"format": {"type": "json_schema", "schema": schema}}});
    let resp = messages(gateway.addr, None, &body);
    assert_eq!(resp.json()["content"], json!([{"type": "text", "text": "{\"a\": 1}"}]), "{}", resp.body);
    let mut streamed = body.clone();
    streamed["stream"] = json!(true);
    assert_eq!(read_anthropic_sse(&messages(gateway.addr, None, &streamed).body).0.text, "{\"a\": 1}");
    let records = gateway.wait_records(5);
    let asked = records.iter().find(|r| r["system"].as_str().is_some_and(|s| s.starts_with("Be exact."))).unwrap();
    assert!(asked["system"].as_str().unwrap().contains(r#""properties":{"a":{"type":"integer"}}"#), "{asked}");
    let bad = json!({"model": "haiku", "max_tokens": 8, "messages": [user("good")],
        "output_config": {"format": {"type": "xml"}}});
    let refused = messages(gateway.addr, None, &bad);
    assert_eq!(refused.status, 400);
    assert_eq!(refused.json()["error"]["message"], "output_config.format must be a json_schema format with a schema");
    gateway.assert_no_cli_left();
    assert!(gateway.log().contains("fmt=yes"));
}

#[test]
fn without_parallel_tool_calls_one_call_goes_out_and_the_model_hears_why() {
    let gateway = tool_gateway(&[]);
    let first = vec![user("Find my invoices")];
    let s = read_sse(
        &gateway
            .chat(
                None,
                &json!({"model": "haiku", "stream": true, "messages": first,
        "tools": tools(), "parallel_tool_calls": false}),
            )
            .body,
    );
    assert_eq!(s.calls.len(), 1);
    assert_eq!(s.calls[0].1, "search_mail");
    let mut body = follow_up(&first, &s.calls, &[(0, "R")], true);
    body["parallel_tool_calls"] = json!(false);
    let s2 = read_sse(&gateway.chat(None, &body).body);
    assert_eq!(
        s2.text,
        "search_mail=R;list_folders!=the client takes one tool call at a time; make this call again after the first one's result;"
    );
    gateway.assert_no_cli_left();
}

#[test]
fn a_named_tool_choice_offers_only_that_tool() {
    let gateway = tool_gateway(&["--followup-timeout", "2"]);
    let body = json!({"model": "haiku", "stream": true, "messages": [user("Find my invoices")], "tools": tools(),
        "tool_choice": {"type": "function", "function": {"name": "search_mail"}}});
    let s = read_sse(&gateway.chat(None, &body).body);
    // The fake's second call names a tool that is not offered; the gateway does not hand it out.
    assert_eq!(s.calls.len(), 1);
    let record = &gateway.wait_records(1)[0];
    assert_eq!(record["tools"], json!(["search_mail"]));
    assert!(record["system"].as_str().unwrap().contains("Answer by calling the tool search_mail."));
    gateway.assert_no_cli_left();
}

#[test]
fn a_new_request_ends_the_longest_parked_run_when_no_slot_is_free() {
    let gateway = Gateway::start(
        script(json!([
            // The fresh run made from the evicted conversation's history matches this first.
            {"when": "The conversation continues after the tool results", "steps": [{"text": "fresh"}]},
            {"when": "Find my invoices", "steps": two_tool_steps()},
            {"when": "Say hello", "steps": [{"text": "Hello."}]},
        ])),
        &["--max-runs", "1"],
        None,
    );
    let first = vec![user("Find my invoices")];
    let s = read_sse(
        &gateway.chat(None, &json!({"model": "haiku", "stream": true, "messages": first, "tools": tools()})).body,
    );
    assert_eq!(s.calls.len(), 2);
    let parked_pid = gateway.wait_records(1)[0]["pid"].as_u64().unwrap() as u32;
    // The user pressed Stop on the phone: no results come; the next question still gets through.
    let resp = gateway.chat(None, &json!({"model": "haiku", "messages": [user("Say hello")]}));
    assert_eq!(resp.status, 200, "{}", resp.body);
    assert_eq!(resp.json()["choices"][0]["message"]["content"], "Hello.");
    assert!(wait_gone(parked_pid, Duration::from_secs(10)));
    assert!(gateway.log().contains("run ended: it waited for tool results and a new request needed its slot"));
    // Results for the evicted run start a fresh run with the history.
    let late = gateway.chat(None, &follow_up(&first, &s.calls, &[(0, "a"), (1, "b")], true));
    assert_eq!(late.status, 200);
    assert_eq!(gateway.wait_records(3).len(), 3);
    gateway.assert_no_cli_left();
}

#[test]
fn a_whole_request_whose_client_goes_away_ends_the_run() {
    let steps = json!([{"text": "first words"}, {"hang_ms": 30000}, {"text": "never"}]);
    let gateway = Gateway::start(script(json!([{"when": "hang", "steps": steps}])), &[], None);
    let body = json!({"model": "haiku", "messages": [user("hang")]}).to_string();
    let stream = send(gateway.addr, "POST", "/v1/chat/completions", None, Some(&body), false);
    let records = gateway.wait_records(1);
    let pid = records[0]["pid"].as_u64().unwrap() as u32;
    std::thread::sleep(Duration::from_millis(300));
    assert!(pid_alive(pid));
    drop(stream);
    assert!(wait_gone(pid, Duration::from_secs(10)), "the CLI outlived its client");
    assert!(gateway.log().contains("run ended: the client went away"));
}

#[test]
fn a_config_file_and_a_key_file_with_two_keys() {
    let dir = unique_dir();
    let second = "second-key-0123456789abcdef0123456789abcdef";
    let key_file = dir.join("keys");
    std::fs::write(&key_file, format!("# phone\n{KEY}\n# laptop\n{second}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let config = dir.join("gateway.conf");
    std::fs::write(&config, format!("# test\nmodel = cfg-model\nkey-file = {}\nmax-runs = 3\n", key_file.display()))
        .unwrap();
    let gateway = Gateway::start(plain_script(), &["--config", config.to_str().unwrap()], None);
    for key in [KEY, second] {
        let resp = gateway.request("GET", "/v1/models", Some(key), None);
        assert_eq!(resp.status, 200);
        assert!(resp.body.contains("cfg-model"));
    }
    assert_eq!(gateway.request("GET", "/v1/models", Some("third-key-0123456789abcdef0123456789"), None).status, 401);
    assert!(gateway.log().contains("2 keys"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn systemd_unit_prints_a_user_unit() {
    let claude = std::path::absolute(env!("CARGO_BIN_EXE_fake-claude")).unwrap();
    let out = program()
        .args(["systemd-unit", "--port", "18090", "--claude", claude.to_str().unwrap()])
        .env_remove("MODEL_GATEWAY_KEY")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    let exec = text.lines().find(|l| l.starts_with("ExecStart=")).unwrap();
    assert!(exec.contains("--port 18090 --claude"), "{exec}");
    assert!(text.contains("KillMode=control-group") && text.contains("WantedBy=default.target"));
    let out = program()
        .args(["systemd-unit", "--host", "10.8.0.1", "--claude", claude.to_str().unwrap()])
        .env("MODEL_GATEWAY_KEY", KEY)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains(KEY));
}

#[test]
fn a_large_client_max_tokens_is_not_enforced_and_the_turn_gets_the_gateways_budget() {
    let steps = json!([{"text": "one, "}, {"max_tokens": true}]);
    let gateway = Gateway::start(script(json!([{"when": "Count", "steps": steps}])), &[], None);
    // 32000 (what the client sends) is "as much as you need": the cut turn is not the end, and what
    // the CLI does next (here: resume, then fail) reaches the client.
    let s = read_sse(
        &gateway
            .chat(None, &json!({"model": "haiku", "stream": true, "max_tokens": 32000, "messages": [user("Count")]}))
            .body,
    );
    assert!(s.text.contains("AFTER-LIMIT"), "{}", s.text);
    assert_ne!(s.finish.as_deref(), Some("length"));
    assert_eq!(s.error.as_deref(), Some("the Claude CLI reported an error"));
    // A small one still ends the answer at the first cut turn (the CLI's turn still gets the
    // gateway's budget).
    let small = gateway.chat(None, &json!({"model": "haiku", "max_tokens": 31999, "messages": [user("Count")]}));
    assert_eq!(small.json()["choices"][0]["finish_reason"], "length");
    assert_eq!(small.json()["choices"][0]["message"]["content"], "one, ");
    // No limit at all: the gateway's budget.
    let none = gateway.chat(None, &json!({"model": "haiku", "messages": [user("Count")]}));
    assert_eq!(none.status, 502);
    let records = gateway.wait_records(3);
    let mut seen: Vec<&str> = records.iter().map(|r| r["max_output_tokens"].as_str().unwrap()).collect();
    seen.sort();
    assert_eq!(seen, ["128000", "128000", "128000"]);
    gateway.assert_no_cli_left();
}

#[test]
fn the_output_token_flags_move_the_budget_and_the_threshold() {
    let steps = json!([{"text": "one, "}, {"max_tokens": true}]);
    let gateway = Gateway::start(
        script(json!([{"when": "Count", "steps": steps}])),
        &["--output-tokens", "5000", "--ignore-max-tokens-from", "100"],
        None,
    );
    let cut = gateway.chat(None, &json!({"model": "haiku", "max_tokens": 99, "messages": [user("Count")]}));
    assert_eq!(cut.json()["choices"][0]["finish_reason"], "length");
    let not_cut = gateway.chat(None, &json!({"model": "haiku", "max_tokens": 100, "messages": [user("Count")]}));
    assert_eq!(not_cut.status, 502, "not enforced: the fake's resumed turn fails");
    let records = gateway.wait_records(2);
    let mut seen: Vec<&str> = records.iter().map(|r| r["max_output_tokens"].as_str().unwrap()).collect();
    seen.sort();
    assert_eq!(seen, ["5000", "5000"]);
    gateway.assert_no_cli_left();
}

fn responses(gateway: &Gateway, key: Option<&str>, body: &Value) -> Resp {
    gateway.request("POST", "/v1/responses", key, Some(&body.to_string()))
}

/// The events of a Responses stream, in order, as (event name, data).
fn read_events(body: &str) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    let mut name = String::new();
    for line in body.lines() {
        if let Some(n) = line.strip_prefix("event: ") {
            name = n.to_string();
        } else if let Some(d) = line.strip_prefix("data: ") {
            let v: Value = serde_json::from_str(d).unwrap();
            assert_eq!(v["type"], name.as_str(), "the data names its event");
            out.push((name.clone(), v));
        }
    }
    out
}

fn response_tools() -> Value {
    json!([
        {"type": "function", "name": "search_mail", "description": "Search the mailbox.",
         "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}},
        {"type": "function", "name": "list_folders", "parameters": {"type": "object", "properties": {}}}
    ])
}

#[test]
fn the_responses_api_streams_calls_and_continues_the_run() {
    let gateway = tool_gateway(&[]);
    let first = json!([{"role": "user", "content": [{"type": "input_text", "text": "Find my invoices"},
        {"type": "input_image", "image_url": format!("data:image/png;base64,{PNG}")}]}]);
    let body = json!({"model": "haiku", "stream": true, "instructions": "Be brief.", "input": first,
        "tools": response_tools(), "store": true, "temperature": 0.2});
    let resp = responses(&gateway, None, &body);
    assert_eq!(resp.status, 200);
    assert!(resp.head.to_ascii_lowercase().contains("text/event-stream"));
    let events = read_events(&resp.body);
    let names: Vec<&str> = events.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(&names[..2], ["response.created", "response.in_progress"]);
    assert_eq!(*names.last().unwrap(), "response.completed");
    assert!(!resp.body.contains("[DONE]"));
    let seqs: Vec<u64> = events.iter().map(|(_, v)| v["sequence_number"].as_u64().unwrap()).collect();
    assert_eq!(seqs, (0..events.len() as u64).collect::<Vec<_>>());
    let text: String = events
        .iter()
        .filter(|(n, _)| n == "response.output_text.delta")
        .map(|(_, v)| v["delta"].as_str().unwrap())
        .collect();
    assert_eq!(text, "Let me look. ");
    let done = &events.last().unwrap().1["response"];
    assert_eq!(done["status"], "completed");
    assert_eq!(done["object"], "response");
    assert_eq!(done["store"], false);
    assert_eq!(done["instructions"], "Be brief.");
    let output = done["output"].as_array().unwrap();
    assert_eq!(output[0]["type"], "message");
    assert_eq!(output[0]["content"][0]["text"], "Let me look. ");
    let calls: Vec<&Value> = output.iter().filter(|o| o["type"] == "function_call").collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["name"], "search_mail");
    assert_eq!(
        serde_json::from_str::<Value>(calls[0]["arguments"].as_str().unwrap()).unwrap(),
        json!({"query": "invoice"})
    );
    assert!(calls[0]["call_id"].as_str().unwrap().starts_with("call_"));
    // Ids as the Responses API writes them: `resp_` and 48 hex digits, and items that begin alike.
    let (id, item) = (done["id"].as_str().unwrap(), calls[0]["id"].as_str().unwrap());
    assert!(id.starts_with("resp_") && id.len() == 53 && id[5..].chars().all(|c| c.is_ascii_hexdigit()), "{id}");
    assert!(item.starts_with("fc_") && item.len() == 51 && item[3..43] == id[5..45], "{item}");
    assert!(output[0]["id"].as_str().unwrap().starts_with("msg_"));
    assert!(done["usage"]["total_tokens"].as_u64().is_some());
    let record = &gateway.wait_records(1)[0];
    assert_eq!(record["stdin_json"][0]["message"]["content"][1]["type"], "image");
    assert!(record["system"].as_str().unwrap().starts_with("Be brief."));

    // The follow-up as the OpenAI SDKs send it: the output items back, then the call outputs.
    let mut input = first.as_array().unwrap().clone();
    input.extend(output.iter().cloned());
    input.push(json!({"type": "function_call_output", "call_id": calls[1]["call_id"], "output": "Inbox"}));
    input.push(json!({"type": "function_call_output", "call_id": calls[0]["call_id"], "output": "2 invoices"}));
    let body = json!({"model": "haiku", "input": input, "tools": response_tools()});
    let whole = responses(&gateway, None, &body);
    assert_eq!(whole.status, 200);
    let v = whole.json();
    assert_eq!(v["status"], "completed");
    assert_eq!(v["output"][0]["content"][0]["text"], "search_mail=2 invoices;list_folders=Inbox;");
    assert_eq!(gateway.records().len(), 1, "the same run was continued");
    gateway.assert_no_cli_left();
}

// ---- Claude safety stops: the same extension on every modern route -------------------------

#[test]
fn chat_reports_claude_safety_stops() {
    check_claude_safety_stops("chat/completions");
}

#[test]
fn responses_reports_claude_safety_stops() {
    check_claude_safety_stops("responses");
}

#[test]
fn messages_reports_claude_safety_stops() {
    check_claude_safety_stops("messages");
}

fn check_claude_safety_stops(route: &str) {
    const KEY: &str = "gateway_safety_stops";
    const OPUS: &str = "claude-opus-5-6";
    const SONNET: &str = "claude-sonnet-5-6";
    let notice = |subtype: &str, id: &str, model: &str, next: Value, category: Value| {
        json!({"type":"system","subtype":subtype,"request_id":id,"original_model":model,
            "fallback_model":next,"api_refusal_category":category,"content":"DO NOT ECHO NOTICE PROSE",
            "api_refusal_explanation":"DO NOT ECHO EXPLANATION","retracted_message_uuids":["internal-id"]})
    };
    let fallback = notice("model_refusal_fallback", "req_a", OPUS, json!(SONNET), json!("cyber"));
    let terminal = notice("model_refusal_no_fallback", "req_a", OPUS, Value::Null, json!("future_category"));
    let unsafe_notice =
        notice("model_refusal_fallback", "req_a", "bad\nmodel", json!("x".repeat(97)), json!("bad category"));
    let scenario = |name: &str, continued_on: Option<&str>, stopped_tools: bool, notices: Vec<Value>| {
        let mut steps =
            vec![json!({"text":"First"}), json!({"refuse":{"request_id":"req_a","stopped_tools":stopped_tools}})];
        if let Some(model) = continued_on {
            steps.extend([json!({"message_start":model}), json!({"text":"Second"})]);
        }
        json!({"when":name,"steps":steps,"safety_notices":notices})
    };
    let old_cli = json!({"when":"old cli","steps":[
        {"text":"First"}, {"refuse":{}}, {"message_start":OPUS}, {"text":"Second"}
    ]});
    let two = json!({"when":"double stop","steps":[
        {"text":"First"}, {"refuse":{"request_id":"req_a"}}, {"message_start":SONNET},
        {"text":"Second"}, {"refuse":{"request_id":"req_b","category":"bio"}}, {"message_start":SONNET},
        {"text":"Third"}
    ],"safety_notices":[
        notice("model_refusal_fallback","req_b",SONNET,json!(SONNET),json!("other_category")),
        fallback
    ]});
    let gateway = Gateway::start(
        script(json!([
            old_cli,
            scenario("late fallback", Some(""), false, vec![fallback.clone()]),
            scenario("terminal stop", None, false, vec![terminal]),
            scenario("fallback never starts", None, false, vec![fallback]),
            scenario("cancel tools", Some(OPUS), true, vec![]),
            scenario("unsafe metadata", Some(OPUS), false, vec![unsafe_notice]),
            two,
            {"when":"plain control","steps":[{"text":"First\n\nSecond"}]}
        ])),
        &["--run-timeout", "15"],
        None,
    );
    let stop = |id: u64, model: &str, continued: bool| json!({"id":id,"reason":"anthropic_safety","model":model,"continued":continued});
    let first = stop(1, OPUS, true);
    let mut first_on_sonnet = first.clone();
    first_on_sonnet["continued_model"] = json!(SONNET);
    let mut enriched = first_on_sonnet.clone();
    enriched["category"] = json!("cyber");
    let mut ended = stop(1, OPUS, false);
    ended["category"] = json!("future_category");
    let mut second = stop(2, SONNET, true);
    second["category"] = json!("bio");
    let mut second_enriched = second.clone();
    second_enriched["category"] = json!("other_category");

    let mut no_retry = stop(1, OPUS, false);
    no_retry["category"] = json!("cyber");
    let mut seen_runs = std::collections::HashSet::new();
    let mut check_stops = |mut found: Vec<Value>, expected: &[Value]| {
        let mut run = None;
        for notice in &mut found {
            let id = notice.as_object_mut().unwrap().remove("run").unwrap();
            let id = id.as_str().unwrap();
            assert_eq!(id.len(), 34);
            assert!(id.starts_with("r_") && id[2..].bytes().all(|c| c.is_ascii_hexdigit()));
            assert_eq!(run.get_or_insert(id.to_owned()).as_str(), id);
        }
        if let Some(id) = run {
            assert!(seen_runs.insert(id), "independent requests must have fresh run ids");
        }
        assert_eq!(found, expected);
    };
    let mut total_stops = 0;
    for (name, text, updates, final_stops) in [
        ("old cli", "First\n\nSecond", vec![first.clone()], vec![first.clone()]),
        ("late fallback", "First\n\nSecond", vec![first.clone(), enriched.clone()], vec![enriched.clone()]),
        ("terminal stop", "First", vec![ended.clone()], vec![ended]),
        ("fallback never starts", "First", vec![no_retry.clone()], vec![no_retry]),
        ("cancel tools", "First\n\nSecond", vec![first.clone()], vec![first.clone()]),
        ("unsafe metadata", "First\n\nSecond", vec![first.clone()], vec![first]),
        (
            "double stop",
            "First\n\nSecond\n\nThird",
            vec![first_on_sonnet, second, enriched.clone(), second_enriched.clone()],
            vec![enriched, second_enriched],
        ),
        ("plain control", "First\n\nSecond", vec![], vec![]),
    ] {
        for stream in [false, true] {
            let mut body = match route {
                "chat/completions" => json!({"messages":[user(name)],"tools":tools()}),
                "responses" => json!({"input":name,"tools":response_tools()}),
                "messages" => json!({"messages":[user(name)],"max_tokens":1024,"tools":anthropic_tools()}),
                _ => unreachable!(),
            };
            body["model"] = json!("haiku");
            body["stream"] = json!(stream);
            let resp = if route == "messages" {
                messages_request(&gateway, &body)
            } else {
                gateway.request("POST", &format!("/v1/{route}"), None, Some(&body.to_string()))
            };
            assert_eq!(resp.status, 200, "{route} {name} {stream}: {}", resp.body);
            assert!(!resp.body.contains("DO NOT ECHO") && !resp.body.contains("internal-id"));
            for tool_field in ["tool_calls", "tool_use", "function_call"] {
                assert!(!resp.body.contains(&format!("\"{tool_field}\"")), "{route} {name}: a stopped tool escaped");
            }
            let refused = matches!(name, "terminal stop" | "fallback never starts");
            let openai_finish = if refused { "content_filter" } else { "stop" };
            let messages_finish = if refused { "refusal" } else { "end_turn" };
            let responses_status = if refused { "incomplete" } else { "completed" };
            if stream {
                let frames: Vec<Value> = resp
                    .body
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .filter(|line| *line != "[DONE]")
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                let mut found = Vec::new();
                for frame in &frames {
                    if let Some(items) = frame[KEY].as_array() {
                        found.extend(items.iter().cloned());
                    }
                }
                check_stops(found, &updates);
                let joined: String = frames
                    .iter()
                    .filter_map(|v| match route {
                        "chat/completions" => v["choices"][0]["delta"]["content"].as_str(),
                        "responses" if v["type"] == "response.output_text.delta" => v["delta"].as_str(),
                        "messages" => v["delta"]["text"].as_str(),
                        _ => None,
                    })
                    .collect();
                assert_eq!(joined, text, "{route} {name}");
                match route {
                    "chat/completions" => {
                        assert_eq!(frames.last().unwrap()["choices"][0]["finish_reason"], openai_finish);
                        assert!(resp.body.ends_with("data: [DONE]\n\n"));
                    }
                    "responses" => {
                        let last = frames.last().unwrap();
                        assert_eq!(last["type"], format!("response.{responses_status}"));
                        assert_eq!(last["response"]["status"], responses_status);
                        if refused {
                            assert_eq!(last["response"]["incomplete_details"]["reason"], openai_finish);
                        }
                        for (i, frame) in frames.iter().enumerate() {
                            assert_eq!(frame["sequence_number"], i);
                        }
                    }
                    "messages" => {
                        assert_eq!(frames[0]["type"], "message_start");
                        let delta = frames.iter().find(|v| v["type"] == "message_delta").unwrap();
                        assert_eq!(delta["delta"]["stop_reason"], messages_finish);
                        assert_eq!(frames.last().unwrap()["type"], "message_stop");
                    }
                    _ => unreachable!(),
                }
            } else {
                let v = resp.json();
                if final_stops.is_empty() {
                    assert!(v.get(KEY).is_none());
                } else {
                    check_stops(v[KEY].as_array().unwrap().clone(), &final_stops);
                }
                match route {
                    "chat/completions" => {
                        assert_eq!(v["choices"][0]["message"]["content"], text);
                        assert_eq!(v["choices"][0]["finish_reason"], openai_finish);
                    }
                    "responses" => {
                        assert_eq!(v["output"][0]["content"][0]["text"], text);
                        assert_eq!(v["status"], responses_status);
                        if refused {
                            assert_eq!(v["incomplete_details"]["reason"], openai_finish);
                        }
                    }
                    "messages" => {
                        assert_eq!(v["content"][0]["text"], text);
                        assert_eq!(v["stop_reason"], messages_finish);
                    }
                    _ => unreachable!(),
                }
            }
            total_stops += final_stops.len();
        }
    }
    let records = gateway.records();
    let canceled: Vec<_> = records.iter().filter_map(|r| r["stopped_calls"].as_array()).collect();
    assert_eq!(canceled.len(), 2);
    for calls in canceled {
        assert_eq!(calls.len(), 2);
        for reply in calls {
            assert_eq!(reply["isError"], true);
            assert!(reply["content"][0]["text"].as_str().unwrap().contains("stopped by a safety classifier"));
        }
    }
    let log = gateway.log();
    assert_eq!(log.matches("Anthropic safety check stopped a reply:").count(), total_stops);
    assert!(log.contains("category=bio model=claude-sonnet-5-6"));
    assert!(!log.contains("category=other_category"));
    assert!(!log.contains("DO NOT ECHO") && !log.contains("bad category"));
}

#[test]
fn a_refusal_before_visible_output_does_not_hide_the_retryable_429() {
    let at = model_gateway::keys::now() + 3600;
    let g = Gateway::start(
        script(json!([{"when":"retry ran out","steps":[
            {"refuse":{"category":"bio"}},
            {"message_start":"claude-sonnet-5-6"},
            {"no_answer":"rate_limit","says":"private fake detail","resets_at":at}
        ]}])),
        &[],
        None,
    );
    for stream in [false, true] {
        let messages = json!([user("retry ran out")]);
        for reply in [
            g.chat(None, &json!({"model":"haiku","messages":messages,"stream":stream})),
            responses(&g, None, &json!({"model":"haiku","input":"retry ran out","stream":stream})),
            messages_request(&g, &json!({"model":"haiku","messages":messages,"max_tokens":64,"stream":stream})),
        ] {
            assert_eq!(reply.status, 429, "{}", reply.body);
            assert!(reply.header("retry-after").unwrap().parse::<u64>().unwrap() >= 3590);
            assert!(!reply.body.contains("private fake detail"));
            let error = reply.json();
            let stop = &error["gateway_safety_stops"][0];
            assert_eq!(stop["continued"], true);
            assert_eq!(stop["category"], "bio");
            assert_eq!(stop["continued_model"], "claude-sonnet-5-6");
        }
    }
}

#[test]
fn a_refusal_is_reported_even_when_the_cli_exits_or_times_out() {
    let g = Gateway::start(
        script(json!([
            {"when":"exit after stop","steps":[{"text":"Partial"},{"refuse":{"category":"bio"}},{"exit":1}]},
            {"when":"wait after stop","steps":[{"text":"Partial"},{"refuse":{"category":"bio"}},{"hang_ms":10000}]}
        ])),
        &["--run-timeout", "2"],
        None,
    );
    for (prompt, message) in
        [("exit after stop", "the Claude CLI ended without an answer"), ("wait after stop", "the run took too long")]
    {
        for stream in [false, true] {
            let res = g.chat(None, &json!({"model":"haiku","messages":[user(prompt)],"stream":stream}));
            let error = if stream {
                assert_eq!(res.status, 200, "{}", res.body);
                res.body
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .filter_map(|data| serde_json::from_str::<Value>(data).ok())
                    .find(|v| v["error"].is_object())
                    .unwrap()
            } else {
                assert!(res.status >= 400, "{}", res.body);
                res.json()
            };
            assert_eq!(error["error"]["message"], message);
            let stop = &error["gateway_safety_stops"][0];
            assert_eq!(stop["continued"], false);
            assert_eq!(stop["category"], "bio");
            assert!(stop["continued_model"].is_null());
        }
    }
}

/// What Codex sends with every request: function tools, a `namespace` of function tools and the
/// service's own `web_search`. The namespace's tools are offered under the namespace's name and
/// a call of one goes back with namespace and name apart; the hosted tool is not offered.
#[test]
fn the_responses_api_takes_namespaces_and_leaves_hosted_tools_out() {
    let steps = json!([{"tools": [{"name": "agents__spawn", "input": {"task": "tidy"}}]}, {"echo": true}]);
    let gateway = Gateway::start(script(json!([{"when": "Start one", "steps": steps}])), &[], None);
    let run = json!({"type": "function", "name": "run", "description": "Runs a command.", "strict": false,
        "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}}});
    let spawn = json!({"type": "function", "name": "spawn", "description": "Starts an agent.", "strict": false,
        "parameters": {"type": "object", "properties": {"task": {"type": "string"}}}});
    let space = json!({"type": "namespace", "name": "agents", "description": "Sub-agents.", "tools": [spawn]});
    let tools = json!([run, space, {"type": "web_search", "external_web_access": false}]);
    let first = json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Start one"}]}]);
    let body = json!({"model": "haiku", "input": first, "tools": tools, "tool_choice": "auto",
        "reasoning": {"summary": "auto"}, "include": ["reasoning.encrypted_content"], "prompt_cache_key": "k",
        "client_metadata": {"thread_id": "t"}});
    let resp = responses(&gateway, None, &body);
    assert_eq!(resp.status, 200, "{}", resp.body);
    let v = resp.json();
    let call = v["output"][0].clone();
    assert_eq!(call["type"], "function_call");
    assert_eq!((&call["namespace"], &call["name"]), (&json!("agents"), &json!("spawn")));
    assert_eq!(serde_json::from_str::<Value>(call["arguments"].as_str().unwrap()).unwrap(), json!({"task": "tidy"}));
    // The response repeats the tools the model was offered, the namespace as it came.
    assert_eq!(v["tools"], json!([run, space]));
    assert_eq!(gateway.wait_records(1)[0]["tools"], json!(["run", "agents__spawn"]));
    // The follow-up as Codex sends it: the call item back as it was, then its output.
    let mut input = first.as_array().unwrap().clone();
    input.push(call.clone());
    input.push(json!({"type": "function_call_output", "call_id": call["call_id"], "output": "started"}));
    let whole = responses(&gateway, None, &json!({"model": "haiku", "input": input, "tools": tools}));
    assert_eq!(whole.json()["output"][0]["content"][0]["text"], "agents__spawn=started;", "{}", whole.body);
    assert_eq!(gateway.records().len(), 1, "the same run was continued");
    // A namespace may hold only function tools, and two tools may not come to the same name.
    let custom = json!([{"type": "namespace", "name": "agents", "tools": [{"type": "custom", "name": "x"}]}]);
    assert_eq!(responses(&gateway, None, &json!({"input": "hi", "tools": custom})).status, 400);
    let twice = json!([{"type": "function", "name": "agents__spawn"}, space]);
    let refused = responses(&gateway, None, &json!({"input": "hi", "tools": twice}));
    assert_eq!(refused.json()["error"]["message"], "two tools have the same name");
    gateway.assert_no_cli_left();
}

#[test]
fn the_responses_api_refuses_state_and_limits_tokens() {
    let gateway = Gateway::start(
        script(json!([{"when": "Count", "steps": [{"text": "one, "}, {"max_tokens": true}]}])),
        &[],
        Some(KEY),
    );
    let refused =
        responses(&gateway, Some(KEY), &json!({"model": "haiku", "input": "hi", "previous_response_id": "resp_1"}));
    assert_eq!(refused.status, 400);
    assert_eq!(refused.json()["error"]["param"], "previous_response_id");
    assert_eq!(
        refused.json()["error"]["message"],
        "the gateway keeps no stored responses, conversations or prompts; send the whole conversation in input"
    );
    let unknown = responses(&gateway, Some(KEY), &json!({"input": "hi", "tools": [{"type": "teleport"}]}));
    assert_eq!(
        unknown.json()["error"]["message"],
        "only the client's own tools are supported (no hosted or server tools)"
    );
    assert_eq!(responses(&gateway, None, &json!({"input": "hi"})).status, 401);
    let cut = responses(&gateway, Some(KEY), &json!({"model": "haiku", "input": "Count", "max_output_tokens": 8}));
    let v = cut.json();
    assert_eq!(v["status"], "incomplete");
    assert_eq!(v["incomplete_details"]["reason"], "max_output_tokens");
    assert_eq!(v["output"][0]["content"][0]["text"], "one, ");
    let streamed = responses(
        &gateway,
        Some(KEY),
        &json!({"model": "haiku", "input": "Count", "max_output_tokens": 8, "stream": true}),
    );
    assert_eq!(read_events(&streamed.body).last().unwrap().0, "response.incomplete");
    assert!(gateway.wait_records(2).iter().all(|r| r["max_output_tokens"] == "128000"));
    gateway.assert_no_cli_left();
}

#[test]
fn legacy_completions_stream_and_whole() {
    let gateway = Gateway::start(
        script(
            json!([{"when": "fn main", "steps": [{"text": "    println!(1);\n}\n\nfn other"}, {"hang_ms": 20000}]}]),
        ),
        &[],
        None,
    );
    let body = json!({"model": "haiku", "prompt": "fn main() {\n", "max_tokens": 100, "stop": ["\n\n"]});
    let v = gateway.request("POST", "/v1/completions", None, Some(&body.to_string())).json();
    assert_eq!(v["object"], "text_completion");
    assert_eq!(v["choices"][0]["text"], "    println!(1);\n}");
    assert_eq!(v["choices"][0]["finish_reason"], "stop");
    assert_eq!(v["choices"][0]["logprobs"], Value::Null);
    let body = json!({"model": "haiku", "prompt": ["fn main() {\n"], "stream": true, "stop": "\n\n",
        "stream_options": {"include_usage": true}});
    let resp = gateway.request("POST", "/v1/completions", None, Some(&body.to_string()));
    let chunks: Vec<Value> = resp
        .body
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|d| *d != "[DONE]")
        .map(|d| serde_json::from_str(d).unwrap())
        .collect();
    assert!(resp.body.contains("data: [DONE]"));
    let text: String = chunks.iter().filter_map(|c| c["choices"][0]["text"].as_str()).collect();
    assert_eq!(text, "    println!(1);\n}");
    assert!(chunks.iter().all(|c| c["object"] == "text_completion"));
    assert!(chunks.iter().any(|c| c["choices"][0]["finish_reason"] == "stop"));
    assert!(chunks.last().unwrap()["usage"].is_object());
    let records = gateway.wait_records(2);
    assert!(records.iter().all(|r| r["prompt"] == "fn main() {\n"));
    assert!(records[0]["system"].as_str().unwrap().starts_with("Continue the text the user gives"));
    let two = gateway.request("POST", "/v1/completions", None, Some(r#"{"prompt": ["a", "b"]}"#));
    assert_eq!((two.status, two.json()["error"]["param"].as_str()), (400, Some("prompt")));
    gateway.assert_no_cli_left();
}

#[test]
fn health_checks_and_routes_without_the_v1_prefix() {
    let gateway = Gateway::start(plain_script(), &[], Some(KEY));
    let healthz = gateway.request("GET", "/healthz", None, None);
    assert_eq!((healthz.status, healthz.body.as_str()), (200, "ok"));
    assert_eq!(gateway.request("GET", "/health", None, None).status, 204);
    assert_eq!(gateway.request("POST", "/healthz", None, Some("{}")).status, 405);
    assert_eq!(gateway.request("GET", "/models", None, None).status, 401);
    let models = gateway.request("GET", "/models", Some(KEY), None);
    assert_eq!(models.json()["object"], "list");
    let chat = gateway.request(
        "POST",
        "/chat/completions",
        Some(KEY),
        Some(&json!({"model": "haiku", "messages": [user("Say hello")]}).to_string()),
    );
    assert_eq!(chat.json()["choices"][0]["message"]["content"], "Hello from the fake CLI.");
    assert_eq!(gateway.request("GET", "/v1/responses", Some(KEY), None).status, 405);
}

fn preflight(gateway: &Gateway, path: &str, origin: &str) -> Resp {
    let headers = format!(
        "Origin: {origin}\r\nAccess-Control-Request-Method: POST\r\n\
         Access-Control-Request-Headers: authorization, content-type, x-stainless-os\r\n"
    );
    request_with(gateway.addr, "OPTIONS", path, &headers, None)
}

#[test]
fn cors_is_off_unless_an_origin_is_listed_and_never_reflects_another() {
    let off = Gateway::start(plain_script(), &[], Some(KEY));
    let resp = preflight(&off, "/v1/chat/completions", "https://chat.example.org");
    assert_eq!(resp.status, 401, "no CORS: a preflight is an ordinary request");
    assert!(!resp.head.to_ascii_lowercase().contains("access-control"));

    let on = Gateway::start(plain_script(), &["--cors-origin", "https://chat.example.org"], Some(KEY));
    let resp = preflight(&on, "/v1/chat/completions", "https://chat.example.org");
    assert_eq!(resp.status, 204);
    let head = resp.head.to_ascii_lowercase();
    assert!(head.contains("access-control-allow-origin: https://chat.example.org"), "{head}");
    assert!(head.contains("access-control-allow-methods: post, options"), "{head}");
    assert!(head.contains("access-control-allow-headers: authorization, content-type, x-stainless-os"), "{head}");
    assert!(head.contains("vary: origin"));
    assert!(!head.contains("access-control-allow-credentials"));
    let other = preflight(&on, "/v1/chat/completions", "https://evil.example.com");
    assert_eq!(other.status, 401);
    assert!(!other.head.to_ascii_lowercase().contains("access-control-allow-origin"));
    // A real request still needs the key; the header lets the page read the answer either way.
    let headers = "Origin: https://chat.example.org\r\n";
    let refused = request_with(on.addr, "GET", "/v1/models", headers, None);
    assert_eq!(refused.status, 401);
    assert!(refused.head.to_ascii_lowercase().contains("access-control-allow-origin: https://chat.example.org"));
    let ok = request_with(on.addr, "GET", "/v1/models", &format!("{headers}Authorization: Bearer {KEY}\r\n"), None);
    assert_eq!(ok.status, 200);
    assert!(ok.head.to_ascii_lowercase().contains("access-control-allow-origin: https://chat.example.org"));

    let any = Gateway::start(plain_script(), &["--cors-origin", "*"], Some(KEY));
    let resp = preflight(&any, "/v1/responses", "https://anything.example");
    assert_eq!(resp.status, 204);
    assert!(resp.head.to_ascii_lowercase().contains("access-control-allow-origin: *"));
    assert!(on.records().is_empty() && any.records().is_empty());
}

fn header<'a>(resp: &'a Resp, name: &str) -> Option<&'a str> {
    resp.head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

fn anthropic_headers(key: Option<&str>) -> String {
    let mut h =
        String::from("anthropic-version: 2023-06-01\r\nanthropic-beta: some-future-beta-2099-01-01,another\r\n");
    if let Some(k) = key {
        h.push_str(&format!("x-api-key: {k}\r\n"));
    }
    h
}

#[test]
fn anthropic_answers_carry_a_request_id_and_errors_name_it() {
    let gateway = Gateway::start(plain_script(), &[], Some(KEY));
    let body = json!({"model": "haiku", "max_tokens": 1024, "messages": [{"role": "user", "content": "Say hello"}],
        "system": [{"type": "text", "text": "Be brief.", "cache_control": {"type": "ephemeral"}}],
        "metadata": {"user_id": "u-1"}, "temperature": 0.5, "top_k": 3,
        "thinking": {"type": "enabled", "budget_tokens": 1024}});
    let ok = request_with(
        gateway.addr,
        "POST",
        "/v1/messages?beta=true",
        &anthropic_headers(Some(KEY)),
        Some(&body.to_string()),
    );
    assert_eq!(ok.status, 200);
    let id = header(&ok, "request-id").expect("request-id").to_string();
    assert!(id.starts_with("req_01") && id.len() == 28, "{id}");
    assert_eq!(ok.json()["content"][0]["text"], "Hello from the fake CLI.");
    let record = &gateway.wait_records(1)[0];
    assert!(record["system"].as_str().unwrap().starts_with("Be brief."));

    let streamed = json!({"model": "haiku", "max_tokens": 1024, "stream": true,
        "messages": [{"role": "user", "content": "Say hello"}]});
    let s =
        request_with(gateway.addr, "POST", "/v1/messages", &anthropic_headers(Some(KEY)), Some(&streamed.to_string()));
    assert!(header(&s, "request-id").is_some_and(|other| other != id));

    for (resp, status, kind) in [
        (
            request_with(gateway.addr, "POST", "/v1/messages", &anthropic_headers(None), Some(&body.to_string())),
            401,
            "authentication_error",
        ),
        (
            request_with(gateway.addr, "POST", "/v1/messages", &anthropic_headers(Some(KEY)), Some("{not json")),
            400,
            "invalid_request_error",
        ),
        (
            request_with(
                gateway.addr,
                "POST",
                "/v1/messages",
                &anthropic_headers(Some(KEY)),
                Some(&json!({"model": "claude-unknown", "messages": [user("x")]}).to_string()),
            ),
            404,
            "not_found_error",
        ),
        (
            request_with(gateway.addr, "GET", "/v1/messages", &anthropic_headers(Some(KEY)), None),
            405,
            "invalid_request_error",
        ),
    ] {
        assert_eq!(resp.status, status, "{}", resp.body);
        let v = resp.json();
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["type"], kind);
        assert_eq!(v["request_id"].as_str(), header(&resp, "request-id"), "{}", resp.head);
    }
    // The OpenAI routes keep OpenAI's form and no request-id.
    let openai = gateway.request("POST", "/v1/chat/completions", None, Some("{}"));
    assert!(openai.json()["error"]["code"].is_string());
    assert!(header(&openai, "request-id").is_none());
    gateway.assert_no_cli_left();
}

#[test]
fn count_tokens_gives_a_marked_estimate_and_runs_nothing() {
    let gateway = Gateway::start(plain_script(), &[], Some(KEY));
    let count = |body: &Value, key: Option<&str>| {
        request_with(
            gateway.addr,
            "POST",
            "/v1/messages/count_tokens",
            &anthropic_headers(key),
            Some(&body.to_string()),
        )
    };
    let short = json!({"model": "haiku", "messages": [{"role": "user", "content": "Hello, Claude"}]});
    let resp = count(&short, Some(KEY));
    assert_eq!(resp.status, 200);
    assert_eq!(header(&resp, "model-gateway-token-count"), Some("estimate"));
    assert!(header(&resp, "request-id").is_some());
    let small = resp.json()["input_tokens"].as_u64().unwrap();
    assert!(small > 0 && small < 30, "{small}");
    let mut long = short.clone();
    long["system"] = json!("You are a careful assistant. ".repeat(40));
    long["tools"] = anthropic_tools();
    let big = count(&long, Some(KEY)).json()["input_tokens"].as_u64().unwrap();
    assert!(big > small + 250, "{big}");
    assert_eq!(count(&short, None).status, 401);
    let remote = json!({"model": "haiku", "messages": [{"role": "user", "content": [
        {"type": "image", "source": {"type": "url", "url": "https://example.com/a.png"}}]}]});
    let refused = count(&remote, Some(KEY));
    assert_eq!((refused.status, refused.json()["error"]["type"].as_str()), (400, Some("invalid_request_error")));
    assert!(gateway.records().is_empty(), "count_tokens never starts the CLI");
}

#[test]
fn the_models_list_pages_for_anthropic_clients() {
    let names: Vec<String> = (0..25).map(|i| format!("extra-{i:02}")).collect();
    let mut args: Vec<&str> = Vec::new();
    for n in &names {
        args.extend(["--model", n.as_str()]);
    }
    let gateway = Gateway::start(plain_script(), &args, Some(KEY));
    let get = |path: &str, headers: &str| request_with(gateway.addr, "GET", path, headers, None);
    let anthropic = anthropic_headers(Some(KEY));
    let first = get("/v1/models", &anthropic);
    assert!(header(&first, "request-id").is_some());
    let v = first.json();
    assert_eq!(v["data"].as_array().unwrap().len(), 20, "Anthropic's default page");
    assert_eq!((v["has_more"].as_bool(), v["first_id"].as_str()), (Some(true), Some("default")));
    assert_eq!(v["data"][0]["type"], "model");
    assert!(v["data"][0]["created_at"].is_string() && v["data"][0]["display_name"].is_string());
    let last_id = v["last_id"].as_str().unwrap().to_string();
    let rest = get(&format!("/v1/models?after_id={last_id}&limit=100"), &anthropic).json();
    assert_eq!(rest["data"].as_array().unwrap().len(), 10);
    assert_eq!(rest["has_more"], false);
    let back = get(&format!("/v1/models?before_id={}&limit=2", rest["first_id"].as_str().unwrap()), &anthropic).json();
    assert_eq!(back["last_id"].as_str(), Some(last_id.as_str()));
    let bad = get("/v1/models?limit=0", &anthropic);
    assert_eq!((bad.status, bad.json()["type"].as_str()), (400, Some("error")));
    assert_eq!(get("/v1/models/extra-03", &anthropic).json()["id"], "extra-03");
    let missing = get("/v1/models/claude-nope", &anthropic);
    assert_eq!((missing.status, missing.json()["error"]["type"].as_str()), (404, Some("not_found_error")));

    // An OpenAI client gets every model on one page and OpenAI's error form.
    let bearer = format!("Authorization: Bearer {KEY}\r\n");
    let all = get("/v1/models", &bearer).json();
    assert_eq!(all["data"].as_array().unwrap().len(), 30);
    assert_eq!(all["object"], "list");
    assert_eq!(get("/v1/models?limit=0", &bearer).json()["error"]["param"], "limit");
    assert!(header(&get("/v1/models", &bearer), "request-id").is_none());
}

#[test]
fn a_refusal_and_thinking_from_the_cli_come_out_right() {
    let gateway = Gateway::start(
        script(json!([
            {"when": "Refuse", "steps": [{"text": "I can't help with that."}, {"stop_reason": "refusal"}]},
            {"when": "Think", "steps": [{"thinking": true}, {"text": "391"}]},
        ])),
        &[],
        None,
    );
    let ask = |text: &str, stream: bool| {
        messages(
            gateway.addr,
            None,
            &json!({"model": "haiku", "max_tokens": 1024, "stream": stream,
            "messages": [{"role": "user", "content": text}]}),
        )
    };
    let whole = ask("Refuse", false).json();
    assert_eq!(whole["stop_reason"], "refusal");
    assert_eq!(whole["content"][0]["text"], "I can't help with that.");
    let (s, _) = read_anthropic_sse(&ask("Refuse", true).body);
    assert_eq!(s.finish.as_deref(), Some("refusal"));
    let chat = gateway.chat(None, &json!({"model": "haiku", "messages": [user("Refuse")]}));
    assert_eq!(chat.json()["choices"][0]["finish_reason"], "content_filter");
    let resp =
        gateway.request("POST", "/v1/responses", None, Some(&json!({"model": "haiku", "input": "Refuse"}).to_string()));
    assert_eq!(resp.json()["incomplete_details"]["reason"], "content_filter");

    // The CLI shows thinking with its text left out: the gateway passes no thinking block on.
    let thought = ask("Think", false).json();
    assert_eq!(thought["content"], json!([{"type": "text", "text": "391"}]));
    let streamed = ask("Think", true).body;
    // (The only word of it is the count of its tokens in the usage.)
    let without_count = streamed.replace("\"thinking_tokens\"", "");
    assert!(!without_count.contains("thinking") && !streamed.contains("FAKE-SIGNATURE"), "{streamed}");
    assert_eq!(read_anthropic_sse(&streamed).0.text, "391");
    gateway.assert_no_cli_left();
}

fn thinking_script() -> Value {
    script(json!([
        // First: a new process gets the earlier turns too, and the first match counts.
        {"when": "Afresh", "steps": [{"text": "Fresh."}]},
        {"when": "Think aloud", "steps": [{"thinking": ["PLAN-ONE first ", "look."]}, {"redacted_thinking": true},
            {"text": "Let me look. "}, {"thinking": ["PLAN-TWO ask."]},
            {"tools": [{"name": "search_mail", "input": {"query": "x"}}]},
            {"thinking": ["PLAN-THREE two."]}, {"text": "You have "}, {"thinking": ["PLAN-FOUR count."]},
            {"text": "two."}]},
        {"when": "Break off", "steps": [{"thinking": ["Half a "], "open": true}, {"error": "CLI-INTERNAL-ERROR-TEXT"}]},
        {"when": "Hide it", "steps": [{"thinking": true}, {"text": "391"}]},
    ]))
}

/// A Responses answer, whole or from its stream, whose items have to add up to the last event's.
fn response_of(resp: &Resp, stream: bool) -> Value {
    assert_eq!(resp.status, 200, "{}", resp.body);
    for hidden in ["FAKE-SIGNATURE", "FAKE-ENCRYPTED", "encrypted_content", "signature"] {
        assert!(!resp.body.contains(hidden), "{hidden}: {}", resp.body);
    }
    if !stream {
        return resp.json();
    }
    let events = read_events(&resp.body);
    let named = |name: &str| events.iter().filter(|(n, _)| n == name).map(|(_, v)| v).collect::<Vec<_>>();
    let last = events.last().unwrap().1["response"].clone();
    let output = last["output"].as_array().unwrap();
    let (added, done) = (named("response.output_item.added"), named("response.output_item.done"));
    assert_eq!((added.len(), done.len()), (output.len(), output.len()));
    for (i, item) in output.iter().enumerate() {
        assert_eq!((&added[i]["output_index"], &added[i]["item"]["id"]), (&json!(i), &item["id"]));
        assert_eq!((&done[i]["output_index"], &done[i]["item"]), (&json!(i), item));
        if item["type"] == "reasoning" {
            let own = |v: &&Value| v["item_id"] == item["id"];
            let deltas: String = named("response.reasoning_summary_text.delta")
                .into_iter()
                .filter(own)
                .map(|v| v["delta"].as_str().unwrap())
                .collect();
            assert_eq!(item["summary"], json!([{"type": "summary_text", "text": deltas}]));
            assert_eq!(item["status"], "completed");
        }
    }
    last
}

/// The items of an answer as their type and text (or the tool's name).
fn items_of(response: &Value) -> Vec<(&str, &str)> {
    let output = response["output"].as_array().unwrap();
    output
        .iter()
        .map(|item| {
            let text = match item["type"].as_str().unwrap() {
                "reasoning" => &item["summary"][0]["text"],
                "message" => &item["content"][0]["text"],
                _ => &item["name"],
            };
            (item["type"].as_str().unwrap(), text.as_str().unwrap())
        })
        .collect()
}

#[test]
fn review_responses_replays_the_whole_partly_read_stream() {
    use std::io::{BufRead, BufReader};

    let call = json!({"tools":[{"name":"search_mail","input":{"query":"invoice"}}]});
    let gateway = Gateway::start(
        script(json!([{"when":"Replay the stream","steps":[
            call, {"thinking":["A visible summary."]}, {"text":"Looking again."},
            {"wait_for_release":true}, call, {"text":"Done."}
        ]}])),
        &[],
        Some(KEY),
    );
    let mut body = json!({"model":"haiku","input":[user("Replay the stream")],"tools":response_tools(),
        "reasoning":{"summary":"auto"}});
    let first = responses(&gateway, Some(KEY), &body).json();
    body["input"].as_array_mut().unwrap().extend(first["output"].as_array().unwrap().iter().cloned());
    body["input"].as_array_mut().unwrap().push(json!({"type":"function_call_output",
        "call_id":first["output"][0]["call_id"],"output":"one invoice"}));

    body["stream"] = json!(true);
    let mut partial =
        BufReader::new(send(gateway.addr, "POST", "/v1/responses", Some(KEY), Some(&body.to_string()), true));
    let original_id = loop {
        let mut line = String::new();
        assert_ne!(partial.read_line(&mut line).unwrap(), 0, "{}", gateway.log());
        if let Some(data) = line.strip_prefix("data: ") {
            let event: Value = serde_json::from_str(data).unwrap();
            assert_eq!(event["type"], "response.created");
            break event["response"]["id"].clone();
        }
    };
    loop {
        let mut line = String::new();
        assert_ne!(partial.read_line(&mut line).unwrap(), 0, "{}", gateway.log());
        if line.contains("A visible summary.") {
            break;
        }
    }
    let busy = responses(&gateway, Some(KEY), &body);
    assert_eq!((busy.status, busy.header("retry-after")), (429, Some("5")), "{}", busy.body);
    std::fs::write(gateway.dir.join("release"), "ok").unwrap();
    let admin = model_gateway::admin::Client::new(&gateway.dir.join("state")).unwrap();
    let since = Instant::now();
    loop {
        let status = admin.call(json!({"cmd":"status"})).unwrap();
        if status["runs"].as_array().is_some_and(|runs| runs.iter().any(|r| !r["parked_secs"].is_null())) {
            break;
        }
        assert!(since.elapsed() < Duration::from_secs(15), "{status}: {}", gateway.log());
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(partial); // The second call ID and the end of the response were never read.

    let replay = response_of(&responses(&gateway, Some(KEY), &body), true);
    assert_eq!(replay["id"], original_id);
    assert_eq!(
        items_of(&replay),
        [("reasoning", "A visible summary."), ("message", "Looking again."), ("function_call", "search_mail")]
    );
    body["stream"] = json!(false);
    let whole = responses(&gateway, Some(KEY), &body);
    assert_eq!(whole.status, 200, "{}", whole.body);
    assert_eq!(whole.json(), replay);
    body["input"].as_array_mut().unwrap().extend(replay["output"].as_array().unwrap().iter().cloned());
    body["input"].as_array_mut().unwrap().push(json!({"type":"function_call_output",
        "call_id":replay["output"][2]["call_id"],"output":"another invoice"}));
    let done = responses(&gateway, Some(KEY), &body);
    assert_eq!(done.status, 200, "{}", done.body);
    assert_eq!(items_of(&done.json()), [("message", "Done.")]);
    assert_eq!(gateway.records().len(), 1, "{}", gateway.log());
}

#[test]
fn structured_responses_replay_keeps_the_same_visible_items() {
    let call = json!({"tools":[{"name":"search_mail","input":{"query":"invoice"}}]});
    let gateway = Gateway::start(
        script(json!([{"when":"Structured replay","steps":[
            call, {"text":"```json\n"}, {"thinking":["Before the answer."]},
            {"text":"{\"a\":"}, {"thinking":["After the text began."]}, {"text":"1}\n```"}, call,
            {"text":"Done."}
        ]}])),
        &[],
        Some(KEY),
    );
    let mut body = json!({"model":"haiku","input":[user("Structured replay")],"tools":response_tools(),
        "reasoning":{"summary":"auto"},
        "text":{"format":{"type":"json_schema","name":"answer","schema":{"type":"object"}}}});
    let first = response_of(&responses(&gateway, Some(KEY), &body), false);
    body["input"].as_array_mut().unwrap().push(first["output"][0].clone());
    body["input"].as_array_mut().unwrap().push(json!({"type":"function_call_output",
        "call_id":first["output"][0]["call_id"],"output":"found"}));
    let original = response_of(&responses(&gateway, Some(KEY), &body), false);
    body["stream"] = json!(true);
    let replay = response_of(&responses(&gateway, Some(KEY), &body), true);
    assert_eq!(
        items_of(&replay),
        [("reasoning", "Before the answer."), ("message", "{\"a\":1}"), ("function_call", "search_mail")]
    );
    assert_eq!(original, replay);
    assert_eq!(gateway.records().len(), 1, "{}", gateway.log());
}

#[test]
fn review_hidden_thinking_keeps_early_refusals_at_http_429() {
    let gateway = Gateway::start(
        script(json!([
            {"when":"usage refusal","steps":[{"thinking":["Visible summary."]},{"no_answer":"rate_limit"}]},
            {"when":"capacity refusal","steps":[{"thinking":["Visible summary."]},{"no_answer":"overloaded"}]}
        ])),
        &[],
        None,
    );
    for (prompt, wait) in [("usage refusal", "300"), ("capacity refusal", "5")] {
        let mut body = json!({"model":"haiku","max_tokens":2048,"stream":true,"messages":[user(prompt)]});
        let mut omitted = body.clone();
        omitted["thinking"] = json!({"type":"adaptive","display":"omitted"});
        for request in [&body, &omitted] {
            let answer = messages(gateway.addr, None, request);
            assert_eq!((answer.status, header(&answer, "retry-after")), (429, Some(wait)), "{}", answer.body);
            assert!(!answer.body.contains("Visible summary."));
        }

        body["thinking"] = json!({"type":"adaptive","display":"summarized"});
        let shown = messages(gateway.addr, None, &body);
        let chat = gateway.chat(None, &json!({"model":"haiku","stream":true,"messages":[user(prompt)]}));
        let mut body = json!({"model":"haiku","stream":true,"input":prompt});
        let hidden = responses(&gateway, None, &body);
        assert_eq!((hidden.status, header(&hidden, "retry-after")), (429, Some(wait)), "{}", hidden.body);
        assert!(!hidden.body.contains("Visible summary."));

        body["reasoning"] = json!({"summary":"auto"});
        let responses = responses(&gateway, None, &body);
        for reply in [shown, chat, responses] {
            assert_eq!(reply.status, 200, "{}", reply.body);
            assert!(reply.body.contains("Visible summary.") && reply.body.contains(&format!("\"retry_after\":{wait}")));
        }
    }
}

#[test]
fn review_responses_requires_summary_opt_in() {
    let gateway = Gateway::start(thinking_script(), &[], None);
    for stream in [false, true] {
        let body = json!({"model":"haiku", "input":"Think aloud", "stream":stream, "tools":response_tools()});
        let answer = responses(&gateway, None, &body);
        assert!(!answer.body.contains("PLAN-") && !answer.body.contains("reasoning_summary"), "{}", answer.body);
        let answer = response_of(&answer, stream);
        assert_eq!(answer["reasoning"]["summary"], Value::Null);
        assert_eq!(items_of(&answer), [("message", "Let me look. "), ("function_call", "search_mail")]);
    }
}

#[test]
fn responses_carry_the_visible_thinking_and_take_it_back_without_a_trace() {
    for stream in [false, true] {
        let gateway = Gateway::start(thinking_script(), &[], Some(KEY));
        let post = |input: &Value| {
            let body = json!({"model": "haiku", "stream": stream, "input": input, "tools": response_tools(),
                "reasoning": {"summary":"auto"}});
            response_of(&responses(&gateway, Some(KEY), &body), stream)
        };
        let mut input = vec![user("Think aloud")];
        let first = post(&json!(input));
        assert_eq!(
            items_of(&first),
            [
                ("reasoning", "PLAN-ONE first look."),
                ("message", "Let me look. "),
                ("reasoning", "PLAN-TWO ask."),
                ("function_call", "search_mail"),
            ]
        );
        // Every item goes back, as the SDKs send it: the waiting run goes on.
        input.extend(first["output"].as_array().unwrap().iter().cloned());
        let call = &first["output"][3]["call_id"];
        input.push(json!({"type": "function_call_output", "call_id": call, "output": "2 invoices"}));
        let second = post(&json!(input));
        assert_eq!(
            items_of(&second),
            [
                ("reasoning", "PLAN-THREE two."),
                ("message", "You have "),
                ("reasoning", "PLAN-FOUR count."),
                ("message", "two."),
            ]
        );
        assert_eq!(gateway.records().len(), 1, "the waiting run went on: {}", gateway.log());

        // The next turn starts a new process with the whole conversation, without the thinking.
        input.extend(second["output"].as_array().unwrap().iter().cloned());
        input.push(user("Afresh"));
        assert_eq!(items_of(&post(&json!(input))), [("message", "Fresh.")]);
        let records = gateway.wait_records(2);
        let fresh = records.iter().find(|r| r["prompt"].as_str().unwrap().contains("Afresh")).unwrap();
        assert!(fresh["prompt"].as_str().unwrap().contains("You have two."));
        assert!(!fresh.to_string().contains("PLAN-"), "{fresh}");
        assert!(!gateway.stop().contains("PLAN-"), "thinking is never logged");
    }
}

#[test]
fn thinking_that_is_cut_off_or_empty_makes_no_wrong_item() {
    let gateway = Gateway::start(thinking_script(), &[], None);
    let ask = |text: &str, stream: bool| {
        responses(
            &gateway,
            None,
            &json!({"model": "haiku", "input": text, "stream": stream, "reasoning":{"summary":"concise"}}),
        )
    };
    let failed = response_of(&ask("Break off", true), true);
    assert_eq!((&failed["status"], items_of(&failed)), (&json!("failed"), vec![("reasoning", "Half a ")]));
    let whole = ask("Break off", false);
    assert_eq!((whole.status, whole.body.contains("Half")), (502, false));
    for stream in [false, true] {
        assert_eq!(items_of(&response_of(&ask("Hide it", stream), stream)), [("message", "391")]);
    }
    gateway.assert_no_cli_left();
}

/// The parts of a chat answer in order, thinking and text, and the message a client keeps of it.
/// Claude Switch cuts the text where thinking comes and sends the pieces back joined with a line
/// break; other clients also send the thinking back (`with_thinking`).
fn chat_parts(resp: &Resp, stream: bool, with_thinking: bool) -> (Vec<(&'static str, String)>, Value) {
    assert_eq!(resp.status, 200, "{}", resp.body);
    assert!(!resp.body.contains("FAKE-") && !resp.body.contains("signature"), "{}", resp.body);
    let deltas: Vec<Value> = if stream {
        let data = resp.body.lines().filter_map(|l| l.strip_prefix("data: ")).filter(|d| *d != "[DONE]");
        data.map(|d| serde_json::from_str::<Value>(d).unwrap()["choices"][0]["delta"].clone()).collect()
    } else {
        vec![resp.json()["choices"][0]["message"].clone()]
    };
    let mut parts: Vec<(&'static str, String)> = Vec::new();
    let mut calls = Vec::new();
    for delta in &deltas {
        for kind in ["reasoning_content", "content"] {
            match (delta[kind].as_str().unwrap_or(""), parts.last_mut()) {
                ("", _) => {}
                (text, Some((last, all))) if *last == kind => all.push_str(text),
                (text, _) => parts.push((kind, text.into())),
            }
        }
        calls.extend(delta["tool_calls"].as_array().into_iter().flatten().cloned());
    }
    let of = |kind: &str, gap: &str| {
        parts.iter().filter(|(k, _)| *k == kind).map(|(_, t)| t.as_str()).collect::<Vec<_>>().join(gap)
    };
    let mut kept = json!({"role": "assistant", "content": of("content", "\n")});
    if with_thinking {
        kept["reasoning_content"] = json!(of("reasoning_content", ""));
    }
    if !calls.is_empty() {
        kept["tool_calls"] = json!(calls);
    }
    (parts, kept)
}

#[test]
fn chat_gives_thinking_as_reasoning_content_and_the_kept_process_goes_on() {
    let thought = |text: &str| ("reasoning_content", text.to_string());
    let said = |text: &str| ("content", text.to_string());
    for (with_thinking, stream) in [(false, false), (false, true), (true, false), (true, true)] {
        let gateway = Gateway::start(thinking_script(), &[], Some(KEY));
        let post = |messages: &[Value]| {
            let body = json!({"model": "haiku", "stream": stream, "messages": messages, "tools": tools()});
            let headers = format!("Authorization: Bearer {KEY}\r\nmodel-gateway-session: thoughts\r\n");
            let resp = request_with(gateway.addr, "POST", "/v1/chat/completions", &headers, Some(&body.to_string()));
            chat_parts(&resp, stream, with_thinking)
        };
        let mut messages = vec![user("Think aloud")];
        let (parts, kept) = post(&messages);
        if stream {
            // The second thought comes before the call it belongs to.
            let expected = [thought("PLAN-ONE first look."), said("Let me look. "), thought("\n\nPLAN-TWO ask.")];
            assert_eq!(parts, expected);
        } else {
            assert_eq!(parts, [thought("PLAN-ONE first look.\n\nPLAN-TWO ask."), said("Let me look. ")]);
        }
        let id = kept["tool_calls"][0]["id"].clone();
        messages.extend([kept, json!({"role": "tool", "tool_call_id": id, "content": "2 invoices"})]);
        let (parts, kept) = post(&messages);
        // A stream's text stays in one piece: what was thought in the middle of it is left out.
        let thinking = if stream { "PLAN-THREE two." } else { "PLAN-THREE two.\n\nPLAN-FOUR count." };
        assert_eq!(parts, [thought(thinking), said("You have two.")]);

        // The kept process gets the new words and nothing else.
        messages.extend([kept, user("And now?")]);
        assert_eq!(post(&messages).0, [said("next turn")]);
        let records = gateway.records();
        assert_eq!(records.len(), 1, "with_thinking={with_thinking} stream={stream}: {}", gateway.log());
        let lines = records[0]["stdin_json"].as_array().unwrap();
        assert_eq!(lines.len(), 2);
        assert!(lines[1].to_string().contains("And now?"), "{}", lines[1]);
        assert!(!records[0].to_string().contains("PLAN-"));
        assert!(!gateway.stop().contains("PLAN-"), "thinking is never logged");
    }
}

#[test]
fn messages_show_thinking_only_to_a_client_that_asked_for_it() {
    let gateway = Gateway::start(thinking_script(), &[], None);
    let ask = |thinking: Value, stream: bool, messages: Value| {
        let body = json!({"model": "haiku", "max_tokens": 1024, "stream": stream, "messages": messages,
            "thinking": thinking, "tools": anthropic_tools()});
        let resp = support::messages(gateway.addr, None, &body);
        assert_eq!(resp.status, 200, "{}", resp.body);
        assert!(!resp.body.contains("FAKE-") && !resp.body.contains("signature_delta"), "{}", resp.body);
        resp
    };
    let first = json!([user("Think aloud")]);
    let kinds = |v: &Value| -> Vec<String> {
        v["content"].as_array().unwrap().iter().map(|b| b["type"].as_str().unwrap().to_string()).collect()
    };
    let shown = ask(json!({"type": "adaptive"}), false, first.clone()).json();
    assert_eq!(kinds(&shown), ["thinking", "text", "thinking", "tool_use"]);
    assert_eq!(shown["content"][0], json!({"type": "thinking", "thinking": "PLAN-ONE first look.", "signature": ""}));
    let back = json!([user("Think aloud"), {"role": "assistant", "content": shown["content"]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": shown["content"][3]["id"], "content": "2"}]}]);
    let ended = ask(json!({"type": "adaptive"}), true, back).body;
    assert_eq!(read_anthropic_sse(&ended).0.text, "You have two.");
    assert_eq!(ended.matches("\"thinking_delta\"").count(), 2);
    assert_eq!(gateway.records().len(), 1, "the waiting run went on");
    for thinking in [Value::Null, json!({"type": "disabled"}), json!({"type": "adaptive", "display": "omitted"})] {
        assert_eq!(kinds(&ask(thinking.clone(), false, first.clone()).json()), ["text", "tool_use"], "{thinking}");
        assert!(!ask(thinking, true, first.clone()).body.contains("PLAN-"));
    }
}

/// The blocks of a mixed Messages stream are numbered in order, and every event names its own.
#[test]
fn a_mixed_messages_stream_numbers_its_blocks() {
    let gateway = Gateway::start(thinking_script(), &[], None);
    let blocks = |messages: Value| {
        let body = json!({"model": "haiku", "max_tokens": 1024, "stream": true, "messages": messages,
            "thinking": {"type": "adaptive"}, "tools": anthropic_tools()});
        let resp = support::messages(gateway.addr, None, &body);
        assert_eq!(resp.status, 200, "{}", resp.body);
        let mut blocks: Vec<(String, String)> = Vec::new();
        let mut open = false;
        let mut call = Value::Null;
        for (name, v) in read_events(&resp.body) {
            if !name.starts_with("content_block_") {
                continue;
            }
            let start = name == "content_block_start";
            assert_ne!(open, start, "one block at a time: {}", resp.body);
            if start {
                blocks.push((v["content_block"]["type"].as_str().unwrap().into(), String::new()));
                call = v["content_block"]["id"].clone();
            }
            assert_eq!(v["index"], json!(blocks.len() - 1), "{}", resp.body);
            open = name != "content_block_stop";
            for part in ["thinking", "text", "partial_json"] {
                blocks.last_mut().unwrap().1.push_str(v["delta"][part].as_str().unwrap_or(""));
            }
        }
        assert!(!open);
        (blocks, call)
    };
    let of = |list: &[(&str, &str)]| -> Vec<(String, String)> {
        list.iter().map(|(kind, text)| (kind.to_string(), text.to_string())).collect()
    };
    let (first, call) = blocks(json!([user("Think aloud")]));
    assert_eq!(
        first,
        of(&[
            ("thinking", "PLAN-ONE first look."),
            ("text", "Let me look. "),
            ("thinking", "PLAN-TWO ask."),
            ("tool_use", "{\"query\":\"x\"}"),
        ])
    );
    let (second, _) = blocks(json!([user("Think aloud"),
        {"role": "assistant", "content": [{"type": "text", "text": "Let me look. "},
            {"type": "tool_use", "id": call, "name": "search_mail", "input": {"query": "x"}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": call, "content": "2"}]}]));
    assert_eq!(
        second,
        of(&[
            ("thinking", "PLAN-THREE two."),
            ("text", "You have "),
            ("thinking", "PLAN-FOUR count."),
            ("text", "two."),
        ])
    );
    assert_eq!(gateway.records().len(), 1, "the waiting run went on");
}

/// A client that asked for JSON reads it from one text item or block, also when the model thought
/// in the middle of it.
#[test]
fn thinking_never_splits_a_json_answer() {
    let look = json!({"tools": [{"name": "search_mail", "input": {"query": "x"}}]});
    let gateway = Gateway::start(
        script(json!([
            {"when": "Plain json", "steps": [{"thinking": ["Plan it."]}, {"text": "{\"a\":"}, {"thinking": ["Count."]},
                {"text": " 1}"}, {"thinking": ["Done."]}]},
            {"when": "Fenced json", "steps": [{"thinking": ["Plan it."]}, {"text": "```json\n{\"a\":"},
                {"thinking": ["Count."]}, {"text": " 1}\n```"}, {"thinking": ["Done."]}]},
            {"when": "Look first", "steps": [{"thinking": ["Plan it."]}, {"text": "Let me "}, {"thinking": ["Count."]},
                {"text": "look."}, {"thinking": ["Done."]}, look]},
        ])),
        &[],
        None,
    );
    let schema = json!({"type": "object"});
    for (ask, text) in [("Plain json", "{\"a\": 1}"), ("Fenced json", "{\"a\": 1}"), ("Look first", "Let me look.")] {
        for stream in [false, true] {
            let body = json!({"model": "haiku", "stream": stream, "input": ask, "tools": response_tools(),
                "reasoning": {"summary":"auto"},
                "text": {"format": {"type": "json_schema", "name": "answer", "schema": schema}}});
            let response = response_of(&responses(&gateway, None, &body), stream);
            let responses_items: Vec<(&str, String)> = items_of(&response)
                .into_iter()
                .map(|(kind, text)| (if kind == "message" { "text" } else { kind }, text.to_string()))
                .collect();

            let body = json!({"model": "haiku", "max_tokens": 1024, "stream": stream, "messages": [user(ask)],
                "tools": anthropic_tools(), "thinking": {"type": "adaptive"},
                "output_config": {"format": {"type": "json_schema", "schema": schema}}});
            let resp = messages(gateway.addr, None, &body);
            assert_eq!(resp.status, 200, "{}", resp.body);
            let mut blocks: Vec<(&str, String)> = Vec::new();
            let mut add = |block: &Value| {
                blocks.push(match block["type"].as_str().unwrap() {
                    "thinking" => ("reasoning", block["thinking"].as_str().unwrap().into()),
                    "text" => ("text", block["text"].as_str().unwrap().into()),
                    _ => ("function_call", block["name"].as_str().unwrap().into()),
                });
            };
            if stream {
                let mut open = Value::Null;
                for (name, v) in read_events(&resp.body) {
                    match name.as_str() {
                        "content_block_start" => open = v["content_block"].clone(),
                        "content_block_delta" => {
                            for part in ["thinking", "text"] {
                                if let Some(more) = v["delta"][part].as_str() {
                                    open[part] = json!(format!("{}{more}", open[part].as_str().unwrap()));
                                }
                            }
                        }
                        "content_block_stop" => add(&open),
                        _ => {}
                    }
                }
            } else {
                resp.json()["content"].as_array().unwrap().iter().for_each(&mut add);
            }

            // A stream leaves out what was thought once the text had begun.
            let thoughts: &[&str] = if stream { &["Plan it."] } else { &["Plan it.", "Count.", "Done."] };
            let mut expected: Vec<(&str, String)> = thoughts.iter().map(|t| ("reasoning", t.to_string())).collect();
            expected.push(("text", text.into()));
            if ask == "Look first" {
                expected.push(("function_call", "search_mail".into()));
            }
            assert_eq!(responses_items, expected, "Responses {ask} stream={stream}");
            assert_eq!(blocks, expected, "Messages {ask} stream={stream}");
        }
    }
}

/// Some chat clients send the thinking back as a part of the assistant's content.
#[test]
fn chat_skips_thinking_parts_of_an_assistant_message_and_the_run_goes_on() {
    let gateway = Gateway::start(thinking_script(), &[], Some(KEY));
    let post = |messages: &[Value]| {
        let body = json!({"model": "haiku", "messages": messages, "tools": tools()});
        let headers = format!("Authorization: Bearer {KEY}\r\nmodel-gateway-session: parts\r\n");
        request_with(gateway.addr, "POST", "/v1/chat/completions", &headers, Some(&body.to_string()))
    };
    let with_parts = |resp: &Resp| {
        assert_eq!(resp.status, 200, "{}", resp.body);
        let mut kept = resp.json()["choices"][0]["message"].clone();
        kept["content"] = json!([
            {"type": "thinking", "thinking": "PLAN-ONE first look.", "signature": ""},
            {"type": "text", "text": kept["content"]},
            {"type": "reasoning", "text": "PLAN-TWO ask."},
        ]);
        kept.as_object_mut().unwrap().remove("reasoning_content");
        kept
    };
    let mut messages = vec![user("Think aloud")];
    let kept = with_parts(&post(&messages));
    let id = kept["tool_calls"][0]["id"].clone();
    messages.extend([kept, json!({"role": "tool", "tool_call_id": id, "content": "2 invoices"})]);
    let kept = with_parts(&post(&messages));
    messages.extend([kept, user("And now?")]);
    let last = post(&messages);
    assert_eq!(last.json()["choices"][0]["message"]["content"], "next turn", "{}", last.body);
    let records = gateway.records();
    assert_eq!(records.len(), 1, "the kept process went on: {}", gateway.log());
    assert!(!records[0].to_string().contains("PLAN-"));

    // Only there: such a part of any other message is still refused.
    for kind in ["thinking", "reasoning"] {
        let part = json!([{"type": kind, "thinking": "x", "text": "x"}]);
        for role in ["user", "system"] {
            let resp = post(&[json!({"role": role, "content": part}), user("Hide it")]);
            assert_eq!(resp.status, 400, "{role} {kind}: {}", resp.body);
        }
    }
}

#[test]
fn system_messages_between_turns_join_the_system_prompt_and_keep_a_follow_up() {
    let gateway = Gateway::start(script(json!([{"when": "Find my invoices", "steps": two_tool_steps()}])), &[], None);
    let first = json!([
        {"role": "system", "content": [{"type": "text", "text": "Mid-conversation note.", "cache_control": {"type": "ephemeral"}}]},
        {"role": "user", "content": "Find my invoices"}
    ]);
    let body = json!({"model": "haiku", "max_tokens": 1024, "system": "Be brief.", "messages": first,
        "tools": anthropic_tools()});
    let v = messages(gateway.addr, None, &body).json();
    assert_eq!(v["stop_reason"], "tool_use");
    let record = &gateway.wait_records(1)[0];
    let system = record["system"].as_str().unwrap();
    assert!(system.contains("Be brief.") && system.contains("Mid-conversation note."), "{system}");
    let mut list = first.as_array().unwrap().clone();
    list.push(json!({"role": "assistant", "content": v["content"]}));
    let calls: Vec<&Value> = v["content"].as_array().unwrap().iter().filter(|b| b["type"] == "tool_use").collect();
    list.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": calls[0]["id"], "content": "A"},
        {"type": "tool_result", "tool_use_id": calls[1]["id"], "content": "B"}]}));
    list.push(json!({"role": "system", "content": "A note after the results."}));
    let body = json!({"model": "haiku", "max_tokens": 1024, "messages": list, "tools": anthropic_tools()});
    let v = messages(gateway.addr, None, &body).json();
    assert_eq!(v["content"][0]["text"], "search_mail=A;list_folders=B;");
    assert_eq!(gateway.records().len(), 1, "the same run was continued");
    gateway.assert_no_cli_left();
}

/// A request over a size limit is told which limit and by how much, in both error shapes and in
/// the log, and the limit can be raised while the gateway runs.
#[test]
fn a_system_prompt_over_the_limit_says_so_in_numbers_and_the_limit_is_live() {
    let gateway = Gateway::start(plain_script(), &["--max-system", "100", "--max-tools", "1"], None);
    let secret = "SECRET-SYSTEM-TEXT-";
    let system = secret.repeat(6); // 114 bytes
    let want = "the system prompt is 116 bytes, more than the 100 allowed (--max-system)";
    // OpenAI: two system messages count together, as the CLI gets them (114 + 2 for the join).
    let openai = json!({"model": "haiku", "messages": [
        {"role": "system", "content": &system[..57]}, user("Say hello"), {"role": "developer", "content": &system[57..]}]});
    let resp = gateway.chat(None, &openai);
    assert_eq!(resp.status, 400, "{}", resp.body);
    let v = resp.json();
    assert_eq!(v["error"]["message"], want);
    assert_eq!(
        (v["error"]["type"].as_str(), v["error"]["param"].as_str()),
        (Some("invalid_request_error"), Some("messages"))
    );
    assert!(resp.head.to_ascii_lowercase().contains("x-should-retry: false"));
    // Anthropic: the system field and a system message between the turns.
    let anthropic = json!({"model": "haiku", "max_tokens": 100, "system": &system[..57], "messages": [
        user("Say hello"), {"role": "system", "content": &system[57..]}, user("Say hello")]});
    let resp = messages(gateway.addr, None, &anthropic);
    assert_eq!(resp.status, 400, "{}", resp.body);
    let v = resp.json();
    assert_eq!((v["type"].as_str(), v["error"]["type"].as_str()), (Some("error"), Some("invalid_request_error")));
    assert_eq!(v["error"]["message"], want);
    // Responses, and count_tokens, which checks a request as /v1/messages does.
    let resp = responses(&gateway, None, &json!({"model": "haiku", "instructions": system, "input": "Say hello"}));
    assert_eq!(
        resp.json()["error"]["message"],
        "the system prompt is 114 bytes, more than the 100 allowed (--max-system)"
    );
    let count = gateway.request("POST", "/v1/messages/count_tokens", None, Some(&anthropic.to_string()));
    assert_eq!((count.status, count.json()["error"]["message"].as_str()), (400, Some(want)));
    // The tools limit says its numbers too.
    let mut with_tools = json!({"model": "haiku", "messages": [user("Say hello")]});
    with_tools["tools"] = tools();
    let resp = gateway.chat(None, &with_tools);
    assert_eq!(resp.json()["error"]["message"], "the request's tools number 2, more than the 1 allowed (--max-tools)");
    assert_eq!(resp.json()["error"]["param"], "tools");
    // The log has the same sentences, and nothing of the prompt.
    let log = gateway.log();
    assert_eq!(log.matches(&format!("refused: {want}")).count(), 3, "{log}");
    assert!(log.contains("refused: the request's tools number 2, more than the 1 allowed (--max-tools)"), "{log}");
    assert!(!log.contains("SECRET-SYSTEM"), "{log}");
    assert!(gateway.records().is_empty(), "nothing ran");

    // Raised while the gateway runs: the same requests are taken at once, no restart.
    let client = model_gateway::admin::Client::new(&gateway.dir.join("state")).unwrap();
    assert!(client.call(json!({"cmd": "set", "name": "max-system", "value": "116"})).is_ok());
    assert_eq!(gateway.chat(None, &openai).status, 200);
    assert_eq!(messages(gateway.addr, None, &anthropic).status, 200);
    assert_eq!(client.call(json!({"cmd": "status"})).unwrap()["limits"]["max-system"], 116);
    // One byte less and it is refused again, with the new number.
    assert!(client.call(json!({"cmd": "set", "name": "max-system", "value": "115"})).is_ok());
    let resp = gateway.chat(None, &openai);
    assert_eq!(
        resp.json()["error"]["message"],
        "the system prompt is 116 bytes, more than the 115 allowed (--max-system)"
    );
    // The prompt that was let in reached the CLI whole, as one system prompt.
    let records = gateway.wait_records(2);
    assert!(records.iter().all(|r| r["system"].as_str().unwrap().len() == 116), "{records:?}");
    gateway.assert_no_cli_left();
}

// ---- The review's fixes ----

/// A user message that follows tool results goes into the results only for a run that waits for
/// them (the test below). When none waits, the request starts a fresh run, and there it must be
/// the user's turn: not a part of a tool's output, which the model reads as data.
#[test]
fn a_user_message_after_tool_results_stays_a_user_turn_when_no_run_waits() {
    let gateway = Gateway::start(
        script(json!([
            {"when": "what about March", "steps": [{"text": "March it is."}]},
            {"when": "and April", "steps": [{"text": "April too."}]},
        ])),
        &[],
        None,
    );
    // OpenAI: results for a call no run waits for (the gateway was restarted, say), then the
    // user's next message.
    let body = json!({"model": "haiku", "tools": tools(), "messages": [
        user("Find my invoices"),
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": "call_gone", "type": "function", "function": {"name": "search_mail", "arguments": "{}"}}]},
        {"role": "tool", "tool_call_id": "call_gone", "content": "two invoices found"},
        user("and what about March?")]});
    let resp = gateway.chat(None, &body);
    assert_eq!(resp.status, 200, "{}", resp.body);
    assert_eq!(resp.json()["choices"][0]["message"]["content"], "March it is.");
    // Anthropic: the result and the text in one user turn, as Claude Code sends them.
    let body = json!({"model": "haiku", "max_tokens": 1000, "tools": anthropic_tools(), "messages": [
        {"role": "user", "content": "Find my invoices"},
        {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_gone", "name": "search_mail", "input": {}}]},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_gone", "content": "two invoices found"},
            {"type": "text", "text": "and April?"}]}]});
    let resp = messages(gateway.addr, None, &body);
    assert_eq!(resp.status, 200, "{}", resp.body);
    assert_eq!(resp.json()["content"][0]["text"], "April too.");
    let records = gateway.wait_records(2);
    for (question, said) in [("and what about March?", "March"), ("and April?", "April")] {
        let record = records.iter().find(|r| r["prompt"].as_str().unwrap().contains(question)).expect("its run");
        let prompt = record["prompt"].as_str().unwrap();
        assert!(prompt.ends_with(&format!("The user now says:\n{question}")), "{prompt}");
        assert!(!prompt.contains("[Sent with the tool results]"), "{prompt}");
        // The result is there as data, and the user's words are not inside it.
        let result = prompt.split("<tool_result").nth(1).unwrap().split("</tool_result").next().unwrap();
        assert!(result.contains("two invoices found") && !result.contains(said), "{result}");
    }
    gateway.assert_no_cli_left();
}

/// On Unix the CLI runs in a process group of its own, and the whole group is killed with it:
/// what the CLI started and left behind goes too, whether the answer was complete or the gateway
/// ended the run.
#[cfg(unix)]
#[test]
fn what_the_cli_started_is_killed_with_the_run() {
    let gateway = Gateway::start(
        script(json!([
            {"when": "Say hello", "steps": [{"spawn_child": true}, {"text": "Hello."}]},
            {"when": "Then hang", "steps": [{"spawn_child": true}, {"text": "one STOP two"}, {"hang_ms": 60000}]},
        ])),
        &[],
        None,
    );
    // A run that finished: the child it left behind still holds the CLI's output open.
    let done = gateway.chat(None, &json!({"model": "haiku", "messages": [user("Say hello")]}));
    assert_eq!(done.json()["choices"][0]["message"]["content"], "Hello.");
    // A run the gateway ends itself (a stop sequence) while the CLI still runs.
    let cut = gateway.chat(None, &json!({"model": "haiku", "stop": ["STOP"], "messages": [user("Then hang")]}));
    assert_eq!(cut.json()["choices"][0]["message"]["content"], "one ");
    let records = gateway.wait_records(2);
    assert_eq!(records.len(), 2);
    for record in &records {
        let child = record["child_pid"].as_u64().expect("the fake CLI started a child") as u32;
        assert!(wait_gone(child, Duration::from_secs(15)), "a process the CLI started outlived its run");
    }
    gateway.assert_no_cli_left();
    let log = gateway.stop();
    assert!(!log.contains("process group could not be ended"), "{log}");
}

#[test]
fn text_beside_tool_results_continues_the_parked_run_in_every_protocol() {
    let gateway = tool_gateway(&[]);
    // OpenAI chat: tool messages, then a user message.
    let first = vec![user("Find my invoices")];
    let s = read_sse(
        &gateway.chat(None, &json!({"model": "haiku", "stream": true, "messages": first, "tools": tools()})).body,
    );
    let mut body = follow_up(&first, &s.calls, &[(0, "R0"), (1, "R1")], false);
    body["messages"].as_array_mut().unwrap().push(user("<system-reminder>be quick</system-reminder>"));
    let resp = gateway.chat(None, &body);
    assert_eq!(resp.status, 200, "{}", resp.body);
    let text = resp.json()["choices"][0]["message"]["content"].as_str().unwrap().to_string();
    assert!(text.starts_with("search_mail=R0;list_folders=R1"), "{text}");
    assert!(text.contains("be quick"), "the text goes with the last result: {text}");

    // Anthropic: tool_result blocks and a text block in the same user turn (as Claude Code sends).
    let first = json!([{"role": "user", "content": "Find my invoices"}]);
    let resp = messages(
        gateway.addr,
        None,
        &json!({"model": "haiku", "max_tokens": 1000, "messages": first, "tools": anthropic_tools()}),
    );
    let v = resp.json();
    let uses: Vec<Value> =
        v["content"].as_array().unwrap().iter().filter(|b| b["type"] == "tool_use").cloned().collect();
    assert_eq!(uses.len(), 2);
    let mut all = first.as_array().unwrap().clone();
    all.push(json!({"role": "assistant", "content": v["content"]}));
    all.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": uses[0]["id"], "content": "A0"},
        {"type": "tool_result", "tool_use_id": uses[1]["id"], "content": [{"type": "text", "text": "A1"}]},
        {"type": "text", "text": "<system-reminder>note</system-reminder>"}]}));
    let resp = messages(
        gateway.addr,
        None,
        &json!({"model": "haiku", "max_tokens": 1000, "messages": all, "tools": anthropic_tools()}),
    );
    assert_eq!(resp.status, 200, "{}", resp.body);
    let text = resp.json()["content"][0]["text"].as_str().unwrap().to_string();
    assert!(text.starts_with("search_mail=A0;list_folders=A1"), "{text}");

    // Responses: function_call_output items, then a message (and one output as a list of parts).
    let first = json!([{"role": "user", "content": "Find my invoices"}]);
    let resp = responses(&gateway, None, &json!({"model": "haiku", "input": first, "tools": response_tools()}));
    let output = resp.json()["output"].as_array().unwrap().clone();
    let calls: Vec<&Value> = output.iter().filter(|o| o["type"] == "function_call").collect();
    let mut input = first.as_array().unwrap().clone();
    input.extend(output.iter().cloned());
    input.push(json!({"type": "function_call_output", "call_id": calls[0]["call_id"], "output": "B0"}));
    input.push(json!({"type": "function_call_output", "call_id": calls[1]["call_id"],
        "output": [{"type": "input_text", "text": "B1"}]}));
    input.push(json!({"role": "system", "content": "<system-reminder>keep it short</system-reminder>"}));
    input.push(json!({"role": "user", "content": " <system-reminder>one</system-reminder>\n<system-reminder>two</system-reminder>"}));
    let resp = responses(&gateway, None, &json!({"model": "haiku", "input": input, "tools": response_tools()}));
    assert_eq!(resp.status, 200, "{}", resp.body);
    let text = resp.json()["output"][0]["content"][0]["text"].as_str().unwrap().to_string();
    assert!(text.starts_with("search_mail=B0;list_folders=B1"), "{text}");
    assert!(text.contains("<system-reminder>two</system-reminder>"), "{text}");

    // Three runs, each continued: no fresh run was started for a follow-up.
    assert_eq!(gateway.wait_records(3).len(), 3);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(gateway.records().len(), 3);
    gateway.assert_no_cli_left();
}

/// The user's own words after tool results are a new turn of the user's, also when a run waits
/// for those results: that run is ended, and the request goes on in a fresh run where the words
/// are the user's message. (Inside a tool's output the model takes them for data.)
#[test]
fn the_users_words_after_tool_results_start_a_fresh_run_and_end_the_waiting_one() {
    // One slot: the fresh run can only start because the waiting one gives its slot up.
    let gateway = Gateway::start(
        script(json!([
            {"when": "No, look in March", "steps": [{"text": "Looking in March."}]},
            {"when": "Find my invoices", "steps": two_tool_steps()},
        ])),
        &["--max-runs", "1"],
        None,
    );
    for (n, protocol) in ["openai", "anthropic", "responses"].into_iter().enumerate() {
        let said = "No, look in March instead.";
        // The one slot is free again once the runs before have ended (a moment after their answers).
        let start = Instant::now();
        while gateway.log().matches("run ended:").count() < 2 * n {
            assert!(start.elapsed() < Duration::from_secs(15), "{}", gateway.log());
            std::thread::sleep(Duration::from_millis(50));
        }
        let answer = match protocol {
            "openai" => {
                let first = vec![user("Find my invoices")];
                let whole = gateway.chat(None, &json!({"model": "haiku", "messages": first, "tools": tools()}));
                let calls = calls_of_whole(&whole.json());
                assert_eq!(calls.len(), 2, "{}", whole.body);
                let mut body = follow_up(&first, &calls, &[(0, "R0"), (1, "R1")], false);
                body["messages"].as_array_mut().unwrap().push(user(said));
                let resp = gateway.chat(None, &body);
                assert_eq!(resp.status, 200, "{}", resp.body);
                resp.json()["choices"][0]["message"]["content"].as_str().unwrap().to_string()
            }
            "anthropic" => {
                let first = json!([{"role": "user", "content": "Find my invoices"}]);
                let tools = anthropic_tools();
                let v = messages(
                    gateway.addr,
                    None,
                    &json!({"model": "haiku", "max_tokens": 1000, "messages": first, "tools": tools}),
                )
                .json();
                let uses: Vec<Value> =
                    v["content"].as_array().unwrap().iter().filter(|b| b["type"] == "tool_use").cloned().collect();
                assert_eq!(uses.len(), 2);
                let mut all = first.as_array().unwrap().clone();
                all.push(json!({"role": "assistant", "content": v["content"]}));
                // As Claude Code sends an interrupted tool round: results, a reminder, the user's words.
                all.push(json!({"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": uses[0]["id"], "content": "A0"},
                    {"type": "tool_result", "tool_use_id": uses[1]["id"], "content": "A1", "is_error": true},
                    {"type": "text", "text": "<system-reminder>note</system-reminder>"},
                    {"type": "text", "text": said}]}));
                let resp = messages(
                    gateway.addr,
                    None,
                    &json!({"model": "haiku", "max_tokens": 1000, "messages": all, "tools": tools}),
                );
                assert_eq!(resp.status, 200, "{}", resp.body);
                resp.json()["content"][0]["text"].as_str().unwrap().to_string()
            }
            _ => {
                let first = json!([{"role": "user", "content": "Find my invoices"}]);
                let resp =
                    responses(&gateway, None, &json!({"model": "haiku", "input": first, "tools": response_tools()}));
                let output = resp.json()["output"].as_array().unwrap().clone();
                let calls: Vec<&Value> = output.iter().filter(|o| o["type"] == "function_call").collect();
                assert_eq!(calls.len(), 2, "{}", resp.body);
                let mut input = first.as_array().unwrap().clone();
                input.extend(output.iter().cloned());
                input.push(json!({"type": "function_call_output", "call_id": calls[0]["call_id"], "output": "B0"}));
                input.push(json!({"type": "function_call_output", "call_id": calls[1]["call_id"], "output": "B1"}));
                input.push(json!({"role": "user", "content": said}));
                let resp =
                    responses(&gateway, None, &json!({"model": "haiku", "input": input, "tools": response_tools()}));
                assert_eq!(resp.status, 200, "{}", resp.body);
                resp.json()["output"][0]["content"][0]["text"].as_str().unwrap().to_string()
            }
        };
        assert_eq!(answer, "Looking in March.", "{protocol}");
        // Two runs for this protocol: the one that waited, and the fresh one, whose prompt ends
        // with the user's words as the user's turn.
        let records = gateway.wait_records(2 * (n + 1));
        assert_eq!(records.len(), 2 * (n + 1), "{protocol}");
        let fresh: Vec<&Value> =
            records.iter().filter(|r| r["prompt"].as_str().unwrap().contains("The user now says:")).collect();
        assert_eq!(fresh.len(), n + 1, "{protocol}");
        for record in fresh {
            let prompt = record["prompt"].as_str().unwrap();
            assert!(prompt.ends_with(said), "{prompt}");
            assert!(!prompt.contains("[Sent with the tool results]"), "{prompt}");
            let inside_results: Vec<&str> =
                prompt.split("<tool_result").skip(1).map(|p| p.split("</tool_result").next().unwrap()).collect();
            assert_eq!(inside_results.len(), 2, "{prompt}");
            assert!(inside_results.iter().all(|r| !r.contains("March")), "{prompt}");
        }
    }
    gateway.assert_no_cli_left();
    let log = gateway.stop();
    assert_eq!(log.matches("a new request replaced the run waiting for tool results").count(), 3, "{log}");
    assert_eq!(log.matches(" 429 ").count(), 0, "{log}");
}

#[test]
fn a_streaming_client_that_stops_reading_does_not_keep_the_run() {
    let steps = json!([{"big_text": 30_000_000}, {"hang_ms": 30000}]);
    let gateway =
        Gateway::start(script(json!([{"when": "flood", "steps": steps}])), &["--followup-timeout", "2"], None);
    let body = json!({"model": "haiku", "stream": true, "messages": [user("flood")]}).to_string();
    // Sent, and never read.
    let unread = send(gateway.addr, "POST", "/v1/chat/completions", None, Some(&body), false);
    let records = gateway.wait_records(1);
    let pid = records[0]["pid"].as_u64().unwrap() as u32;
    assert!(wait_gone(pid, Duration::from_secs(20)), "the run kept going for a client that does not read");
    gateway.assert_no_cli_left();
    drop(unread);
    let log = gateway.stop();
    assert!(log.contains("run ended: the client stopped reading"), "{log}");
}

#[test]
fn busy_and_failed_answers_say_whether_to_retry() {
    let steps = json!([{"text": "busy"}, {"hang_ms": 30000}]);
    let gateway = Gateway::start(
        script(json!([{"when": "hang", "steps": steps}, {"when": "fail", "steps": [{"error": "x"}]}])),
        &["--max-runs", "1"],
        None,
    );
    let failed = gateway.chat(None, &json!({"model": "haiku", "messages": [user("fail")]}));
    assert_eq!(failed.status, 502);
    assert_eq!(header(&failed, "x-should-retry"), Some("true"));
    assert_eq!(failed.json()["error"]["type"], "server_error");
    let bad = gateway.chat(None, &json!({"model": "nope", "messages": [user("x")]}));
    assert_eq!(header(&bad, "x-should-retry"), Some("false"));
    assert_eq!(bad.json()["error"]["type"], "invalid_request_error");
    assert!(header(&bad, "x-request-id").is_some_and(|id| id.starts_with("req_") && id.len() == 36));
    gateway.assert_no_cli_left();
    let body = json!({"model": "haiku", "stream": true, "messages": [user("hang")]}).to_string();
    let mut first = send(gateway.addr, "POST", "/v1/chat/completions", None, Some(&body), false);
    let mut buf = [0u8; 4096];
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("\"sy\"") {
        let n = first.read(&mut buf).unwrap();
        assert!(n > 0, "{}", String::from_utf8_lossy(&seen));
        seen.extend_from_slice(&buf[..n]);
    }
    let busy = gateway.chat(None, &json!({"model": "haiku", "messages": [user("quick")]}));
    assert_eq!(busy.status, 429);
    assert_eq!(header(&busy, "retry-after"), Some("1"));
    assert_eq!(header(&busy, "x-should-retry"), Some("true"));
    assert_eq!(busy.json()["error"]["type"], "requests");
    let busy = messages(gateway.addr, None, &json!({"model": "haiku", "max_tokens": 10, "messages": [user("quick")]}));
    assert_eq!(busy.status, 429);
    assert_eq!(busy.json()["error"]["type"], "rate_limit_error");
    assert_eq!(header(&busy, "retry-after"), Some("1"));
    drop(first);
    gateway.assert_no_cli_left();
}

#[test]
fn gateway_regression_claude_usage_reset() {
    let at = model_gateway::keys::now() + 3_600;
    let g = Gateway::start(
        script(json!([{"when":"exhausted","steps":[
            {"no_answer":"rate_limit","says":"private fake detail","resets_at":at}
        ]}])),
        &[],
        None,
    );
    for stream in [false, true] {
        let reply = messages(
            g.addr,
            None,
            &json!({"model":"haiku","max_tokens":64,
            "stream":stream,"messages":[user("exhausted")]}),
        );
        assert_eq!(reply.status, 429, "{}", reply.body);
        assert_eq!(reply.json()["error"]["resets_at"], at);
        assert!(reply.body.contains("Claude login") && !reply.body.contains("private fake detail"));
        assert!(reply.header("retry-after").unwrap().parse::<u64>().unwrap() >= 3_590);
    }
}

#[test]
fn review_claude_usage_reset_milliseconds() {
    let now = model_gateway::keys::now();
    let at = now + 7 * 24 * 60 * 60;
    let gateway = Gateway::start(
        script(json!([
            {"when":"weekly reset","steps":[{"no_answer":"rate_limit","resets_at":at * 1000}]},
            {"when":"implausible reset","steps":[{"no_answer":"rate_limit","resets_at":u64::MAX}]}
        ])),
        &[],
        None,
    );
    for (prompt, expected) in [("weekly reset", Some(at)), ("implausible reset", None)] {
        let reply = messages(gateway.addr, None, &json!({"model":"haiku","max_tokens":64,"messages":[user(prompt)]}));
        assert_eq!(reply.status, 429, "{}", reply.body);
        assert_eq!(reply.json()["error"]["resets_at"].as_u64(), expected);
        let wait = reply.header("retry-after").unwrap().parse::<u64>().unwrap();
        match expected {
            Some(at) => assert!((at - now - 60..=at - now).contains(&wait), "{wait}"),
            None => assert_eq!(wait, 300),
        }
    }
}

/// A conversation the model cannot take, and a login at its limit: the services answer these
/// with a status and a code of their own, which harnesses act on (Claude Code and OpenCode
/// shorten the conversation when they read "prompt is too long", Codex on
/// `context_length_exceeded`). The gateway said 502 "the Claude CLI reported an error" to both,
/// to be tried again. Each is now told in its protocol's words, whole and in a stream, and
/// neither is to be retried at once; the CLI's own text still goes nowhere.
#[test]
fn a_conversation_that_is_too_long_and_a_login_at_its_limit_are_told_as_the_services_tell_them() {
    let long = json!({"no_answer": "invalid_request", "says": "Prompt is too long"});
    let limit = json!({"no_answer": "rate_limit", "says": "CLI-LIMIT-TEXT resets 3am"});
    let other = json!({"no_answer": "invalid_request", "says": "CLI-OTHER-TEXT"});
    let scenarios = json!([{"when": "too long", "steps": [long]}, {"when": "at the limit", "steps": [limit]},
        {"when": "something else", "steps": [other]}]);
    let gateway = Gateway::start(script(scenarios), &[], None);
    let too_long = "prompt is too long: the conversation is longer than the model's context window";
    let at_limit = "the usage limit of the gateway's Claude login is reached; the reset time is unknown";
    let chat = |text: &str, stream: bool| {
        gateway.chat(None, &json!({"model": "haiku", "stream": stream, "messages": [user(text)]}))
    };
    let anthropic = |text: &str, stream: bool| {
        let body = json!({"model": "haiku", "max_tokens": 64, "stream": stream, "messages": [user(text)]});
        messages(gateway.addr, None, &body)
    };
    // Whole answers: the status and the error of each service.
    let whole = chat("too long", false);
    assert_eq!(whole.status, 400, "{}", whole.body);
    assert_eq!(
        whole.json()["error"],
        json!({"message": too_long, "type": "invalid_request_error", "param": "messages",
            "code": "context_length_exceeded"})
    );
    assert_eq!(header(&whole, "x-should-retry"), Some("false"));
    let whole = anthropic("too long", false);
    assert_eq!(whole.status, 400);
    assert_eq!(whole.json()["error"], json!({"type": "invalid_request_error", "message": too_long}));
    let whole = anthropic("at the limit", false);
    assert_eq!(
        (whole.status, header(&whole, "x-should-retry"), header(&whole, "retry-after")),
        (429, Some("false"), Some("300"))
    );
    assert_eq!(whole.json()["error"], json!({"type": "rate_limit_error", "message": at_limit}));
    let whole = chat("at the limit", false);
    assert_eq!(whole.status, 429);
    assert_eq!(
        (&whole.json()["error"]["type"], &whole.json()["error"]["code"]),
        (&json!("requests"), &json!("rate_limit_exceeded"))
    );
    // In a stream, where the status is long sent: the same types and codes in the error.
    let streamed = chat("too long", true);
    let error = read_sse(&streamed.body).error.expect("an error");
    assert!(
        error.contains(too_long) && streamed.body.contains("\"code\":\"context_length_exceeded\""),
        "{}",
        streamed.body
    );
    let streamed = anthropic("too long", true);
    assert!(streamed.body.contains("event: error") && streamed.body.contains("\"type\":\"invalid_request_error\""));
    assert!(streamed.body.contains(too_long), "{}", streamed.body);
    let streamed = responses(&gateway, None, &json!({"model": "haiku", "input": "too long", "stream": true}));
    let events = read_events(&streamed.body);
    let failed = &events.last().unwrap().1["response"];
    assert_eq!((&failed["status"], &failed["error"]["code"]), (&json!("failed"), &json!("context_length_exceeded")));
    let streamed = responses(&gateway, None, &json!({"model": "haiku", "input": "at the limit", "stream": true}));
    assert_eq!((streamed.status, header(&streamed, "retry-after")), (429, Some("300")));
    assert_eq!(streamed.json()["error"]["code"], "rate_limit_exceeded");
    assert_eq!(streamed.json()["error"]["message"], at_limit);
    assert!(streamed.json()["error"].get("resets_at").is_none());
    // Any other failure is the CLI's, as before, and may be tried again.
    let other = chat("something else", false);
    assert_eq!((other.status, header(&other, "x-should-retry")), (502, Some("true")));
    assert_eq!(other.json()["error"]["message"], "the Claude CLI reported an error");
    gateway.assert_no_cli_left();
    let log = gateway.stop();
    assert!(!log.contains("CLI-LIMIT-TEXT") && !log.contains("CLI-OTHER-TEXT"), "{log}");
}

#[test]
fn routes_methods_and_ids_as_clients_expect() {
    let gateway =
        Gateway::start(plain_script(), &["--model", "sonnet[1m]", "--cors-origin", "https://app.test"], Some(KEY));
    // Claude Code's connectivity check, without a key.
    assert_eq!(gateway.request("HEAD", "/", None, None).status, 200);
    assert_eq!(gateway.request("GET", "/", None, None).status, 200);
    assert_eq!(gateway.request("HEAD", "/api/hello", None, None).status, 200);
    assert_eq!(gateway.request("HEAD", "/v1", None, None).status, 200);
    // HEAD where GET is offered; 405 says what is.
    assert_eq!(gateway.request("HEAD", "/v1/models", Some(KEY), None).status, 200);
    let wrong = gateway.request("DELETE", "/v1/models", Some(KEY), None);
    assert_eq!(wrong.status, 405);
    assert_eq!(header(&wrong, "allow"), Some("GET, HEAD, OPTIONS"));
    let wrong = gateway.request("GET", "/v1/chat/completions", Some(KEY), None);
    assert_eq!(header(&wrong, "allow"), Some("POST, OPTIONS"));
    // A path the gateway does not serve is a 404 in the form of the client that asked: an
    // Anthropic client (its SDK reads `error.type` and the request id) gets Anthropic's.
    let theirs = request_with(gateway.addr, "POST", "/v1/messages/unknown", &anthropic_headers(Some(KEY)), Some("{}"));
    assert_eq!(theirs.status, 404);
    assert_eq!((&theirs.json()["type"], &theirs.json()["error"]["type"]), (&json!("error"), &json!("not_found_error")));
    assert_eq!(header(&theirs, "request-id"), theirs.json()["request_id"].as_str());
    let other = gateway.request("POST", "/v1/unknown", Some(KEY), Some("{}"));
    assert_eq!((other.status, &other.json()["error"]["type"]), (404, &json!("invalid_request_error")));
    assert!(header(&other, "x-request-id").is_some() && header(&other, "request-id").is_none());
    // A model id with brackets, as clients send it in a path.
    let model = gateway.request("GET", "/v1/models/sonnet%5B1m%5D", Some(KEY), None);
    assert_eq!(model.status, 200, "{}", model.body);
    assert_eq!(model.json()["id"], "sonnet[1m]");
    // A browser may read the ids and retry headers.
    let headers = format!("Authorization: Bearer {KEY}\r\nOrigin: https://app.test\r\n");
    let cors = request_with(gateway.addr, "GET", "/v1/models", &headers, None);
    assert_eq!(
        header(&cors, "access-control-expose-headers"),
        Some("request-id, x-request-id, retry-after, x-should-retry, x-effort-used")
    );
    // Requests of the wrong shape name their route; the legacy function fields are refused.
    let shape = gateway.request("POST", "/v1/messages", Some(KEY), Some(r#"{"model": "haiku", "messages": 3}"#));
    assert_eq!(shape.json()["error"]["message"], "the request is not a messages request");
    let legacy = gateway.chat(
        Some(KEY),
        &json!({"model": "haiku", "messages": [user("x")], "functions": [{"name": "f", "parameters": {}}]}),
    );
    assert_eq!(legacy.status, 400);
    assert_eq!(legacy.json()["error"]["param"], "functions");
    let custom = responses(
        &gateway,
        Some(KEY),
        &json!({"model": "haiku", "input": "x", "tools": [{"type": "custom", "name": "c"}]}),
    );
    assert_eq!(custom.json()["error"]["message"], "custom (free-form) tools are not supported; use function tools");
    assert!(gateway.records().is_empty());
}

#[test]
fn legacy_anthropic_completion_converts_turns_and_stops_at_human() {
    let gateway = Gateway::start(
        script(json!([{"when": "Say hello", "steps": [{"text": "Hello there\n\nHuman: extra text"}]}])),
        &[],
        None,
    );
    let body = json!({"model": "haiku", "max_tokens_to_sample": 32, "temperature": 0.3,
        "prompt": "\n\nHuman: First question\n\nA paragraph.\n\nAssistant: First answer\n\nHuman: Say hello\n\nAssistant:"});
    let r = gateway.request("POST", "/v1/complete", None, Some(&body.to_string()));
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(header(&r, "request-id").is_some() && header(&r, "x-request-id").is_none());
    let result = r.json();
    assert!(result["id"].as_str().unwrap().starts_with("compl_"));
    assert_eq!(
        result,
        json!({"type": "completion", "model": "haiku", "id": result["id"],
        "completion": "Hello there", "stop_reason": "stop_sequence"})
    );
    let records = gateway.records();
    let prompt = records[0]["prompt"].as_str().unwrap();
    assert!(prompt.contains("First question\n\nA paragraph.") && prompt.contains("Say hello"), "{prompt}");
    assert!(
        prompt.contains("<assistant ") && prompt.contains("First answer") && !prompt.contains("Human:"),
        "{prompt}"
    );
}

#[test]
fn legacy_anthropic_completion_uses_the_system_preamble_and_continues_the_prefill() {
    let gateway =
        Gateway::start(script(json!([{"when":"<assistant_prefill", "steps":[{"text":"le monde."}]}])), &[], None);
    let mut body = json!({"model":"haiku", "max_tokens_to_sample":32,
        "prompt":"Answer in French.\n\nHuman: Say hello\n\nAssistant: Bonjour "});
    let r = gateway.request("POST", "/v1/complete", None, Some(&body.to_string()));
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["completion"], "le monde.");

    body["stream"] = true.into();
    let r = gateway.request("POST", "/complete", None, Some(&body.to_string()));
    assert_eq!(r.status, 200, "{}", r.body);
    let completion: String = r
        .body
        .split("\n\n")
        .filter_map(|frame| frame.strip_prefix("event: completion\ndata: "))
        .map(|data| serde_json::from_str::<Value>(data).unwrap()["completion"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(completion, "le monde.");

    for record in gateway.records() {
        assert_eq!(record["system"], "Answer in French.");
        let prompt = record["prompt"].as_str().unwrap();
        assert!(prompt.contains("Say hello") && prompt.contains("Return only the continuation."), "{prompt}");
        assert!(
            prompt.contains("<assistant_prefill ") && prompt.contains("\nBonjour \n</assistant_prefill "),
            "{prompt}"
        );
    }
}

#[test]
fn legacy_anthropic_completion_streams_ping_deltas_and_the_final_stop_reason() {
    let gateway = Gateway::start(script(json!([{"when": "Count", "steps": [{"text": "abcdefghij"}]}])), &[], None);
    for (extra, expected, reason) in [
        (json!({"max_tokens_to_sample": 2}), "abcdefgh", "max_tokens"),
        (json!({"max_tokens_to_sample": 32, "stop_sequences": ["def"]}), "abc", "stop_sequence"),
    ] {
        let mut body = json!({"model": "haiku", "prompt": "\n\nHuman: Count\n\nAssistant:", "stream": true});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let r = gateway.request("POST", "/complete", None, Some(&body.to_string()));
        assert_eq!(r.status, 200, "{}", r.body);
        assert!(header(&r, "content-type").unwrap().starts_with("text/event-stream"));
        assert!(r.body.contains("event: ping\ndata: {\"type\":\"ping\"}"), "{}", r.body);
        assert!(!r.body.contains("message_start") && !r.body.contains("[DONE]"));
        let events: Vec<Value> = r
            .body
            .split("\n\n")
            .filter_map(|frame| frame.strip_prefix("event: completion\ndata: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        let (last, deltas) = events.split_last().unwrap();
        let text: String = deltas.iter().map(|delta| delta["completion"].as_str().unwrap()).collect();
        assert_eq!(text, expected);
        assert!(deltas.iter().all(|d| d["stop_reason"].is_null() && d["id"] == last["id"]));
        assert_eq!((last["stop_reason"].as_str(), last["completion"].as_str()), (Some(reason), Some("")));
    }
}

#[test]
fn legacy_anthropic_completion_uses_messages_scope_and_anthropic_errors() {
    use model_gateway::panel::{Gateway as AdminGateway, NewKey};

    let files = unique_dir();
    let gateway = Gateway::start(plain_script(), &["--keys", files.join("keys.json").to_str().unwrap()], None);
    let admin = AdminGateway::local(gateway.dir.join("state"), None);
    let make = |route: &str| {
        admin
            .create_key(&NewKey { label: route.into(), routes: Some(vec![route.into()]), ..Default::default() })
            .unwrap()
    };
    let messages = make("messages");
    let chat = make("chat");
    let body = r#"{"model":"haiku","prompt":"\n\nHuman: Say hello\n\nAssistant:","max_tokens_to_sample":20}"#;
    for (r, status, kind) in [
        (gateway.request("POST", "/v1/complete", None, Some(body)), 401, "authentication_error"),
        (gateway.request("POST", "/v1/complete", Some(&chat.key), Some(body)), 403, "permission_error"),
        (
            gateway.request(
                "POST",
                "/v1/complete",
                Some(&messages.key),
                Some(r#"{"model":"haiku","prompt":"bad","max_tokens_to_sample":20}"#),
            ),
            400,
            "invalid_request_error",
        ),
        (
            gateway.request(
                "POST",
                "/v1/complete",
                Some(&messages.key),
                Some(r#"{"model":"haiku","prompt":"\n\nHuman: Say hello\n\nAssistant:"}"#),
            ),
            400,
            "invalid_request_error",
        ),
    ] {
        assert_eq!(r.status, status, "{}", r.body);
        assert_eq!(r.json()["error"]["type"], kind);
        assert_eq!(header(&r, "request-id"), r.json()["request_id"].as_str());
    }
    assert!(gateway.records().is_empty());
    assert_eq!(gateway.request("POST", "/v1/complete", Some(&messages.key), Some(body)).status, 200);
    let _ = std::fs::remove_dir_all(files);
}

#[test]
fn unavailable_routes_require_auth_and_return_openai_501_without_starting_a_run() {
    let gateway = Gateway::start(plain_script(), &[], Some(KEY));
    let auth = anthropic_headers(Some(KEY));
    for (method, path, feature) in [
        ("POST", "/v1/embeddings", Some("embeddings")),
        ("POST", "/v1/audio/transcriptions", Some("audio transcriptions")),
        ("POST", "/v1/audio/translations", Some("audio translations")),
        ("POST", "/v1/audio/speech", Some("speech synthesis")),
        ("POST", "/v1/moderations", Some("moderations")),
        ("GET", "/v1/realtime", Some("realtime sessions")),
        ("POST", "/realtime/nested/calls", Some("realtime sessions")),
        ("GET", "/v1/files", None),
        ("POST", "/v1/batches", None),
        ("POST", "/v1/messages/batches", None),
    ] {
        assert_eq!(gateway.request(method, path, None, None).status, 401, "{path}");
        let r = request_with(gateway.addr, method, path, &auth, Some("not JSON"));
        assert_eq!(r.status, 501, "{path}: {}", r.body);
        assert_eq!(header(&r, "x-should-retry"), Some("false"));
        assert!(header(&r, "x-request-id").is_some() && header(&r, "request-id").is_none());
        let error = &r.json()["error"];
        assert_eq!(error["code"], "not_supported");
        match feature {
            Some(feature) => {
                let message = error["message"].as_str().unwrap();
                assert!(message.starts_with(feature) && message.contains("Claude and Codex CLIs"), "{message}");
            }
            None => assert_eq!(error["message"], "not available yet"),
        }
    }
    assert_eq!(gateway.request("GET", "/v1/realtimes", None, None).status, 404);
    assert!(gateway.records().is_empty());
}

#[test]
fn chat_chunks_and_anthropic_starts_look_like_the_services() {
    let gateway = Gateway::start(
        script(json!([{"when": "Say hello", "steps": [{"text": "Hello"}]},
            {"when": "fail", "steps": [{"text": "partial"}, {"error": "x"}]}])),
        &[],
        None,
    );
    let body = json!({"model": "haiku", "stream": true, "stream_options": {"include_usage": true},
        "messages": [user("Say hello")]});
    let resp = gateway.chat(None, &body);
    let chunks: Vec<Value> = resp
        .body
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|d| *d != "[DONE]")
        .map(|d| serde_json::from_str(d).unwrap())
        .collect();
    assert_eq!(chunks[0]["choices"][0]["delta"], json!({"role": "assistant", "content": "", "refusal": null}));
    assert!(chunks.iter().all(|c| c["system_fingerprint"] == chunks[0]["system_fingerprint"]));
    // The headers OpenAI's answers carry, on a stream as its own are.
    assert_eq!(header(&resp, "content-type"), Some("text/event-stream; charset=utf-8"));
    assert_eq!(header(&resp, "openai-version"), Some("2020-10-01"));
    assert!(header(&resp, "openai-processing-ms").is_some_and(|ms| ms.parse::<u64>().is_ok()));
    assert!(header(&resp, "x-request-id").is_some());
    assert!(chunks[0]["system_fingerprint"].as_str().is_some_and(|mark| mark.starts_with("fp_")));
    for c in &chunks[..chunks.len() - 1] {
        assert!(c.as_object().unwrap().contains_key("usage") && c["usage"].is_null(), "{c}");
    }
    assert!(chunks.last().unwrap()["usage"]["prompt_tokens"].as_u64().is_some());
    // Anthropic's message_start carries the CLI's own input and cache usage.
    let resp = messages(
        gateway.addr,
        None,
        &json!({"model": "haiku", "max_tokens": 100, "stream": true, "messages": [user("Say hello")]}),
    );
    assert_eq!(header(&resp, "content-type"), Some("text/event-stream; charset=utf-8"));
    assert!(header(&resp, "openai-version").is_none() && header(&resp, "request-id").is_some());
    let first = resp.body.lines().find_map(|l| l.strip_prefix("data: ")).unwrap();
    let start: Value = serde_json::from_str(first).unwrap();
    assert_eq!(start["type"], "message_start");
    // A message's fields that say nothing here are there all the same, as from the service.
    let message = start["message"].as_object().unwrap();
    assert!(message.contains_key("stop_details") && message.contains_key("container"), "{start}");
    let ended = resp.body.lines().filter_map(|l| l.strip_prefix("data: ")).find(|d| d.contains("message_delta"));
    let ended: Value = serde_json::from_str(ended.unwrap()).unwrap();
    assert_eq!(
        ended["delta"],
        json!({"stop_reason": "end_turn", "stop_sequence": null, "stop_details": null,
        "container": null})
    );
    assert_eq!(ended["usage"]["output_tokens_details"], json!({"thinking_tokens": 4}));
    assert_eq!(start["message"]["usage"]["input_tokens"], 20);
    assert_eq!(start["message"]["usage"]["cache_read_input_tokens"], 3400);
    assert_eq!(start["message"]["usage"]["service_tier"], "standard");
    assert_eq!(
        start["message"]["usage"]["cache_creation"],
        json!({"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 3})
    );
    // A Responses stream that fails ends with response.failed after the error.
    let failed = responses(&gateway, None, &json!({"model": "haiku", "input": "fail", "stream": true}));
    let names: Vec<String> = read_events(&failed.body).into_iter().map(|(n, _)| n).collect();
    assert_eq!(&names[names.len() - 2..], ["error", "response.failed"]);
    let events = read_events(&failed.body);
    let last = &events.last().unwrap().1;
    assert_eq!(last["response"]["status"], "failed");
    gateway.assert_no_cli_left();
}

/// Claude Code's tool search (seen with Claude Code 2.1.333): the model calls `ToolSearch`, the
/// result is a `tool_reference` block naming the tool that was found, and the same request
/// offers that tool for the first time. The gateway answered 400 to the block, three times,
/// until Claude Code gave its tool search up. Now the result is read, and since the request
/// offers other tools than the waiting run began with, it goes on in a fresh run that has them.
#[test]
fn a_follow_up_that_offers_other_tools_starts_a_fresh_run_with_them() {
    let steps = json!([{"tools": [{"name": "ToolSearch", "input": {"query": "select:WebFetch"}}]}, {"echo": true}]);
    let gateway = Gateway::start(script(json!([{"when": "Load it", "steps": steps}])), &[], None);
    let search = json!({"name": "ToolSearch", "description": "Finds tools.", "input_schema": {"type": "object"}});
    let fetch = json!({"name": "WebFetch", "description": "Fetches.", "input_schema": {"type": "object"},
        "defer_loading": true});
    let ask = |messages: &Value, tools: Value| {
        messages_request(&gateway, &json!({"model": "haiku", "max_tokens": 100, "messages": messages, "tools": tools}))
    };
    let first = json!([{"role": "user", "content": "Load it"}]);
    let call_of =
        |v: &Value| v["content"].as_array().unwrap().iter().find(|b| b["type"] == "tool_use").unwrap().clone();
    let reference = json!([{"type": "tool_reference", "tool_name": "WebFetch"}]);
    let with_result = |call: &Value| {
        let mut all = first.as_array().unwrap().clone();
        all.push(json!({"role": "assistant", "content": [call]}));
        all.push(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": call["id"], "content": reference}]}));
        Value::Array(all)
    };
    // The same tools: the waiting run goes on, and the reference is a result without text.
    let call = call_of(&ask(&first, json!([search])).json());
    let same = ask(&with_result(&call), json!([search]));
    assert_eq!(same.status, 200, "{}", same.body);
    assert_eq!(same.json()["content"][0]["text"], "ToolSearch=;");
    assert_eq!(gateway.records().len(), 1, "the same run was continued");
    // Another tool beside it: a fresh run, which is offered both and has the conversation.
    let call = call_of(&ask(&first, json!([search])).json());
    let more = ask(&with_result(&call), json!([search, fetch]));
    assert_eq!(more.status, 200, "{}", more.body);
    let records = gateway.wait_records(3);
    let fresh = records.iter().find(|r| r["tools"] == json!(["ToolSearch", "WebFetch"])).expect("a run with both");
    assert!(fresh["prompt"].as_str().unwrap().contains("<tool_result id=\""), "{fresh}");
    // That run waits in its turn; its results, with the tools it has, continue it.
    let last = ask(&with_result(&call_of(&more.json())), json!([search, fetch]));
    assert_eq!(last.json()["content"][0]["text"], "ToolSearch=;", "{}", last.body);
    assert_eq!(gateway.records().len(), 3);
    gateway.assert_no_cli_left();
    let ended = "run ended: a new request replaced the run waiting for tool results";
    assert_eq!(gateway.log().matches(ended).count(), 1);
}

#[test]
fn long_tool_names_and_tool_result_images_reach_the_cli() {
    let long = format!("tool_{}", "n".repeat(59));
    assert_eq!(long.len(), 64);
    let steps = json!([{"tools": [{"name": long, "input": {}}]}, {"echo": true}]);
    let gateway = Gateway::start(script(json!([{"when": "Use it", "steps": steps}])), &[], None);
    let tools = json!([{"name": long, "description": "A tool.", "input_schema": {"type": "object"}}]);
    let first = json!([{"role": "user", "content": "Use it"}]);
    let resp =
        messages(gateway.addr, None, &json!({"model": "haiku", "max_tokens": 100, "messages": first, "tools": tools}));
    let v = resp.json();
    assert_eq!(v["stop_reason"], "tool_use", "{v}");
    let call = v["content"].as_array().unwrap().iter().find(|b| b["type"] == "tool_use").unwrap().clone();
    // The client gets its own name back; the CLI knew the tool by a shorter alias.
    assert_eq!(call["name"], long.as_str());
    let record = &gateway.wait_records(1)[0];
    let listed = record["tools"][0].as_str().unwrap();
    assert!(listed.len() <= 63 && listed.starts_with(&long[..54]), "{listed}");
    let mut all = first.as_array().unwrap().clone();
    all.push(json!({"role": "assistant", "content": [call.clone()]}));
    all.push(json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": call["id"], "content": [
        {"type": "text", "text": "a picture"},
        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}]}]}));
    let resp =
        messages(gateway.addr, None, &json!({"model": "haiku", "max_tokens": 100, "messages": all, "tools": tools}));
    assert_eq!(resp.status, 200, "{}", resp.body);
    let record = &gateway.wait_records(1)[0];
    assert_eq!(record["calls"][0]["content_types"], json!(["text", "image"]));
    gateway.assert_no_cli_left();
}

#[test]
fn request_bodies_share_a_bounded_budget() {
    // One body of at most 1000 bytes per run and one more: room for two at once.
    let gateway = Gateway::start(plain_script(), &["--max-body", "1000", "--max-runs", "1"], None);
    let held = |n: usize| {
        let mut s = std::net::TcpStream::connect(gateway.addr).unwrap();
        let head = format!("POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {n}\r\n\r\n{{");
        std::io::Write::write_all(&mut s, head.as_bytes()).unwrap();
        s
    };
    let a = held(1000);
    let b = held(1000);
    std::thread::sleep(Duration::from_millis(300));
    let third = gateway.chat(None, &json!({"model": "haiku", "messages": [user("x")]}));
    assert_eq!(third.status, 429);
    drop(a);
    drop(b);
    let start = Instant::now();
    loop {
        if gateway.chat(None, &json!({"model": "haiku", "messages": [user("Say hello")]})).status == 200 {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "the budget never came back");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// A client that offers no tools and has the model write its tool calls as text (the ReAct
/// form, `Action:` and `Action Input:` with a JSON object) gets that text back exactly as the
/// CLI gave it, whole and streamed, several KB of it: nothing is read as a tool call, trimmed,
/// re-encoded or cut at a line start, and each piece of the stream is a piece the CLI wrote.
#[test]
fn a_tool_call_written_as_text_is_passed_on_unchanged() {
    let todos: Vec<Value> = (1..=40)
        .map(|i| {
            json!({"content": format!("Step {i}: study how the client looks, \"quoted\" \\ and – ümlaut 日本語"),
                "activeForm": format!("Doing step {i}"), "status": "in_progress"})
        })
        .collect();
    let input = json!({ "todos": todos }).to_string();
    assert!(input.len() > 4000);
    let cut = (input.len() / 3..).find(|i| input.is_char_boundary(*i)).unwrap();
    let (first, second) = input.split_at(cut);
    let parts = [
        "I'll study the client first.  \n\nThought: plan.\nAct",
        "ion: build_checklist\nAction",
        " Input: ",
        first,
        second,
        "\n\n```json\n{\"a\": 1}\n```\n<tool_call>{\"name\": \"x\"}</tool_call>\nObservation:   \n",
    ];
    let answer = parts.concat();
    let steps: Vec<Value> = parts.iter().map(|p| json!({ "text": p })).collect();
    let gateway = Gateway::start(script(json!([{"when": "Clone the client", "steps": steps}])), &[], None);
    let earlier = "Thought: start.\nAction: build_checklist\nAction Input: {\"todos\": []}";
    let messages = json!([
        {"role": "system", "content": "Use the format Thought / Action / Action Input."},
        user("Begin"),
        {"role": "assistant", "content": earlier},
        user("Observation: saved. Clone the client"),
    ]);

    let whole = gateway.chat(None, &json!({"model": "haiku", "messages": messages}));
    assert_eq!(whole.status, 200, "{}", whole.body);
    let v = whole.json();
    assert_eq!(v["choices"][0]["message"]["content"].as_str(), Some(answer.as_str()));
    assert_eq!(v["choices"][0]["finish_reason"], "stop");
    assert!(v["choices"][0]["message"].get("tool_calls").is_none());

    let streamed = gateway.chat(None, &json!({"model": "haiku", "stream": true, "messages": messages}));
    assert_eq!(streamed.status, 200);
    let s = read_sse(&streamed.body);
    assert_eq!(s.text, answer);
    assert_eq!(s.finish.as_deref(), Some("stop"));
    assert!(s.done && s.error.is_none() && s.calls.is_empty());
    // Every piece of the stream lies inside one piece the CLI wrote (the fake writes each
    // text in two halves): the gateway joins and splits nothing.
    let pieces: Vec<String> = streamed
        .body
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|d| *d != "[DONE]")
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .filter_map(|v| v["choices"][0]["delta"]["content"].as_str().map(str::to_owned))
        .filter(|t| !t.is_empty())
        .collect();
    assert_eq!(pieces.len(), parts.len() * 2, "{pieces:?}");
    assert!(pieces.iter().all(|piece| parts.iter().any(|part| part.contains(piece.as_str()))));

    // The earlier turn written in that form reached the CLI as it was, as fenced data.
    let records = gateway.wait_records(2);
    for r in &records {
        let prompt = r["prompt"].as_str().unwrap();
        assert!(prompt.contains(earlier), "{prompt}");
        assert!(prompt.contains("<assistant k=\""), "{prompt}");
        assert!(prompt.ends_with("The user now says:\nObservation: saved. Clone the client"), "{prompt}");
        let args: Vec<&str> = r["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
        assert!(!args.contains(&"--mcp-config"), "no tools were offered: {args:?}");
    }
    gateway.assert_no_cli_left();
}

/// The ReAct stop: a client that parses `Action:` / `Action Input:` itself sends
/// `stop: ["Observation:"]` so that the model cannot go on to invent the tool's result. The
/// answer ends exactly before the stop string, with the line break that stood there, whether the
/// stop string came in one piece or across pieces of the CLI's stream, on the chat and the
/// completions route, whole and streamed, and `finish_reason` is `stop`. Without a stop list the
/// answer's last line and its line break (or the lack of one) are passed on as they are.
#[test]
fn the_react_stop_cuts_before_the_invented_observation() {
    let action = "Thought: look.\nAction: core_evidence_browse\nAction Input: {\"source\": {\"kind\": \"saved\"}, \"show\": {\"offset\": 3, \"limit\": 4}}";
    let with_break = format!("{action}\n");
    let gateway = Gateway::start(
        script(json!([
            // The stop string is split between two texts (and the fake halves each text again).
            {"when": "Split it", "steps": [{"text": with_break}, {"text": "Obser"}, {"text": "vation: invented rows\nThought: more"},
                {"hang_ms": 20000}]},
            {"when": "In one", "steps": [{"text": format!("{with_break}Observation: invented rows\nThought: more")}, {"hang_ms": 20000}]},
            // A word that only begins like the stop string is not cut and not lost.
            {"when": "Near miss", "steps": [{"text": format!("{with_break}Observ")}, {"text": "ed nothing.\n"}]},
            {"when": "Ends bare", "steps": [{"text": action}]},
            {"when": "Ends with a break", "steps": [{"text": with_break}]},
        ])),
        &[],
        None,
    );
    let chat = |ask: &str, stream: bool, stop: Value| {
        let mut body = json!({"model": "haiku", "stream": stream, "messages": [user(ask)]});
        if !stop.is_null() {
            body["stop"] = stop;
        }
        let resp = gateway.chat(None, &body);
        assert_eq!(resp.status, 200, "{}", resp.body);
        if stream {
            let s = read_sse(&resp.body);
            assert!(s.done && s.error.is_none() && s.calls.is_empty());
            (s.text, s.finish.unwrap_or_default())
        } else {
            let v = resp.json();
            let choice = &v["choices"][0];
            (
                choice["message"]["content"].as_str().unwrap().to_string(),
                choice["finish_reason"].as_str().unwrap().to_string(),
            )
        }
    };
    for stream in [false, true] {
        for ask in ["Split it", "In one"] {
            for stop in [json!(["Observation:"]), json!("Observation:"), json!(["\nObservation:", "Observation:"])] {
                let (text, finish) = chat(ask, stream, stop.clone());
                // The earliest stop wins: with "\nObservation:" in the list the line break goes too.
                let want = if stop.as_array().is_some_and(|l| l.len() == 2) { action } else { with_break.as_str() };
                assert_eq!((text.as_str(), finish.as_str()), (want, "stop"), "{ask} stream={stream} stop={stop}");
            }
        }
        let (text, finish) = chat("Near miss", stream, json!(["Observation:"]));
        assert_eq!((text, finish.as_str()), (format!("{with_break}Observed nothing.\n"), "stop"));
        // No stop list: the last line as the model ended it.
        assert_eq!(chat("Ends bare", stream, Value::Null).0, action);
        assert_eq!(chat("Ends with a break", stream, Value::Null).0, with_break);
        assert_eq!(chat("Ends with a break", stream, json!(["Observation:"])).0, with_break);
    }

    // The completions route takes the same stop list.
    for stream in [false, true] {
        let body = json!({"model": "haiku", "prompt": "Split it", "stream": stream, "stop": ["Observation:"]});
        let resp = gateway.request("POST", "/v1/completions", None, Some(&body.to_string()));
        assert_eq!(resp.status, 200, "{}", resp.body);
        let chunks: Vec<Value> = if stream {
            let data = resp.body.lines().filter_map(|l| l.strip_prefix("data: ")).filter(|d| *d != "[DONE]");
            data.map(|d| serde_json::from_str(d).unwrap()).collect()
        } else {
            vec![resp.json()]
        };
        let text: String = chunks.iter().filter_map(|c| c["choices"][0]["text"].as_str()).collect();
        assert_eq!(text, with_break, "stream={stream}");
        assert!(chunks.iter().any(|c| c["choices"][0]["finish_reason"] == "stop"));
    }
    // Every run that was cut was ended, though its CLI was still writing.
    gateway.assert_no_cli_left();
}

/// The note about the client's machine (`--client-note`, on by default): a request that offers
/// tools gets the gateway's one fixed paragraph at the end of its system prompt, after the
/// client's own; a request without tools (or with `tool_choice: "none"`) gets nothing; with the
/// flag off, or switched off while the gateway runs, nobody gets it. The paragraph is the
/// gateway's own and is not counted against `--max-system`, which bounds what the client sent.
#[test]
fn requests_with_tools_are_told_that_the_tools_run_on_the_clients_machine() {
    let note = model_gateway::openai::CLIENT_NOTE;
    assert!(note.contains("not the user's machine") && note.contains("find out first"));
    let scenarios = script(json!([{"when": "Note", "steps": [{"text": "ok"}]}]));
    let system_of = |gateway: &Gateway, n: usize, marker: &str| {
        let records = gateway.wait_records(n);
        let found = records.iter().find(|r| r["prompt"].as_str().is_some_and(|p| p.contains(marker)));
        found.unwrap_or_else(|| panic!("no run for {marker}"))["system"].clone()
    };
    let ask = |gateway: &Gateway, marker: &str, system: Option<&str>, with_tools: bool| {
        let mut messages = vec![user(&format!("Note {marker}"))];
        if let Some(system) = system {
            messages.insert(0, json!({"role": "system", "content": system}));
        }
        let mut body = json!({"model": "haiku", "messages": messages});
        if with_tools {
            body["tools"] = tools();
        }
        gateway.chat(None, &body)
    };

    // On by default. The client's system prompt is exactly at the limit: the note is not counted.
    let state = unique_dir().join("state");
    let gateway =
        Gateway::start(scenarios.clone(), &["--max-system", "9", "--state-dir", state.to_str().unwrap()], None);
    assert_eq!(ask(&gateway, "one", Some("Be brief."), true).status, 200);
    assert_eq!(system_of(&gateway, 1, "Note one"), json!(format!("Be brief.\n\n{note}")));
    assert_eq!(ask(&gateway, "two", None, true).status, 200);
    assert_eq!(system_of(&gateway, 2, "Note two"), json!(note));
    // Without tools there is nothing to run on a client: no note, and no system prompt at all
    // when the client sent none.
    assert_eq!(ask(&gateway, "three", Some("Be brief."), false).status, 200);
    assert_eq!(system_of(&gateway, 3, "Note three"), json!("Be brief."));
    assert_eq!(ask(&gateway, "four", None, false).status, 200);
    assert_eq!(system_of(&gateway, 4, "Note four"), Value::Null);
    let none = json!({"model": "haiku", "tool_choice": "none", "tools": tools(),
        "messages": [{"role": "system", "content": "Be brief."}, user("Note five")]});
    assert_eq!(gateway.chat(None, &none).status, 200);
    assert_eq!(system_of(&gateway, 5, "Note five"), json!("Be brief."));
    // The Messages route is the same machinery.
    let anthropic = json!({"model": "haiku", "max_tokens": 100, "system": "Be brief.", "messages": [user("Note six")],
        "tools": [{"name": "search_mail", "description": "Search.", "input_schema": {"type": "object"}}]});
    assert_eq!(messages(gateway.addr, None, &anthropic).status, 200);
    assert_eq!(system_of(&gateway, 6, "Note six"), json!(format!("Be brief.\n\n{note}")));
    // One byte more of the client's own is over the limit, and the numbers say what the client
    // sent (9 and 10 bytes), not what the gateway added.
    let over = ask(&gateway, "seven", Some("Be brief!!"), true);
    assert_eq!(over.status, 400, "{}", over.body);
    assert!(over.body.contains("the system prompt is 10 bytes, more than the 9 allowed"), "{}", over.body);
    let start = Instant::now();
    while !gateway.log().contains("tools=2 images=0 stream=no msgs=2 sys=9 fmt=no") {
        assert!(start.elapsed() < Duration::from_secs(10), "{}", gateway.log());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!gateway.log().contains("Environment section"), "the note is not in the log");

    // Switched off while the gateway runs: the next run has none; switched on again, it is back.
    let admin = model_gateway::admin::Client::new(&state).unwrap();
    assert_eq!(admin.call(json!({"cmd": "status"})).unwrap()["limits"]["client-note"], true);
    admin.call(json!({"cmd": "set", "name": "client-note", "value": "off"})).unwrap();
    assert_eq!(admin.call(json!({"cmd": "status"})).unwrap()["limits"]["client-note"], false);
    assert_eq!(ask(&gateway, "eight", Some("Be brief."), true).status, 200);
    assert_eq!(system_of(&gateway, 7, "Note eight"), json!("Be brief."));
    assert!(admin.call(json!({"cmd": "set", "name": "client-note", "value": "sometimes"})).is_err());
    admin.call(json!({"cmd": "set", "name": "client-note", "value": "on"})).unwrap();
    assert_eq!(ask(&gateway, "nine", Some("Be brief."), true).status, 200);
    assert_eq!(system_of(&gateway, 8, "Note nine"), json!(format!("Be brief.\n\n{note}")));
    gateway.stop();

    // Off from the start.
    let off_state = unique_dir().join("state");
    let off = Gateway::start(scenarios, &["--client-note", "off", "--state-dir", off_state.to_str().unwrap()], None);
    assert_eq!(ask(&off, "ten", Some("Be brief."), true).status, 200);
    assert_eq!(system_of(&off, 1, "Note ten"), json!("Be brief."));
    assert_eq!(ask(&off, "eleven", None, true).status, 200);
    assert_eq!(system_of(&off, 2, "Note eleven"), Value::Null);
    let (code, said) = start_fails(&["--client-note", "perhaps"], None);
    assert!(code != Some(0) && said.contains("--client-note is on or off"), "{said}");
}

/// What a route's request for `marker` looks like, with `extra` laid over it.
fn thinking_request(route: &str, marker: &str, extra: &Value) -> (&'static str, Value) {
    let (path, mut body) = match route {
        "chat" => ("/v1/chat/completions", json!({"model": "haiku", "messages": [user(marker)]})),
        "messages" => ("/v1/messages", json!({"model": "haiku", "max_tokens": 64, "messages": [user(marker)]})),
        "responses" => ("/v1/responses", json!({"model": "haiku", "input": marker})),
        _ => ("/v1/completions", json!({"model": "haiku", "prompt": marker})),
    };
    for (name, value) in extra.as_object().into_iter().flatten() {
        body[name.as_str()] = value.clone();
    }
    (path, body)
}

/// Sends one request on `route` and gives what the CLI it started had in `MAX_THINKING_TOKENS`
/// (null: the variable was not set).
fn thinking_of_a_run(gateway: &Gateway, route: &str, extra: Value) -> Value {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let marker = format!("Think {:04}", N.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
    let (path, body) = thinking_request(route, &marker, &extra);
    let resp = gateway.request("POST", path, None, Some(&body.to_string()));
    assert_eq!(resp.status, 200, "{route} {extra}: {}", resp.body);
    let start = Instant::now();
    loop {
        let records = gateway.records();
        if let Some(r) = records.iter().find(|r| r["prompt"].as_str().is_some_and(|p| p.contains(&marker))) {
            let named = r["env"].as_array().unwrap().iter().any(|e| e == "MAX_THINKING_TOKENS");
            assert_eq!(named, r["max_thinking_tokens"].is_string(), "{r}");
            return r["max_thinking_tokens"].clone();
        }
        assert!(start.elapsed() < Duration::from_secs(20), "no run for {route} {extra}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn effort_is_resolved_before_the_cli_and_echoed_on_each_route() {
    let gateway = Gateway::start(
        plain_script(),
        &["--model", "claude-opus-4-5", "--model", "future-model", "--model", "claude-opus-5-5", "--effort", "low"],
        None,
    );
    let list = gateway.request("GET", "/v1/models", None, None).json();
    for (id, default, levels, thinking) in [
        ("claude-opus-4-5", json!("high"), json!(["low", "medium", "high"]), true),
        ("claude-opus-5-5", json!("medium"), json!(["low", "medium", "high", "xhigh", "max"]), true),
        ("future-model", Value::Null, json!([]), false),
    ] {
        let item = gateway.request("GET", &format!("/v1/models/{id}"), None, None).json();
        assert!(list["data"].as_array().unwrap().contains(&item));
        assert_eq!(item.get("default_effort"), Some(&default));
        assert_eq!(item["efforts"], levels);
        assert_eq!(item["thinking"], thinking);
        assert_eq!(item["gateway_provider"], "Claude");
        assert_eq!(item["capabilities"]["image_input"]["supported"], true);
    }
    let mut n = 0;
    for route in ["messages", "chat", "responses"] {
        for stream in [false, true] {
            for (id, asked, used) in [
                ("claude-opus-4-5", None, "high"),
                ("claude-opus-5-5", None, "medium"),
                ("claude-opus-4-5", Some("low"), "low"),
                ("claude-opus-4-5", Some("max"), "high"),
                ("claude-opus-4-5", Some("none"), "none"),
                ("future-model", None, "default"),
            ] {
                let marker = format!("Say hello #{n}.");
                let (path, mut body) = thinking_request(route, &marker, &json!({"model":id,"stream":stream}));
                if let Some(word) = asked {
                    match route {
                        "messages" if word == "none" => body["thinking"] = json!({"type":"disabled"}),
                        "messages" => body["output_config"] = json!({"effort":word}),
                        "chat" => body["reasoning_effort"] = json!(word),
                        _ => body["reasoning"] = json!({"effort":word}),
                    }
                }
                let r = gateway.request("POST", path, None, Some(&body.to_string()));
                assert_eq!(r.status, 200, "{}", r.body);
                assert_eq!(header(&r, "x-effort-used"), Some(used), "{body}");
                n += 1;
                let runs = gateway.wait_records(n);
                let run = runs.iter().find(|r| r["prompt"].as_str().is_some_and(|s| s.contains(&marker))).unwrap();
                let arg =
                    run["args"].as_array().unwrap().windows(2).find(|w| w[0] == "--effort").and_then(|w| w[1].as_str());
                assert_eq!(arg, (!matches!(used, "none" | "default")).then_some(used), "{body}");
                assert_eq!(run["max_thinking_tokens"].as_str(), (used == "none").then_some("0"), "{body}");
            }
        }
    }
}

#[test]
fn effort_uses_the_routed_provider_and_only_logs_validated_mapping_fields() {
    let mut args = codex_args().to_vec();
    args.extend(agy_args());
    args.extend([
        "--model",
        "claude-opus-5-6",
        "--codex-model",
        "gpt-6.2-sol",
        "--agy-model",
        "claude-opus-5-5",
        "--agy-model",
        "gemini-4-neon-high",
    ]);
    let gateway = Gateway::start(plain_script(), &args, None);
    let get = |id: &str| gateway.request("GET", &format!("/v1/models/{id}"), None, None).json();
    assert_eq!(get("gpt-6.2-sol")["default_effort"], "low");
    assert_eq!(get("claude-opus-5-6")["default_effort"], "medium");
    assert_eq!(get("gpt-6.2-sol")["efforts"], json!(["low", "medium", "high"]));
    assert_eq!(get("gemini-4-neon-high")["default_effort"], "high");
    assert_eq!(get("claude-opus-5-5")["efforts"], json!(["low", "medium", "high"]));
    assert_eq!(get("claude-opus-5-5")["gateway_provider"], "Antigravity");
    assert_eq!(get("claude-opus-5-5")["capabilities"]["image_input"]["supported"], true);
    for id in ["gpt-6.2-sol", "claude-opus-5-6"] {
        let r = gateway.chat(None, &json!({"model":id,"reasoning_effort":"none","messages":[user("Say hello")]}));
        assert_eq!(r.status, 400);
        assert_eq!(header(&r, "x-effort-used"), None);
    }
    for (n, (id, asked, used)) in [
        ("gpt-6.2-sol", None, "low"),
        ("gpt-6.2-sol", Some("max"), "high"),
        ("claude-opus-5-5", Some("xhigh"), "high"),
        ("gemini-4-neon", Some("max"), "xhigh"),
        ("gemini-4-neon", None, "default"),
        ("gemini-4-neon", Some("none"), "none"),
    ]
    .into_iter()
    .enumerate()
    {
        let marker = format!("Say hello #{n}.");
        let r = gateway.chat(None, &json!({"model":id,"reasoning_effort":asked,"messages":[user(&marker)]}));
        assert_eq!(r.status, 200, "{}", r.body);
        assert_eq!(header(&r, "x-effort-used"), Some(used));
        let rows = gateway.wait_records(n + 1);
        let run = rows.iter().find(|r| r["prompt"].as_str().is_some_and(|s| s.contains(&marker))).unwrap();
        let args = run["args"].as_array().unwrap();
        if id.starts_with("gpt") {
            assert!(args.contains(&json!(format!("model_reasoning_effort=\"{used}\""))));
        } else {
            assert_eq!(
                args.windows(2).find(|w| w[0] == "--effort").and_then(|w| w[1].as_str()),
                (used != "default").then_some(used)
            );
        }
    }
    let log = gateway.log();
    assert!(log.contains("debug effort model=claude-opus-5-5 asked=xhigh used=high"), "{log}");
    assert!(!log.contains("Say hello"));
}

/// Missing and low effort leave Claude thinking available; only explicit off disables it.
#[test]
fn thinking_follows_the_request_on_every_route() {
    let scenarios = script(json!([{"when": "Think", "steps": [{"text": "ok"}]}]));
    let (off, unset) = (json!("0"), Value::Null);
    let state = unique_dir().join("state");
    let gateway = Gateway::start(scenarios.clone(), &["--state-dir", state.to_str().unwrap()], None);
    let run = |route: &str, extra: Value| thinking_of_a_run(&gateway, route, extra);

    // A request that says nothing about thinking or effort leaves the CLI enabled.
    for route in ["chat", "messages", "responses", "completions"] {
        assert_eq!(run(route, json!({})), unset, "{route}");
    }
    for (level, expected) in
        [("none", &off), ("off", &off), ("minimal", &unset), ("low", &unset), ("medium", &unset), ("max", &unset)]
    {
        assert_eq!(&run("chat", json!({"reasoning_effort": level})), expected, "chat {level}");
        assert_eq!(&run("responses", json!({"reasoning": {"effort": level}})), expected, "responses {level}");
    }
    for (level, expected) in [("low", &unset), ("medium", &unset), ("high", &unset), ("xhigh", &unset)] {
        assert_eq!(&run("messages", json!({"output_config": {"effort": level}})), expected, "messages {level}");
    }
    // The Messages API's `thinking`: enabled (its budget is passed on) and adaptive ask, disabled
    // never does, and it counts before an effort. What cannot be read is taken as asking.
    let thinking = |value: Value| run("messages", json!({"thinking": value}));
    assert_eq!(thinking(json!({"type": "enabled", "budget_tokens": 2048})), json!("2048"));
    assert_eq!(thinking(json!({"type": "enabled"})), unset);
    assert_eq!(thinking(json!({"type": "enabled", "budget_tokens": 0})), unset);
    assert_eq!(thinking(json!({"type": "enabled", "budget_tokens": 5_000_000_000u64})), unset);
    assert_eq!(thinking(json!({"type": "enabled", "budget_tokens": "many"})), unset);
    assert_eq!(thinking(json!({"type": "adaptive"})), unset);
    assert_eq!(thinking(json!({"type": "disabled"})), off);
    assert_eq!(thinking(json!({"type": "something-new"})), unset);
    assert_eq!(thinking(json!("yes")), unset);
    assert_eq!(thinking(Value::Null), unset);
    let both = |kind: &str, level: &str| {
        run("messages", json!({"thinking": {"type": kind}, "output_config": {"effort": level}}))
    };
    assert_eq!(both("disabled", "max"), off);
    assert_eq!(both("adaptive", "low"), unset);
    // The OpenAI routes have no such field: one sent there says nothing.
    assert_eq!(run("chat", json!({"thinking": {"type": "enabled", "budget_tokens": 2048}})), unset);

    // Changed while the gateway runs: the next run follows it.
    let admin = model_gateway::admin::Client::new(&state).unwrap();
    let status = admin.call(json!({"cmd": "status"})).unwrap();
    assert_eq!(status["limits"]["thinking"], "request");
    assert!(status["live_limits"].as_array().unwrap().contains(&json!("thinking")));
    admin.call(json!({"cmd": "set", "name": "thinking", "value": "always"})).unwrap();
    assert_eq!(admin.call(json!({"cmd": "status"})).unwrap()["limits"]["thinking"], "always");
    assert_eq!(run("chat", json!({})), unset);
    assert!(admin.call(json!({"cmd": "set", "name": "thinking", "value": "never"})).is_err());
    admin.call(json!({"cmd": "set", "name": "thinking", "value": "request"})).unwrap();
    assert_eq!(run("chat", json!({})), unset);
    gateway.assert_no_cli_left();
    gateway.stop();

    // Legacy --effort cannot disable model thinking.
    let with_effort = Gateway::start(scenarios.clone(), &["--effort", "low"], None);
    for route in ["chat", "messages", "responses", "completions"] {
        assert_eq!(thinking_of_a_run(&with_effort, route, json!({})), unset, "{route}");
    }
    assert_eq!(thinking_of_a_run(&with_effort, "chat", json!({"reasoning_effort": "low"})), unset);
    assert_eq!(thinking_of_a_run(&with_effort, "messages", json!({"thinking": {"type": "disabled"}})), off);
    with_effort.stop();

    // --thinking always ignores budgets but still honors explicit off.
    let always = Gateway::start(scenarios, &["--thinking", "always"], None);
    for route in ["chat", "messages", "responses", "completions"] {
        assert_eq!(thinking_of_a_run(&always, route, json!({})), unset, "{route}");
    }
    assert_eq!(thinking_of_a_run(&always, "chat", json!({"reasoning_effort": "low"})), unset);
    assert_eq!(thinking_of_a_run(&always, "messages", json!({"thinking":{"type":"disabled"}})), off);
    assert_eq!(
        thinking_of_a_run(&always, "messages", json!({"thinking":{"type":"enabled","budget_tokens":2048}})),
        unset
    );
    always.stop();
    let (code, said) = start_fails(&["--thinking", "never"], None);
    assert!(code != Some(0) && said.contains("--thinking is request or always"), "{said}");
}

/// Without a key the gateway is for this machine's own programs: a request a web page made (it
/// carries the page's `Origin`) and one that names another host (a name pointed at this machine)
/// start nothing. With a key, both are ordinary requests.
#[test]
fn a_keyless_gateway_refuses_web_pages_and_foreign_hosts() {
    let gateway = Gateway::start(plain_script(), &["--cors-origin", "https://chat.example.org"], None);
    let body = json!({"model": "haiku", "messages": [user("Say hello")]}).to_string();
    let post = |headers: &str| request_with(gateway.addr, "POST", "/v1/chat/completions", headers, Some(&body));
    // A page's simple request: no preflight, a body of any type, the page's origin.
    let page = post("Origin: https://evil.example.com\r\n");
    assert_eq!(page.status, 403, "{}", page.body);
    assert_eq!(page.json()["error"]["message"], "this web origin may not use the gateway (see --cors-origin)");
    assert_eq!(header(&page, "x-should-retry"), Some("false"));
    assert!(!page.head.to_ascii_lowercase().contains("access-control-allow-origin"));
    assert_eq!(post("Origin: null\r\n").status, 403);
    assert_eq!(
        request_with(gateway.addr, "GET", "/v1/models", "Origin: http://evil.example.com\r\n", None).status,
        403
    );
    // A name that was pointed at this machine, with and without a port.
    for host in ["evil.example.com", "evil.example.com:18090", "192.0.2.7:18090", "localhost.evil.example.com"] {
        let rebound = post(&format!("Host: {host}\r\n"));
        assert_eq!(rebound.status, 403, "{host}");
        assert_eq!(rebound.json()["error"]["message"], "the request's Host header does not name this machine");
    }
    assert!(gateway.records().is_empty(), "nothing ran");
    // This machine's own names, a listed origin, and the health routes for anyone.
    let port = gateway.addr.port();
    for host in [format!("localhost:{port}"), "LOCALHOST".into(), format!("127.0.0.1:{port}"), "[::1]".into()] {
        assert_eq!(request_with(gateway.addr, "GET", "/v1/models", &format!("Host: {host}\r\n"), None).status, 200);
    }
    assert_eq!(request_with(gateway.addr, "GET", "/health", "Host: evil.example.com\r\n", None).status, 204);
    let listed = post("Origin: https://chat.example.org\r\n");
    assert_eq!(listed.status, 200, "{}", listed.body);
    assert_eq!(gateway.wait_records(1).len(), 1);

    // With a key the key decides, as before.
    let keyed = Gateway::start(plain_script(), &[], Some(KEY));
    let headers =
        format!("Host: gateway.example.org\r\nOrigin: https://evil.example.com\r\nAuthorization: Bearer {KEY}\r\n");
    assert_eq!(request_with(keyed.addr, "GET", "/v1/models", &headers, None).status, 200);
}

/// The tool endpoint has room for the calls every run may hold: connections that sit on it (as
/// the held calls of other runs do, more than the 64 the listener once took in all) do not keep
/// a new run's CLI from reaching it.
#[test]
fn held_connections_on_the_tool_endpoint_do_not_shut_out_a_run() {
    let gateway = tool_gateway(&[]);
    let log = gateway.log();
    let port = log.split("tool endpoint on 127.0.0.1:").nth(1).and_then(|rest| rest.split(' ').next()).unwrap();
    let endpoint: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let held: Vec<std::net::TcpStream> = (0..100).map(|_| std::net::TcpStream::connect(endpoint).unwrap()).collect();
    std::thread::sleep(Duration::from_millis(300));
    let first = vec![user("Find my invoices")];
    let resp = gateway.chat(None, &json!({"model": "haiku", "messages": first, "tools": tools()}));
    assert_eq!(resp.status, 200, "{}", resp.body);
    let calls = calls_of_whole(&resp.json());
    assert_eq!(calls.len(), 2, "{}", resp.body);
    let resp = gateway.chat(None, &follow_up(&first, &calls, &[(0, "2 invoices"), (1, "Inbox")], false));
    assert_eq!(resp.json()["choices"][0]["message"]["content"], "search_mail=2 invoices;list_folders=Inbox;");
    assert_eq!(gateway.records()[0]["handshake"], json!([200, 200, 202, 405]));
    drop(held);
    gateway.assert_no_cli_left();
}

/// A body that is small in bytes and huge once parsed (nothing but short values) is refused
/// with its numbers before anything is built from it.
#[test]
fn a_body_of_many_short_values_gets_413() {
    let gateway = Gateway::start(plain_script(), &["--max-body", "25165824"], None);
    let body = format!(
        r#"{{"model":"haiku","messages":[{{"role":"user","content":"Say hello"}}],"x":[{}0]}}"#,
        "0,".repeat(250_000)
    );
    for path in
        ["/v1/chat/completions", "/v1/messages", "/v1/responses", "/v1/completions", "/v1/messages/count_tokens"]
    {
        let resp = gateway.request("POST", path, None, Some(&body));
        assert_eq!(resp.status, 413, "{path}: {}", resp.body);
        assert!(resp.body.contains("more than the 196608 a request may hold (--max-body)"), "{}", resp.body);
        assert_eq!(header(&resp, "x-should-retry"), Some("false"));
    }
    assert!(gateway.log().contains("refused: the request's JSON holds about 250"), "{}", gateway.log());
    assert!(gateway.records().is_empty());
    assert_eq!(gateway.chat(None, &json!({"model": "haiku", "messages": [user("Say hello")]})).status, 200);
}

/// A run the operator cancels tells its client so, whole or streamed, in a sentence of its own
/// that is not to be retried: an SDK that retried would start the run again.
#[test]
fn a_cancelled_run_says_so_and_is_not_to_be_retried() {
    let steps = json!([{"text": "busy"}, {"hang_ms": 30000}]);
    let gateway = Gateway::start(script(json!([{"when": "hang", "steps": steps}])), &[], None);
    let admin = model_gateway::admin::Client::new(&gateway.dir.join("state")).unwrap();
    let cancel_the_run = || {
        let start = Instant::now();
        loop {
            let status = admin.call(json!({"cmd": "status"})).unwrap();
            if let Some(id) = status["runs"][0]["id"].as_str() {
                // A moment later, so that an answer has most likely begun.
                std::thread::sleep(Duration::from_millis(300));
                admin.call(json!({"cmd": "cancel", "run": id})).unwrap();
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "no run");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let sentence = "the run was cancelled by the operator";
    std::thread::scope(|scope| {
        let whole = scope.spawn(|| gateway.chat(None, &json!({"model": "haiku", "messages": [user("hang")]})));
        cancel_the_run();
        let whole = whole.join().unwrap();
        assert_eq!(whole.status, 502, "{}", whole.body);
        assert_eq!(whole.json()["error"]["message"], sentence);
        assert_eq!(header(&whole, "x-should-retry"), Some("false"));
    });
    gateway.assert_no_cli_left();
    let body = json!({"model": "haiku", "max_tokens": 100, "messages": [user("hang")]});
    std::thread::scope(|scope| {
        let whole = scope.spawn(|| messages(gateway.addr, None, &body));
        cancel_the_run();
        let whole = whole.join().unwrap();
        assert_eq!((whole.status, header(&whole, "x-should-retry")), (502, Some("false")), "{}", whole.body);
        assert_eq!(whole.json()["error"], json!({"type": "api_error", "message": sentence}));
    });
    gateway.assert_no_cli_left();
    let body = json!({"model": "haiku", "stream": true, "messages": [user("hang")]});
    std::thread::scope(|scope| {
        let streamed = scope.spawn(|| gateway.chat(None, &body));
        cancel_the_run();
        let streamed = read_sse(&streamed.join().unwrap().body);
        assert_eq!(streamed.error.as_deref(), Some(sentence));
    });
    // Three runs in all, each ended by the cancel: nothing was started again.
    let start = Instant::now();
    while gateway.log().matches("run ended: cancelled by the operator").count() < 3 {
        assert!(start.elapsed() < Duration::from_secs(15), "{}", gateway.log());
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(gateway.log().matches("run ended:").count(), 3, "{}", gateway.log());
    assert_eq!(admin.call(json!({"cmd": "status"})).unwrap()["runs"], json!([]));
}

/// `followup-timeout` changed while the gateway runs reaches the CLI of the next run: its own
/// limit for a tool call stays 15 s above the gateway's, so a longer wait is not cut by the CLI.
#[test]
fn a_followup_timeout_changed_while_running_reaches_the_next_cli() {
    let gateway = Gateway::start(plain_script(), &["--followup-timeout", "100"], None);
    let hello = json!({"model": "haiku", "messages": [user("Say hello")]});
    let timeouts = |gateway: &Gateway| {
        let mut seen: Vec<String> =
            gateway.records().iter().map(|r| r["mcp_tool_timeout"].as_str().unwrap().to_string()).collect();
        seen.sort();
        seen
    };
    assert_eq!(gateway.chat(None, &hello).status, 200);
    gateway.assert_no_cli_left();
    assert_eq!(timeouts(&gateway), ["115000"]);
    let admin = model_gateway::admin::Client::new(&gateway.dir.join("state")).unwrap();
    admin.call(json!({"cmd": "set", "name": "followup-timeout", "value": "7200"})).unwrap();
    assert_eq!(gateway.chat(None, &hello).status, 200);
    gateway.assert_no_cli_left();
    // (One record when the second CLI got the first one's process id.)
    assert_eq!(timeouts(&gateway).last().map(String::as_str), Some("7215000"));
    for r in gateway.records() {
        assert_eq!(r["mcp_idle_timeout"], r["mcp_tool_timeout"], "the CLI drops a silent call after 5 minutes");
        assert_eq!(r["mcp_output_tokens"], "200000");
        assert_eq!(r["mcp_auto_background"], "0", "an interactive CLI goes on without the result after 2 minutes");
    }
    assert!(gateway.records().iter().all(|r| r["env"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| *n == "MCP_TOOL_TIMEOUT")
        .count()
        == 1));
}

/// Whoever connects from a trusted proxy's address can name a new client with every wrong key
/// and is never locked out as a client. The proxy's own ceiling (20 times `--auth-failures`)
/// counts by the connection and stops that: then even the right key is refused, for the lockout.
#[test]
fn wrong_keys_under_ever_new_client_addresses_reach_the_proxys_own_ceiling() {
    let args = ["--auth-failures", "1", "--lockout", "4", "--trusted-proxy", "127.0.0.1"];
    let gateway = Gateway::start(plain_script(), &args, Some(KEY));
    // Under the ceiling, a right key through the proxy is let in, and does not start the count anew.
    std::thread::scope(|scope| {
        for n in 0..19 {
            let gateway = &gateway;
            scope.spawn(move || {
                assert_eq!(via_proxy(gateway, "/v1/models", Some("wrong"), &format!("203.0.113.{n}")).status, 401)
            });
        }
    });
    assert_eq!(via_proxy(&gateway, "/v1/models", Some(KEY), "198.51.100.7").status, 200);
    assert!(!gateway.log().contains("a trusted proxy was locked out"));
    // The twentieth wrong key, again from an address never seen: the proxy is shut.
    assert_eq!(via_proxy(&gateway, "/v1/models", Some("wrong"), "203.0.113.200").status, 401);
    let locked_at = Instant::now();
    assert_eq!(via_proxy(&gateway, "/v1/models", Some(KEY), "198.51.100.7").status, 401);
    assert_eq!(via_proxy(&gateway, "/v1/models", Some(KEY), "198.51.100.99").status, 401);
    assert_eq!(gateway.request("GET", "/v1/models", Some(KEY), None).status, 401, "the proxy without a header too");
    assert_eq!(gateway.log().matches("a trusted proxy was locked out").count(), 1, "{}", gateway.log());
    // The health routes are not behind the key. After the lockout the door is open again.
    assert_eq!(gateway.request("GET", "/health", None, None).status, 204);
    while locked_at.elapsed() < Duration::from_millis(4300) {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(via_proxy(&gateway, "/v1/models", Some(KEY), "198.51.100.7").status, 200);
}

/// A lone message that begins with `/` would be a command of the CLI's own (`/cost` answers with
/// the account's usage and the model never sees it): it reaches the CLI after a line break, on
/// every route, and any other message exactly as it was sent.
#[test]
fn a_message_that_begins_with_a_slash_reaches_the_cli_as_a_message() {
    let gateway = Gateway::start(
        script(json!([
            {"when": "/cost", "steps": [{"text": "one"}]},
            {"when": "/status", "steps": [{"text": "two"}]},
            {"when": "/help", "steps": [{"text": "three"}]},
            {"when": "plain words", "steps": [{"text": "four"}]},
        ])),
        &[],
        None,
    );
    let prompt_of = |answer: &str, n: usize| {
        let records = gateway.wait_records(n);
        let record = records.iter().find(|r| r["prompt"].as_str().is_some_and(|p| p.contains(answer)));
        record.unwrap_or_else(|| panic!("no run for {answer}"))["prompt"].as_str().unwrap().to_string()
    };
    assert_eq!(gateway.chat(None, &json!({"model": "haiku", "messages": [user("/cost")]})).status, 200);
    assert_eq!(prompt_of("/cost", 1), "\n/cost");
    gateway.assert_no_cli_left();
    let body = json!({"model": "haiku", "max_tokens": 50, "system": "S", "messages": [user("/status now")]});
    assert_eq!(messages(gateway.addr, None, &body).status, 200);
    assert_eq!(prompt_of("/status", 2), "\n/status now");
    gateway.assert_no_cli_left();
    let body = json!({"model": "haiku", "input": "/help"}).to_string();
    assert_eq!(gateway.request("POST", "/v1/responses", None, Some(&body)).status, 200);
    assert_eq!(prompt_of("/help", 3), "\n/help");
    gateway.assert_no_cli_left();
    assert_eq!(gateway.chat(None, &json!({"model": "haiku", "messages": [user("plain words /cost")]})).status, 200);
    assert!(gateway.records().iter().any(|r| r["prompt"] == "plain words /cost"));
}

/// While the gateway is draining, a request that would end a waiting run and go on in a fresh
/// one (the user's words after the tool results) is refused before the waiting run is touched:
/// the run still waits, and its results continue it.
#[test]
fn a_draining_gateway_refuses_a_new_turn_without_ending_the_waiting_run() {
    let gateway = tool_gateway(&[]);
    let admin = model_gateway::admin::Client::new(&gateway.dir.join("state")).unwrap();
    let first = vec![user("Find my invoices")];
    let resp = gateway.chat(None, &json!({"model": "haiku", "messages": first, "tools": tools()}));
    let calls = calls_of_whole(&resp.json());
    assert_eq!(calls.len(), 2, "{}", resp.body);
    admin.call(json!({"cmd": "drain", "on": true})).unwrap();
    let plain = follow_up(&first, &calls, &[(0, "2 invoices"), (1, "Inbox")], false);
    let mut new_turn = plain.clone();
    new_turn["messages"].as_array_mut().unwrap().push(user("And now something else"));
    let refused = gateway.chat(None, &new_turn);
    assert_eq!(refused.status, 503, "{}", refused.body);
    assert_eq!(refused.json()["error"]["code"], "draining");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(admin.call(json!({"cmd": "status"})).unwrap()["parked"], 1, "the run still waits");
    assert!(!gateway.log().contains("run ended:"), "{}", gateway.log());
    // Draining or not, the results themselves continue it.
    let resp = gateway.chat(None, &plain);
    assert_eq!(resp.status, 200, "{}", resp.body);
    assert_eq!(resp.json()["choices"][0]["message"]["content"], "search_mail=2 invoices;list_folders=Inbox;");
    gateway.assert_no_cli_left();
}

/// A tool call whose arguments the gateway cannot read (over 1 MiB, or not a JSON object) ends
/// the answer with an error. It never reaches the client as a call with empty arguments, which
/// would be a valid call the model did not make.
#[test]
fn a_tool_call_with_unreadable_arguments_is_an_error_not_an_empty_call() {
    let huge = "x".repeat(1_100_000);
    let gateway = Gateway::start(
        script(json!([
            {"when": "too large", "steps": [{"text": "Looking. "}, {"tools": [{"name": "search_mail", "input": {"query": huge}}]}]},
            {"when": "not an object", "steps": [{"tools": [{"name": "list_folders", "input": {}}, {"name": "search_mail", "input": [1, 2]}]}]},
            {"when": "large but fine", "steps": [{"tools": [{"name": "search_mail", "input": {"query": "y".repeat(900_000)}}]}]},
        ])),
        &[],
        None,
    );
    let sentence = "the model made a tool call whose arguments are too large or not a JSON object";
    let ask = |words: &str, stream: bool| {
        gateway.chat(None, &json!({"model": "haiku", "stream": stream, "messages": [user(words)], "tools": tools()}))
    };
    for words in ["too large", "not an object"] {
        let whole = ask(words, false);
        assert_eq!(whole.status, 502, "{words}: {}", &whole.body[..whole.body.len().min(300)]);
        assert_eq!(whole.json()["error"]["message"], sentence);
        assert_eq!(header(&whole, "x-should-retry"), Some("false"));
        let streamed = read_sse(&ask(words, true).body);
        assert_eq!(streamed.error.as_deref(), Some(sentence), "{words}");
        assert!(streamed.calls.is_empty() && streamed.finish.is_none(), "{words}: no call went out");
    }
    gateway.assert_no_cli_left();
    assert!(gateway.log().contains("run ended: a tool limit was exceeded"));
    // Just under the size the call goes out whole.
    let fine = ask("large but fine", false);
    let calls = calls_of_whole(&fine.json());
    assert_eq!((fine.status, calls.len()), (200, 1));
    assert_eq!(calls[0].2.len(), r#"{"query":""}"#.len() + 900_000);
}

/// The panel's self-test never ends a client's waiting run to get a slot, also on a gateway
/// without a key (where it once counted as the same client): with every slot taken it fails,
/// and the run that waits is continued by its results afterwards.
#[test]
fn the_self_test_does_not_end_a_clients_waiting_run() {
    let gateway = tool_gateway(&["--max-runs", "1"]);
    let admin = model_gateway::admin::Client::new(&gateway.dir.join("state")).unwrap();
    let first = vec![user("Find my invoices")];
    let resp = gateway.chat(None, &json!({"model": "haiku", "messages": first, "tools": tools()}));
    let calls = calls_of_whole(&resp.json());
    assert_eq!(calls.len(), 2, "{}", resp.body);
    for kind in ["text", "tools"] {
        let test = admin.call(json!({"cmd": "selftest", "kind": kind})).unwrap();
        assert_eq!(test["pass"], false, "{test}");
        assert_eq!(test["why"], "the run could not start (Busy)");
    }
    assert_eq!(admin.call(json!({"cmd": "status"})).unwrap()["parked"], 1);
    assert!(!gateway.log().contains("run ended:"), "{}", gateway.log());
    let resp = gateway.chat(None, &follow_up(&first, &calls, &[(0, "2 invoices"), (1, "Inbox")], false));
    assert_eq!(resp.json()["choices"][0]["message"]["content"], "search_mail=2 invoices;list_folders=Inbox;");
    gateway.assert_no_cli_left();
    // With a slot free it runs as before (the fake CLI answers something else, so it fails on the answer).
    let test = admin.call(json!({"cmd": "selftest", "kind": "text"})).unwrap();
    assert_eq!(test["why"], "the answer was not the word asked for", "{test}");
}

/// A client that is slower than the run and leaves: the run has handed its last event over and
/// is gone, and the response has not read that event yet. Its tokens are counted, once.
#[test]
fn tokens_of_an_answer_its_client_left_unread_are_counted_once() {
    // Fewer pieces than the channels between the run and the client hold.
    let steps = json!([{"big_text": 90 * 64 * 1024}]);
    let gateway = Gateway::start(script(json!([{"when": "flood", "steps": steps}])), &[], None);
    let admin = model_gateway::admin::Client::new(&gateway.dir.join("state")).unwrap();
    let tokens = || {
        let total = admin.call(json!({"cmd": "usage", "days": 1})).unwrap()["usage"]["total"].clone();
        ["input", "output", "cache_read", "cache_creation"].map(|k| total[k].as_u64().unwrap())
    };
    let mut body = json!({"model": "haiku", "messages": [user("flood")]});
    assert_eq!(gateway.chat(None, &body).status, 200);
    gateway.assert_no_cli_left();
    let one = tokens();
    assert!(one[0] > 0 && one[1] > 0, "{one:?}");
    body["stream"] = json!(true);
    let unread = send(gateway.addr, "POST", "/v1/chat/completions", None, Some(&body.to_string()), false);
    gateway.wait_records(2);
    gateway.assert_no_cli_left();
    drop(unread);
    let twice = one.map(|n| 2 * n);
    let start = Instant::now();
    while tokens() != twice && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(tokens(), twice);
}
