mod support;
use serde_json::{json, Value};
use support::*;

#[test]
fn matching_history_reuses_only_the_new_input_and_edits_replace_the_cli() {
    let g = Gateway::start(
        json!({"persistent-test":true}),
        &["--max-runs", "1", "--followup-timeout", "1", "--session-idle-timeout", "5", "--run-timeout", "2"],
        Some(KEY),
    );
    let send = |messages: Value| {
        let body = json!({"model":"haiku","max_tokens":1000,"messages":messages});
        let r = request_with(
            g.addr,
            "POST",
            "/v1/messages",
            &format!("x-api-key: {KEY}\r\nmodel-gateway-session: test01\r\n"),
            Some(&body.to_string()),
        );
        assert_eq!(r.status, 200, "{}", r.body);
        r.json()["content"][0]["text"].as_str().unwrap().to_owned()
    };
    let one = send(json!([user("first")]));
    // Let the first turn's generation budget expire while the session is idle.
    std::thread::sleep(std::time::Duration::from_millis(2150));
    let assistant = json!({"role":"assistant","content":one});
    let two = send(json!([user("first"), assistant, user("second")]));
    assert_eq!(two, one.replace(":1", ":2"));
    let records = g.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["inputs"][1]["message"]["content"][0]["text"], "second");
    assert!(records[0]["args"].as_array().unwrap().iter().any(|a| a == "--no-session-persistence"));
    let edited = send(json!([user("edited"), assistant, user("second")]));
    assert!(edited.ends_with(":1") && edited != one);
    assert_eq!(g.records().len(), 2);
    g.assert_no_cli_left();
}

#[test]
fn no_anonymous_reuse_or_ambiguous_session_id() {
    for key in [None, Some(KEY)] {
        let g = Gateway::start(json!({}), &[], key);
        let headers = if key.is_some() {
            format!("x-api-key: {KEY}\r\nmodel-gateway-session: duplicate\r\n")
        } else {
            String::new()
        };
        let r = request_with(
            g.addr,
            "POST",
            "/v1/chat/completions",
            &format!("{headers}model-gateway-session: test\r\n"),
            Some(&json!({"model":"haiku","messages":[user("hi")]}).to_string()),
        );
        assert_eq!(r.status, 400);
        assert_eq!(r.json()["error"]["code"], "invalid_session");
        assert!(r.head.to_ascii_lowercase().contains("x-should-retry: false"));
        assert!(!r.head.to_ascii_lowercase().contains("retry-after:"));
        assert!(g.records().is_empty());
    }
}
