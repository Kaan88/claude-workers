mod support;
use model_gateway::keys::KeyFile;
use serde_json::json;
use support::*;

#[test]
fn profile_selection_is_scoped_to_named_key_and_bound_to_parked_run() {
    let dir = unique_dir();
    let path = dir.join("keys.json");
    let mut keys = KeyFile::default();
    let (allowed, record) = keys.generate("phone", Default::default()).unwrap();
    let (other, _) = keys.generate("other", Default::default()).unwrap();
    keys.save(&path).unwrap();
    std::fs::write(
        dir.join("script.json"),
        json!({"scenarios":[
            {"when":"quota","steps":[{"no_answer":"rate_limit","says":"rate limited"}]},
            {"when":"lookup","steps":[{"tools":[{"name":"search_mail","input":{}}]},{"text":"ok"}]}
        ]})
        .to_string(),
    )
    .unwrap();
    let spec = format!("work:{}={}", record.id, dir.display());
    let g =
        Gateway::start(json!({"scenarios":[]}), &["--keys", path.to_str().unwrap(), "--claude-account", &spec], None);
    let list = |key| g.request("GET", "/v1/accounts", Some(key), None).json();
    assert_eq!(list(allowed.expose())["accounts"], json!(["default", "work"]));
    assert_eq!(list(other.expose())["accounts"], json!(["default"]));
    let post = |key: &str, account: &str, body: &serde_json::Value| {
        request_with(
            g.addr,
            "POST",
            "/v1/chat/completions",
            &format!("Authorization: Bearer {key}\r\nmodel-gateway-account: {account}\r\n"),
            Some(&body.to_string()),
        )
    };
    let body = json!({"model":"haiku","messages":[user("quota")]});
    for (key, name) in [
        (other.expose(), "work"),
        (allowed.expose(), "unknown"),
        (allowed.expose(), "work\r\nmodel-gateway-account: default"),
    ] {
        assert_eq!(post(key, name, &body).status, 403);
    }
    let r = post(allowed.expose(), "work", &body);
    assert_eq!(r.status, 429, "{}", r.body);
    assert!(r.head.to_ascii_lowercase().contains("model-gateway-account: work"));
    assert!(g.records().is_empty());
    let recorded = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .find(|f| f.file_name().to_string_lossy().starts_with("run-"))
        .unwrap();
    let record = std::fs::read_to_string(recorded.path()).unwrap();
    assert!(!record.contains("ANTHROPIC_API_KEY") && !record.contains("CLAUDE_CODE_OAUTH_TOKEN"));
    let first = vec![user("lookup")];
    let r = post(allowed.expose(), "work", &json!({"model":"haiku","messages":first,"tools":tools()}));
    let calls = calls_of_whole(&r.json());
    assert_eq!(calls.len(), 1);
    let mut follow = follow_up(&first, &calls, &[(0, "found")], false);
    follow["model"] = json!("haiku");
    assert_eq!(post(allowed.expose(), "default", &follow).status, 409);
    assert_eq!(post(allowed.expose(), "work", &follow).status, 200);
    drop(g);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_account_whose_folder_is_gone_does_not_end_a_waiting_run() {
    let (dir, work) = (unique_dir(), unique_dir());
    let path = dir.join("keys.json");
    let mut keys = KeyFile::default();
    let options = model_gateway::keys::KeyOptions { max_runs: Some(1), ..Default::default() };
    let (key, record) = keys.generate("phone", options).unwrap();
    keys.save(&path).unwrap();
    let spec = format!("work:{}={}", record.id, work.display());
    let g = Gateway::start(
        json!({"scenarios":[{"when":"lookup","steps":[{"tools":[{"name":"search_mail","input":{}}]},{"text":"ok"}]}]}),
        &["--keys", path.to_str().unwrap(), "--claude-account", &spec],
        None,
    );
    let key = key.expose();
    let first = vec![user("lookup")];
    let waiting = g.chat(Some(key), &json!({"model":"haiku","messages":first,"tools":tools()}));
    let calls = calls_of_whole(&waiting.json());
    assert_eq!(calls.len(), 1);
    std::fs::remove_dir_all(&work).unwrap();
    let headers = format!("Authorization: Bearer {key}\r\nmodel-gateway-account: work\r\n");
    let body = json!({"model":"haiku","messages":[user("other")]}).to_string();
    let refused = request_with(g.addr, "POST", "/v1/chat/completions", &headers, Some(&body));
    assert_eq!(refused.status, 502, "{}", refused.body);
    let mut follow = follow_up(&first, &calls, &[(0, "found")], false);
    follow["model"] = json!("haiku");
    let answer = g.chat(Some(key), &follow);
    assert_eq!(answer.json()["choices"][0]["message"]["content"], "ok", "{}", answer.body);
    assert_eq!(g.records().len(), 1);
    drop(g);
    std::fs::remove_dir_all(dir).unwrap();
}
