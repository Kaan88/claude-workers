mod support;
use model_gateway::{
    keys::{KeyFile, KeyOptions},
    panel,
};
use serde_json::json;
use support::*;

#[test]
fn model_names_select_only_the_authorized_profile_and_survive_restart() {
    let dir = unique_dir();
    let state = dir.join("state");
    let path = dir.join("keys.json");
    let mut keys = KeyFile::default();
    let (allowed, record) =
        keys.generate("phone", KeyOptions { models: Some(vec!["haiku".into()]), ..Default::default() }).unwrap();
    let (other, _) = keys.generate("other", Default::default()).unwrap();
    keys.save(&path).unwrap();
    std::fs::write(
        dir.join("script.json"),
        json!({"scenarios":[
            {"when":"which","steps":[{"text":"work profile"}]},
            {"when":"lookup","steps":[{"tools":[{"name":"search_mail","input":{}}]},{"text":"ok"}]}
        ]})
        .to_string(),
    )
    .unwrap();
    let spec = format!("work:{}={}", record.id, dir.display());
    let second = unique_dir();
    let other_spec = format!("other:{}={}", record.id, second.display());
    let start = || {
        Gateway::start(
            json!({"scenarios":[]}),
            &[
                "--keys",
                path.to_str().unwrap(),
                "--state-dir",
                state.to_str().unwrap(),
                "--claude-account",
                &spec,
                "--claude-account",
                &other_spec,
            ],
            None,
        )
    };
    let g = start();
    let key = Some(allowed.expose());
    let panel = panel::Gateway::local(state.clone(), None);
    let apply = |value: &str| {
        let set = |plan| panel.set_limit_planned("claude-names:work", value, false, plan);
        let ask = set(None).unwrap_err();
        set(Some(ask.plan.as_deref().unwrap())).unwrap();
    };
    assert_eq!(g.request("GET", "/v1/models/cc-haiku", key, None).status, 404);
    for bad in ["{model}", "cc-", "../{model}", "{model}-{model}"] {
        assert!(panel.set_limit_planned("claude-names:work", bad, false, None).unwrap_err().plan.is_none());
    }
    apply("cc-{model}");
    let duplicate = |plan| panel.set_limit_planned("claude-names:other", "cc-{model}", false, plan);
    let question = duplicate(None).unwrap_err();
    let conflict = duplicate(Some(question.plan.as_deref().unwrap())).unwrap_err();
    assert!(conflict.message.contains("already uses"), "{}", conflict.message);
    let page = g.request("GET", "/v1/models?limit=1&after_id=haiku", key, None).json();
    assert_eq!(page["first_id"], "cc-haiku");
    assert_eq!(page["has_more"], false);
    let alias = g.request("GET", "/v1/models/cc-haiku", key, None).json();
    let base = g.request("GET", "/v1/models/haiku", key, None).json();
    for field in ["efforts", "default_effort", "gateway_provider", "capabilities"] {
        assert_eq!(alias[field], base[field]);
    }
    assert_eq!(g.request("GET", "/v1/models/cc-opus", key, None).status, 404);
    assert_eq!(g.request("GET", "/v1/models/cc-haiku", Some(other.expose()), None).status, 404);
    let body = json!({"model":"cc-haiku","messages":[user("which")],"max_tokens":100});
    assert_ne!(g.chat(Some(other.expose()), &body).status, 200);
    let conflict = request_with(
        g.addr,
        "POST",
        "/v1/chat/completions",
        &format!("Authorization: Bearer {}\r\nmodel-gateway-account: default\r\n", allowed.expose()),
        Some(&body.to_string()),
    );
    assert_eq!(conflict.status, 403);
    assert_eq!(g.request("POST", "/v1/messages/count_tokens", key, Some(&body.to_string())).status, 200);
    // Counting tokens judges the account as an answer does.
    for (account, status) in [("default", 403), ("other", 403), ("work", 200)] {
        let headers = format!("Authorization: Bearer {}\r\nmodel-gateway-account: {account}\r\n", allowed.expose());
        let counted =
            request_with(g.addr, "POST", "/v1/messages/count_tokens", &headers, Some(&body.to_string())).status;
        assert_eq!(counted, status, "{account}");
    }
    let r = g.chat(key, &body);
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.head.to_ascii_lowercase().contains("model-gateway-account: work"));
    assert_eq!(r.json()["model"], "cc-haiku");
    assert_eq!(r.json()["choices"][0]["message"]["content"], "work profile");
    let first = vec![user("lookup")];
    let called = g.chat(key, &json!({"model":"cc-haiku","messages":first,"tools":tools()}));
    let calls = calls_of_whole(&called.json());
    assert_eq!(calls.len(), 1);
    let mut follow = follow_up(&first, &calls, &[(0, "found")], false);
    follow["model"] = json!("haiku");
    assert_eq!(g.chat(key, &follow).status, 409);
    follow["model"] = json!("cc-haiku");
    assert_eq!(g.chat(key, &follow).status, 200);
    assert!(g.records().is_empty());
    // The history counts them under the model that answered.
    let usage = model_gateway::admin::Client::new(&state).unwrap().call(json!({"cmd": "usage", "days": 1})).unwrap();
    let names: Vec<_> = usage["usage"]["by_model"].as_array().unwrap().iter().map(|r| r["name"].clone()).collect();
    assert!(names.contains(&json!("haiku")) && !names.contains(&json!("cc-haiku")), "{names:?}");
    apply("{model}-second");
    assert_eq!(g.request("GET", "/v1/models/cc-haiku", key, None).status, 404);
    drop(g);
    let g = start();
    assert_eq!(g.request("GET", "/v1/models/haiku-second", key, None).status, 200);
    apply("off");
    assert_eq!(g.request("GET", "/v1/models/haiku-second", key, None).status, 404);
    drop(g);
    std::fs::remove_dir_all(second).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

/// One account's names never touch what is saved for another, also when that account is not
/// configured now, and a file that cannot be read is not written over.
#[test]
fn saving_names_keeps_what_the_file_holds_for_others() {
    let dir = unique_dir();
    let state = dir.join("state");
    model_gateway::keys::make_private_dir(&state).unwrap();
    let file = state.join("claude-model-names.json");
    std::fs::write(&file, r#"{"away":"{model}-away"}"#).unwrap();
    let path = dir.join("keys.json");
    let mut keys = KeyFile::default();
    let (_, record) = keys.generate("phone", Default::default()).unwrap();
    keys.save(&path).unwrap();
    let spec = format!("work:{}={}", record.id, dir.display());
    let g = Gateway::start(
        json!({"scenarios":[]}),
        &["--keys", path.to_str().unwrap(), "--state-dir", state.to_str().unwrap(), "--claude-account", &spec],
        None,
    );
    let panel = panel::Gateway::local(state.clone(), None);
    let apply = |value: &str| {
        let ask = panel.set_limit_planned("claude-names:work", value, false, None).unwrap_err();
        panel.set_limit_planned("claude-names:work", value, false, Some(ask.plan.as_deref().unwrap()))
    };
    let saved = || -> serde_json::Value { serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap() };
    apply("cc-{model}").unwrap();
    assert_eq!(saved(), json!({"away": "{model}-away", "work": "cc-{model}"}));
    assert!(apply("{model}-away").unwrap_err().message.contains("already uses"));
    apply("off").unwrap();
    assert_eq!(saved(), json!({"away": "{model}-away"}));
    drop(g);
    std::fs::write(&file, "{").unwrap();
    let g = Gateway::start(
        json!({"scenarios":[]}),
        &["--keys", path.to_str().unwrap(), "--state-dir", state.to_str().unwrap(), "--claude-account", &spec],
        None,
    );
    assert!(apply("cc-{model}").unwrap_err().message.contains("damaged"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{");
    // Repaired, it is read again without a restart.
    std::fs::write(&file, r#"{"away":"{model}-away"}"#).unwrap();
    apply("cc-{model}").unwrap();
    assert_eq!(saved(), json!({"away": "{model}-away", "work": "cc-{model}"}));
    drop(g);
    std::fs::remove_dir_all(dir).unwrap();
}
