//! The real gateway with fake-codex standing in for the Codex CLI (and fake-claude for Claude's):
//! the models served by Codex on every route, its tool calls parked and continued, the images
//! its model generates, and how safely it is started.

mod support;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::{Duration, Instant};

use image::{codecs::png::PngEncoder, ExtendedColorType, ImageEncoder, Rgb, RgbImage};
use model_gateway::panel::{Gateway as AdminGateway, NewKey};
use serde_json::{json, Value};
use support::*;

/// The image fake-codex "generates" and the one the tests send, as base64.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
const JPEG: &str = "/9j/4AAQSkZJRgA=";
const IMAGES: &str = "/v1/images/generations";

fn script(scenarios: Value) -> Value {
    json!({ "scenarios": scenarios })
}

fn codex_gateway(scenarios: Value, extra: &[&str]) -> Gateway {
    let mut args = codex_args().to_vec();
    args.extend_from_slice(extra);
    Gateway::start(script(scenarios), &args, None)
}

fn plain() -> Value {
    json!([
        {"when": "Say hello", "steps": [{"notice": "a notice of Codex's own"}, {"text": "Hello from the fake Codex."}]},
        {"when": "Say two things", "steps": [{"text": "First."}, {"dropped": "stream dropped"}, {"text": "Second."}]},
        {"when": "fail please", "steps": [{"text": "partial"}, {"error": "CODEX-INTERNAL-ERROR-TEXT"}]},
        {"when": "vanish please", "steps": [{"exit": 3}]},
    ])
}

fn args_of(record: &Value) -> Vec<String> {
    record["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect()
}

fn env_of(record: &Value) -> Vec<String> {
    record["env"].as_array().unwrap().iter().map(|e| e.as_str().unwrap().to_ascii_uppercase()).collect()
}

/// The request with the Codex model in place of whatever it names.
fn for_codex(mut body: Value) -> Value {
    body["model"] = json!(CODEX_MODEL);
    body
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// No Codex run starts without the locked catalog: when Codex cannot give its own, the request
/// fails and no `codex exec` is started. The catalog is asked for anew for each run.
#[test]
fn no_codex_run_starts_without_its_locked_catalog() {
    let gateway = codex_gateway(plain(), &[]);
    let body = json!({"model": CODEX_MODEL, "messages": [user("Say hello")]});
    let catalogs = || std::fs::read_to_string(gateway.dir.join("catalogs.log")).unwrap_or_default().lines().count();

    std::fs::write(gateway.dir.join("catalog-exit"), "2").unwrap();
    let r = gateway.chat(None, &body);
    assert_eq!(r.status, 500, "{}", r.body);
    assert_eq!(r.json()["error"]["type"], "server_error");
    wait_for("the refusal is logged", || gateway.log().contains("codex: no model catalog"));
    std::fs::remove_file(gateway.dir.join("catalog-exit")).unwrap();

    // What it printed is no catalog.
    for bad in ["not json", "[]", r#"{"models": []}"#] {
        std::fs::write(gateway.dir.join("catalog.json"), bad).unwrap();
        assert_eq!(gateway.chat(None, &body).status, 500, "{bad}");
    }
    assert!(gateway.records().is_empty(), "no `codex exec` was started");
    assert_eq!(catalogs(), 5); // one discovery at startup

    std::fs::remove_file(gateway.dir.join("catalog.json")).unwrap();
    for _ in 0..2 {
        let v = gateway.chat(None, &body).json();
        assert_eq!(v["choices"][0]["message"]["content"], "Hello from the fake Codex.");
    }
    assert_eq!(catalogs(), 7, "one discovery, then once for each run");
    assert_eq!(gateway.wait_records(2).len(), 2);
    gateway.assert_no_cli_left();
}

#[test]
fn empty_catalog_finishes_without_waiting_for_the_probe_timeout() {
    let start = std::time::Instant::now();
    let gateway = Gateway::start(json!({"catalog":"empty"}), &["--claude-catalog", "on"], None);
    assert!(start.elapsed() < std::time::Duration::from_secs(10));
    assert_eq!(gateway.request("GET", "/v1/models/haiku", None, None).status, 200);
}

#[test]
fn models_report_only_resolved_limits_across_routes_and_pages() {
    let gateway = Gateway::start(
        json!({"catalog":true}),
        &[
            "--claude-catalog",
            "on",
            "--model",
            "sonnet[1m]",
            "--codex",
            env!("CARGO_BIN_EXE_fake-codex"),
            "--codex-model",
            "gpt-6.2-sol",
            "--agy-model",
            "claude-sonnet-test",
        ],
        None,
    );
    let get = |path| gateway.request("GET", path, None, None).json();
    let one = get("/v1/models/sonnet");
    assert_eq!(one["context_window"], 200000);
    assert_eq!(one["max_output_tokens"], 64000);
    assert_eq!(get("/v1/models?after_id=haiku&limit=1")["data"][0], one);
    assert_eq!(get("/v1/models/sonnet%5B1m%5D")["context_window"], 1000000);
    assert!(get("/v1/models/haiku").get("context_window").is_none());
    assert!(get("/v1/models/claude-sonnet-test").get("max_output_tokens").is_none());
    assert_eq!(get("/v1/models/claude:claude-sonnet-test")["max_output_tokens"], 64000);
    let list = get("/v1/models?limit=1000");
    for (id, provider) in
        [("claude-sonnet-test", "Antigravity"), ("claude:claude-sonnet-test", "Claude"), ("gpt-6.2-sol", "Codex")]
    {
        let single = gateway.request("GET", &format!("/v1/models/{id}"), None, None).json();
        assert_eq!(single["gateway_provider"], provider);
        assert_eq!(single["capabilities"]["image_input"]["supported"], true);
        assert!(list["data"].as_array().unwrap().contains(&single));
    }
    let codex = get("/v1/models/gpt-6.2-sol");
    assert_eq!(codex["context_window"], 475000);
    assert!(codex.get("max_output_tokens").is_none());
}

#[test]
fn faster_codex_versions_keep_the_base_profile_and_have_separate_model_permissions() {
    let mut fixtures = script(json!([
        {"when":"Tier third turn","steps":[{"text":"Third"}]},
        {"when":"Tier second turn","steps":[{"text":"Second"}]},
        {"when":"Say hello","steps":[{"text":"Hello"}]},
        {"when":"Draw","steps":[{"image":"png"}]}
    ]));
    fixtures["codex_catalog"] = json!({"models":[
        {"slug":CODEX_MODEL,"default_reasoning_level":"low","supported_reasoning_levels":[{"effort":"low"}],
         "service_tiers":[{"id":"priority"},{"id":"ultrafast"},{"id":"unknown"}]},
        {"slug":"gpt-other","service_tiers":[{"id":"priority"},{"id":"ultrafast"}]},
        {"slug":"gpt-other-fast"}
    ]});
    let files = unique_dir();
    let keys = files.join("keys.json");
    let mut args = codex_args().to_vec();
    args.extend(["--codex-model", "gpt-other", "--model", "gpt-other-ultrafast", "--keys", keys.to_str().unwrap()]);
    let gateway = Gateway::start(fixtures, &args, Some(KEY));
    let admin = AdminGateway::local(gateway.dir.join("state"), None);
    let fast = format!("{CODEX_MODEL}-fast");
    let ultrafast = format!("{CODEX_MODEL}-ultrafast");
    let key = |model: &str| {
        admin
            .create_key(&NewKey {
                label: format!("use {model}"),
                models: Some(vec![model.into()]),
                ..Default::default()
            })
            .unwrap()
            .key
    };
    let base_key = key(CODEX_MODEL);
    let fast_key = key(&fast);
    let get = |model| gateway.request("GET", &format!("/v1/models/{model}"), Some(KEY), None);
    let chat = |model, key: &str| gateway.chat(Some(key), &json!({"model":model,"messages":[user("Say hello")]}));
    for (name, tier) in [(&fast, "priority"), (&ultrafast, "ultrafast")] {
        let entry = get(name.as_str()).json();
        assert_eq!(entry["base_model"], CODEX_MODEL);
        assert_eq!(entry["service_tier"], tier);
        assert_eq!(entry["default_effort"], "low");
        assert_eq!(entry["efforts"], json!(["low"]));
        assert_eq!(chat(name, &base_key).status, 403);
        let reply = chat(name, KEY);
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(reply.json()["model"], *name);
        let settings = format!("service_tier=\"{tier}\"");
        let records = gateway.records();
        let record = records.iter().find(|record| args_of(record).contains(&settings)).unwrap();
        assert_eq!(record["model"], CODEX_MODEL);
        assert!(args_of(record).contains(&"model_reasoning_effort=\"low\"".to_string()));
    }
    assert_eq!(get("gpt-other-fast").status, 404);
    assert_eq!(get("gpt-other-ultrafast").json()["gateway_provider"], "Claude");
    let draw = |model, key: &str| {
        gateway.request("POST", IMAGES, Some(key), Some(&json!({"prompt":"Draw","model":model}).to_string()))
    };
    assert_eq!(draw(Some(&fast), &base_key).status, 403);
    assert_eq!(draw(Some(&fast), &fast_key).status, 200);
    assert_eq!(draw(None, &base_key).status, 200);
    let records = gateway.records();
    let images: Vec<_> = records.iter().filter(|record| record["prompt"] == "Draw").collect();
    assert_eq!(images.len(), 2);
    assert!(images.iter().all(|record| record["model"] == CODEX_MODEL));
    assert_eq!(
        images.iter().filter(|record| args_of(record).contains(&"service_tier=\"priority\"".to_string())).count(),
        1
    );
    assert_eq!(
        images.iter().filter(|record| !args_of(record).iter().any(|arg| arg.starts_with("service_tier="))).count(),
        1
    );

    let send = |model: &str, messages: &Value| {
        let response = request_with(
            gateway.addr,
            "POST",
            "/v1/chat/completions",
            &format!("Authorization: Bearer {KEY}\r\nmodel-gateway-session: tier-check\r\n"),
            Some(&json!({"model":model,"messages":messages}).to_string()),
        );
        assert_eq!(response.status, 200, "{}", response.body);
        response.json()["choices"][0]["message"].clone()
    };
    let mut history = json!([user("Say hello")]);
    let base = send(CODEX_MODEL, &history);
    history.as_array_mut().unwrap().extend([base, user("Tier second turn")]);
    let second = send(&fast, &history);
    history.as_array_mut().unwrap().extend([second, user("Tier third turn")]);
    send(&fast, &history);
    let records = gateway.records();
    let switched = records.iter().find(|r| r["prompt"].as_str().unwrap().contains("Tier second turn")).unwrap();
    assert_eq!(switched["resumed"], false);
    let continued = records.iter().find(|r| r["prompt"] == "Tier third turn").unwrap();
    assert_eq!(continued["resumed"], true);
    assert_eq!(continued["thread"], switched["thread"]);
    assert!(args_of(continued).contains(&"service_tier=\"priority\"".to_string()));

    let reported = model_gateway::admin::Client::new(&gateway.dir.join("state"))
        .unwrap()
        .call(json!({"cmd":"usage","days":1}))
        .unwrap();
    let models = reported["usage"]["by_model"].as_array().unwrap();
    assert!(models.iter().any(|model| model["name"] == fast && model["runs"] == 4));
    assert!(models.iter().any(|model| model["name"] == ultrafast && model["runs"] == 1));
    assert!(!gateway.log().contains("Tier third turn"));
    let _ = std::fs::remove_dir_all(files);
}

/// Three silent models use up the time startup has. The one after the first is known at once, and
/// those that were not reached get their windows without a restart.
#[test]
fn a_model_without_an_answer_does_not_cost_the_others_their_windows() {
    let gateway = Gateway::start(
        json!({"catalog":true,"catalog_mute_once":["default","opus","fable"]}),
        &["--claude-catalog", "on", "--model", "sonnet[1m]"],
        None,
    );
    let window =
        |id: &str| gateway.request("GET", &format!("/v1/models/{id}"), None, None).json()["context_window"].clone();
    assert_eq!(window("sonnet"), 200000);
    assert!(gateway.wait_log("probe incomplete"));
    assert!(gateway.log().contains("No answer for:"), "{}", gateway.log());
    wait_for("the windows that were not reached", || {
        window("sonnet%5B1m%5D") == 1000000 && window("claude-sonnet-test") == 200000
    });
}

/// A window outlives a restart at which Claude Code tells nothing, and a damaged file only means
/// that all are asked for again.
#[test]
fn windows_are_remembered_across_restarts() {
    let dir = unique_dir();
    // Made by the gateway, which takes no directory that others can read.
    let state = dir.join("state");
    let file = state.join("model-windows.json");
    let args = ["--claude-catalog", "on", "--state-dir", state.to_str().unwrap()];
    let sonnet = |g: &Gateway| {
        let model = g.request("GET", "/v1/models/sonnet", None, None).json();
        (model["context_window"].clone(), model["max_output_tokens"].clone())
    };
    let first = Gateway::start(json!({"catalog":true}), &args, None);
    let told = sonnet(&first);
    assert_eq!(told, (json!(200000), json!(64000)));
    drop(first);
    assert_eq!(sonnet(&Gateway::start(json!({"catalog":"empty"}), &args, None)), told);
    std::fs::write(&file, "{").unwrap();
    let again = Gateway::start(json!({"catalog":true}), &args, None);
    assert_eq!(sonnet(&again), told);
    assert!(again.log().contains("model-windows.json is damaged"));
    let saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(saved["sonnet"], json!({"context":200000,"output":64000}));
    drop(again);
    std::fs::remove_dir_all(dir).unwrap();
}

/// An answer that comes after its model was skipped is not taken for the next model's.
#[test]
fn a_late_window_is_not_given_to_another_model() {
    let gateway = Gateway::start(
        json!({"catalog":true,"catalog_late_once":"sonnet[1m]"}),
        &["--claude-catalog", "on", "--model", "sonnet[1m]"],
        None,
    );
    let window =
        |id: &str| gateway.request("GET", &format!("/v1/models/{id}"), None, None).json()["context_window"].clone();
    assert_eq!(window("claude-sonnet-test"), 200000);
    assert!(gateway.log().contains("No answer for: sonnet[1m]"), "{}", gateway.log());
    wait_for("the skipped model's own window", || window("sonnet%5B1m%5D") == 1000000);
    assert_eq!(window("claude-sonnet-test"), 200000);
}

/// A model that Claude Code refuses is named in the log and does not cost the others theirs.
#[test]
fn a_refused_model_does_not_cost_the_others_their_windows() {
    let gateway = Gateway::start(json!({"catalog":true,"catalog_refuse":["opus"]}), &["--claude-catalog", "on"], None);
    let model = |id: &str| gateway.request("GET", &format!("/v1/models/{id}"), None, None).json();
    assert!(model("opus").get("context_window").is_none());
    assert_eq!(model("sonnet")["context_window"], 200000);
    assert_eq!(model("claude-sonnet-test")["context_window"], 200000);
    let log = gateway.log();
    assert!(log.lines().any(|l| l.ends_with("No answer for: opus")), "{log}");
}

/// Models that only Claude Code's own list names have their saved windows at once too. A saved
/// window that is wrong is corrected while the gateway serves; one that cannot be is not used.
#[test]
fn saved_windows_cover_listed_models_and_are_corrected() {
    let dir = unique_dir();
    let state = dir.join("state");
    let file = state.join("model-windows.json");
    let args = ["--claude-catalog", "on", "--state-dir", state.to_str().unwrap()];
    let window = |g: &Gateway, id: &str| {
        g.request("GET", &format!("/v1/models/{id}"), None, None).json()["context_window"].clone()
    };
    drop(Gateway::start(json!({"catalog":true}), &args, None));
    let silent = json!({"catalog":true,"catalog_mute_once":["sonnet","claude-sonnet-test"]});
    let second = Gateway::start(silent, &args, None);
    assert_eq!(window(&second, "claude-sonnet-test"), 200000);
    assert_eq!(window(&second, "sonnet"), 200000);
    drop(second);
    std::fs::write(&file, json!({"sonnet":{"context":1234},"claude-sonnet-test":{"context":0}}).to_string()).unwrap();
    let third = Gateway::start(json!({"catalog":true}), &args, None);
    assert_eq!(window(&third, "claude-sonnet-test"), 200000);
    wait_for("the corrected window", || window(&third, "sonnet") == 200000);
    let saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(saved["sonnet"]["context"], 200000);
    drop(third);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn overlapping_claude_and_antigravity_keys_authorize_only_their_own_route() {
    use model_gateway::keys::{KeyFile, KeyOptions};
    let dir = unique_dir();
    let path = dir.join("keys.json");
    let mut keys = KeyFile::default();
    let options = |id: &str| KeyOptions { models: Some(vec![id.into()]), ..Default::default() };
    let public = "claude:claude-sonnet-test";
    let original = "claude-sonnet-test";
    let (claude, _) = keys.generate("direct", options(public)).unwrap();
    let (agy, _) = keys.generate("agy", options(original)).unwrap();
    keys.save(&path).unwrap();
    let gateway = Gateway::start(
        json!({"catalog":true}),
        &["--claude-catalog", "on", "--agy-model", original, "--keys", path.to_str().unwrap()],
        None,
    );
    std::fs::write(gateway.dir.join("script.json"), "{}").unwrap();
    let send = |key: &str, id: &str| gateway.chat(Some(key), &json!({"model":id,"messages":[user("test")]}));
    assert_eq!(send(agy.expose(), public).status, 403);
    assert_eq!(send(claude.expose(), original).status, 403);
    let response = send(claude.expose(), public);
    assert_eq!(response.status, 200);
    assert_eq!(response.json()["model"], public);
    assert!(gateway
        .records()
        .iter()
        .any(|r| args_of(r).windows(2).any(|args| args == ["--model", "claude-sonnet-test"])));
    drop(gateway);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn codex_terminal_errors_distinguish_context_and_login_from_transient_failures() {
    for (message,status,code) in [
        ("Codex ran out of room in the model's context window. Start a new thread or clear earlier history before retrying.",400,"context_length_exceeded"),
        ("You’ve hit your usage limit for GPT. Switch to another model now, SECRET",429,"rate_limit_exceeded"),
        ("rate limit exceeded: retry SECRET",502,"server_error")
    ] {
        let gateway=codex_gateway(json!([{"when":"test","steps":[{"error":message}]}]),&[]);
        let response=gateway.chat(None,&json!({"model":CODEX_MODEL,"messages":[user("test")]}));
        assert_eq!(response.status,status);
        if status!=502 {
            let headers=response.head.to_ascii_lowercase();
            assert!(headers.contains("x-should-retry: false"));
            assert_eq!(response.header("retry-after"), (status == 429).then_some("300"));
            assert!(response.json()["error"].get("resets_at").is_none());
            if status == 429 {
                assert!(response.body.contains("Codex login") && response.body.contains("reset time is unknown"));
            }
        }
        assert_eq!(response.json()["error"]["code"],code);
        assert!(!response.body.contains("SECRET") && !response.body.contains("Claude login"));
    }
}

const CODEX_CHARS: usize = 1_048_576;

#[test]
fn codex_long_history_is_refused_before_any_cli_on_every_route() {
    let g = codex_gateway(plain(), &[]);
    let catalogs = || std::fs::read_to_string(g.dir.join("catalogs.log")).unwrap_or_default();
    let original = catalogs();
    let long = "x".repeat(CODEX_CHARS);
    let history = json!([user(&long), {"role":"assistant","content":"ok"}, user("Say hello")]);
    for stream in [false, true] {
        for (path, body) in [
            ("/v1/chat/completions", json!({"messages":history})),
            ("/v1/messages", json!({"messages":history,"max_tokens":64})),
            ("/v1/responses", json!({"input":history})),
            ("/v1/completions", json!({"prompt":format!("{long}!") })),
            (
                "/v1/complete",
                json!({
                    "prompt":format!("\n\nHuman: {long}\n\nAssistant: ok\n\nHuman: Say hello\n\nAssistant:"),
                    "max_tokens_to_sample":64
                }),
            ),
        ] {
            let mut body = for_codex(body);
            body["stream"] = json!(stream);
            let reply = g.request("POST", path, None, Some(&body.to_string()));
            assert_eq!(reply.status, 400, "{path}, stream={stream}: {}", reply.body);
            let error = &reply.json()["error"];
            if matches!(path, "/v1/messages" | "/v1/complete") {
                assert_eq!(error["type"], "invalid_request_error");
            } else {
                assert_eq!(error["code"], "context_length_exceeded");
            }
            assert!(reply.body.contains("1048576") && reply.body.contains("compact"), "{}", reply.body);
        }
    }
    // The Images API has no streaming variant, but also sends prompt text to Codex.
    for (path, body) in [
        (IMAGES, json!({"prompt":format!("{long}!") })),
        ("/v1/images/edits", json!({"prompt":long,"images":[{"image_url":format!("data:image/png;base64,{PNG}")}]})),
    ] {
        let reply = g.request("POST", path, None, Some(&body.to_string()));
        assert_eq!(reply.status, 400, "{path}: {}", reply.body);
        assert_eq!(reply.json()["error"]["code"], "context_length_exceeded");
    }
    assert_eq!(catalogs(), original, "no Codex process, not even catalog discovery");
    assert!(g.records().is_empty());
    let exact = format!("{}Say hello", "é".repeat(CODEX_CHARS - 9));
    let reply = g.chat(None, &for_codex(json!({"messages":[user(&exact)]})));
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(g.records()[0]["prompt"], exact);
}

#[test]
fn codex_long_history_refusal_from_app_server_is_a_context_error() {
    let g = codex_gateway(
        json!([
            {"when":"structured","turn_start_error":{
                "code":-32602,"message":"Input exceeds the maximum length of 1048576 characters.",
                "data":{"input_error_code":"input_too_large","max_chars":1048576,"actual_chars":1048577}
            }},
            {"when":"message only","turn_start_error":{
                "code":-32602,"message":"Input exceeds the maximum length of 999999 characters."
            }}
        ]),
        &[],
    );
    for (prompt, max) in [("structured", "1048576"), ("message only", "999999")] {
        for stream in [false, true] {
            let reply = g.chat(None, &for_codex(json!({"messages":[user(prompt)],"tools":tools(),"stream":stream})));
            assert_eq!(reply.status, if stream { 200 } else { 400 }, "{}", reply.body);
            let error = if stream {
                reply
                    .body
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .find_map(|data| serde_json::from_str::<Value>(data).ok()?.get("error").cloned())
                    .expect("the open stream carries the error in-band")
            } else {
                reply.json()["error"].clone()
            };
            assert_eq!(error["code"], "context_length_exceeded");
            assert!(reply.body.contains(max) && reply.body.contains("compact"), "{}", reply.body);
        }
    }
}

#[test]
fn gateway_regression_codex_visible_thinking() {
    let g = Gateway::start(
        script(json!([{"when":"thinking","steps":[
            {"item":{"type":"reasoning","id":"r1","text":"A visible summary.","content":["NOT-VISIBLE"]}},
            {"text":"Final answer."}
        ]}])),
        &codex_args(),
        Some(KEY),
    );
    for session in [false, true] {
        for stream in [false, true] {
            let reply = request_with(
                g.addr,
                "POST",
                "/v1/chat/completions",
                &format!(
                    "Authorization: Bearer {KEY}\r\n{}",
                    if session { "model-gateway-session: thoughts\r\n" } else { "" }
                ),
                Some(&json!({"model":CODEX_MODEL,"stream":stream,"messages":[user("thinking")]}).to_string()),
            );
            assert_eq!(reply.status, 200);
            assert!(
                reply.body.contains("reasoning_content") && reply.body.contains("A visible summary."),
                "{}",
                reply.body
            );
            assert!(reply.body.contains("Final answer.") && !reply.body.contains("NOT-VISIBLE"), "{}", reply.body);
        }
    }
}

#[test]
fn gateway_regression_codex_summary_in_messages_and_responses() {
    let g = codex_gateway(
        json!([{"when":"thinking","steps":[
            {"item":{"type":"reasoning","id":"r1","text":"A visible summary.","content":["NOT-VISIBLE"]}},
            {"item":{"type":"reasoning","id":"r2","content":["HIDDEN-ONLY"]}},
            {"text":"Final answer."}
        ]}]),
        &[],
    );
    for stream in [false, true] {
        for tools in [false, true] {
            let mut body =
                json!({"model":CODEX_MODEL,"stream":stream,"input":"thinking","reasoning":{"summary":"auto"}});
            if tools {
                body["tools"] = json!([{"type":"function","name":"lookup","parameters":{"type":"object"}}]);
            }
            let answer = g.request("POST", "/v1/responses", None, Some(&body.to_string()));
            let kind = if stream { "response.reasoning_summary_text.delta" } else { "summary_text" };
            assert_eq!(answer.status, 200, "{}", answer.body);
            assert!(answer.body.contains(kind) && answer.body.contains("A visible summary."), "{}", answer.body);
            assert!(
                answer.body.contains("Final answer.")
                    && !answer.body.contains("NOT-VISIBLE")
                    && !answer.body.contains("HIDDEN-ONLY")
            );

            let mut body = json!({"model":CODEX_MODEL,"stream":stream,"max_tokens":1000,"messages":[user("thinking")],
                "thinking":{"type":"enabled","budget_tokens":1024}});
            if tools {
                body["tools"] = json!([{"name":"lookup","input_schema":{"type":"object"}}]);
            }
            let answer = g.request("POST", "/v1/messages", None, Some(&body.to_string()));
            let kind = if stream { "thinking_delta" } else { "\"type\":\"thinking\"" };
            assert_eq!(answer.status, 200, "{}", answer.body);
            assert!(answer.body.contains(kind) && answer.body.contains("A visible summary."), "{}", answer.body);
            assert!(
                answer.body.contains("Final answer.")
                    && !answer.body.contains("NOT-VISIBLE")
                    && !answer.body.contains("HIDDEN-ONLY")
            );
        }
    }
}

#[test]
fn review_codex_usage_reset_milliseconds() {
    let now = model_gateway::keys::now();
    let at = now + 30 * 24 * 60 * 60;
    let g = codex_gateway(
        json!([
            {"when":"valid reset","steps":[{"error":{"code":"usage_limit_reached","resets_at":at * 1000}}]},
            {"when":"expired reset","steps":[{"error":{"code":"usage_limit_reached","resets_at":(now - 60) * 1000}}]}
        ]),
        &[],
    );
    for (prompt, expected) in [("valid reset", Some(at)), ("expired reset", None)] {
        let reply = g.chat(None, &json!({"model":CODEX_MODEL,"stream":true,"messages":[user(prompt)]}));
        assert_eq!(reply.status, 429, "{}", reply.body);
        assert_eq!(reply.json()["error"]["resets_at"].as_u64(), expected);
        let wait = reply.header("retry-after").unwrap().parse::<u64>().unwrap();
        match expected {
            Some(at) => assert!((at - now - 60..=at - now).contains(&wait), "{wait}"),
            None => assert_eq!(wait, 300),
        }
    }
}

#[test]
fn gateway_regression_codex_usage_reset() {
    let at = model_gateway::keys::now() + 3_600;
    let g = codex_gateway(
        json!([{"when":"exhausted","steps":[{"error":{
            "code":"usage_limit_reached","resets_at":at,"message":"private fake detail"
        }}]}]),
        &[],
    );
    for stream in [false, true] {
        let reply = g.chat(None, &json!({"model":CODEX_MODEL,"stream":stream,"messages":[user("exhausted")]}));
        assert_eq!(reply.status, 429, "{}", reply.body);
        assert_eq!(reply.json()["error"]["resets_at"], at);
        assert!(reply.body.contains("Codex login") && !reply.body.contains("private fake detail"));
        assert!(reply.header("retry-after").unwrap().parse::<u64>().unwrap() >= 3_590);
    }
}

#[test]
fn early_turn_records_reach_each_tool_before_results_and_late_events_do_not_double_count() {
    let totals =
        |input, cached, output| json!({"input_tokens":input,"cached_input_tokens":cached,"output_tokens":output});
    let record = |thread, usage: Value| {
        json!({"type":"token_usage_record","payload":{
        "thread_id":thread,"turn_token_usage":usage,"usage":totals(1500,1490,4)}})
    };
    let one = totals(1500, 1490, 4);
    let two = totals(3000, 2980, 8);
    let gateway = codex_gateway(
        json!([{"when":"lookup","steps":[
            {"rollout":[record("$thread",one.clone()),record("other",totals(3300,3200,9))]},
            {"tools":[{"name":"search_mail","input":{}}]},
            {"rollout":[{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":one}}},
                record("$thread",two.clone()),record("$thread",two)]},
            {"tools":[{"name":"list_folders","input":{}}]},{"echo":true}
        ]}]),
        &[],
    );
    let first = vec![user("lookup")];
    let body = json!({"model":CODEX_MODEL,"messages":first,"tools":tools()});
    let mut response = request_with(
        gateway.addr,
        "POST",
        "/v1/chat/completions",
        "model-gateway-usage: response\r\n",
        Some(&body.to_string()),
    )
    .json();
    for answer in ["found", "ok"] {
        let usage = &response["usage"];
        assert_eq!(usage["prompt_tokens"], 1500, "{response}");
        assert_eq!(usage["prompt_tokens_details"]["cached_tokens"], 1490);
        assert_eq!(usage["completion_tokens"], 4);
        assert!(usage.get("provisional").is_none());
        let follow = follow_up(&first, &calls_of_whole(&response), &[(0, answer)], false);
        response = gateway.chat(None, &for_codex(follow)).json();
    }
    assert_eq!(response["usage"]["prompt_tokens"], 420);
    assert_eq!(response["usage"]["completion_tokens"], 1);
}

#[test]
fn response_usage_reports_each_increment_once_and_reconciles_the_last_answer() {
    let count = json!({"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1500,"cached_input_tokens":1490,"output_tokens":4,"reasoning_output_tokens":2}}}});
    let gateway = codex_gateway(
        json!([{"when":"lookup","steps":[{"rollout":[count,count]},
        {"tools":[{"name":"search_mail","input":{}},{"name":"list_folders","input":{}}]},{"echo":true}]}]),
        &[],
    );
    let first = vec![user("lookup")];
    let body = json!({"model":CODEX_MODEL,"messages":first,"tools":tools(),"stream":true,"stream_options":{"include_usage":true}});
    let resp = request_with(
        gateway.addr,
        "POST",
        "/v1/chat/completions",
        "model-gateway-usage: response\r\n",
        Some(&body.to_string()),
    );
    assert!(
        resp.body.contains("\"prompt_tokens\":1500") && resp.body.contains("\"completion_tokens\":4"),
        "{}",
        resp.body
    );
    let calls = read_sse(&resp.body).calls;
    let second = gateway.chat(None, &for_codex(follow_up(&first, &calls, &[(0, "found")], false))).json();
    assert_eq!(second["usage"]["total_tokens"], 0);
    assert_eq!(second["usage"]["provisional"], true);
    let last = gateway.chat(None, &for_codex(follow_up(&first, &calls_of_whole(&second), &[(0, "ok")], false))).json();
    assert_eq!(last["usage"]["prompt_tokens"], 1920);
    assert!(last["usage"].get("provisional").is_none());
    assert_eq!(last["usage"]["prompt_tokens_details"]["cached_tokens"], 1910);
    assert_eq!(last["usage"]["completion_tokens"], 5);
    assert_eq!(last["usage"]["completion_tokens_details"]["reasoning_tokens"], 2);
}

#[test]
fn session_resumes_only_an_exact_history_and_subtracts_prior_usage() {
    let mut args = codex_args().to_vec();
    args.extend(["--max-runs", "1"]);
    let mut scenarios = plain();
    scenarios
        .as_array_mut()
        .unwrap()
        .push(json!({"when":"hold slot","steps":[{"wait_for_release":true},{"text":"done"}]}));
    let g = Gateway::start(script(scenarios), &args, Some(KEY));
    let send = |messages: Value, session: &str| {
        let body = json!({"model":CODEX_MODEL,"messages":messages});
        let resp = request_with(
            g.addr,
            "POST",
            "/v1/chat/completions",
            &format!("Authorization: Bearer {KEY}\r\n{session}"),
            Some(&body.to_string()),
        );
        assert_eq!(resp.status, 200, "{}", resp.body);
        resp.json()
    };
    let header = "model-gateway-session: codex-1\r\n";
    let one = send(json!([user("Say hello")]), header);
    let record = g.records().pop().unwrap();
    let home = Path::new(record["codex_home"].as_str().unwrap());
    assert_ne!(home, g.dir);
    let assistant = json!({"role":"assistant","content":one["choices"][0]["message"]["content"]});
    let history = json!([user("Say hello"), assistant, user("Say two things")]);
    // A 429 while an unrelated one-off holds the only slot must preserve
    // the thread for the client's retry.
    std::thread::scope(|scope| {
        scope.spawn(|| send(json!([user("hold slot")]), ""));
        assert_eq!(g.wait_records(2).len(), 2);
        let body = json!({"model":CODEX_MODEL,"messages":history});
        let busy = request_with(
            g.addr,
            "POST",
            "/v1/chat/completions",
            &format!("Authorization: Bearer {KEY}\r\n{header}"),
            Some(&body.to_string()),
        );
        std::fs::write(g.dir.join("release"), "ok").unwrap();
        assert_eq!(busy.status, 429, "{}", busy.body);
        assert!(home.exists());
    });
    // A one-off response can arrive before its process has returned the slot.
    g.assert_no_cli_left();
    let two = send(history, header);
    assert_eq!(two["usage"], one["usage"]);
    let records = g.records();
    assert_eq!(records.len(), 3);
    assert!(records.iter().any(|r| args_of(r).contains(&"--ephemeral".into())));
    let resumed = records.iter().find(|r| args_of(r).contains(&"resume".into())).expect("resumed process");
    assert_eq!(resumed["codex_home"], record["codex_home"]);
    assert_eq!(resumed["thread"], record["thread"]);
    assert_eq!(resumed["prompt"], "Say two things");
    assert_eq!(resumed["cwd_is_work"], true);
    assert_eq!(resumed["catalog"], record["catalog"]);
    let args = args_of(resumed);
    for flag in ["--ignore-user-config", "--ignore-rules", "sandbox_mode=\"read-only\"", "approval_policy=\"never\""] {
        assert!(args.iter().any(|a| a == flag));
    }
    send(json!([user("edited"), assistant, user("Say hello")]), header);
    assert!(!home.exists());
    let records = g.records();
    assert_eq!(records.iter().filter(|r| args_of(r).contains(&"resume".into())).count(), 1);
    let last = records.iter().find(|r| r["prompt"].as_str().unwrap().contains("edited")).unwrap();
    let home = Path::new(last["codex_home"].as_str().unwrap());
    assert!(home.exists());
}

/// An idle session thread's private home goes away after the idle timeout.
#[test]
fn an_idle_codex_thread_is_removed_after_its_timeout() {
    let mut args = codex_args().to_vec();
    args.extend(["--codex-session-idle-timeout", "8"]);
    let g = Gateway::start(script(plain()), &args, Some(KEY));
    let body = json!({"model":CODEX_MODEL,"messages":[user("Say hello")]});
    let resp = request_with(
        g.addr,
        "POST",
        "/v1/chat/completions",
        &format!("Authorization: Bearer {KEY}\r\nmodel-gateway-session: idle-1\r\n"),
        Some(&body.to_string()),
    );
    assert_eq!(resp.status, 200, "{}", resp.body);
    let record = g.records().pop().unwrap();
    let home = Path::new(record["codex_home"].as_str().unwrap());
    assert_ne!(home, g.dir);
    assert!(home.exists());
    wait_for("idle thread removed", || !home.exists());
}

fn picture_session(g: &Gateway, id: Option<&str>, body: &Value) -> Resp {
    let session = id.map_or_else(String::new, |id| format!("model-gateway-session: {id}\r\n"));
    request_with(
        g.addr,
        "POST",
        "/v1/messages",
        &format!("Authorization: Bearer {KEY}\r\n{session}"),
        Some(&body.to_string()),
    )
}

fn picture_block(media: &str, data: &str) -> Value {
    json!({"type":"image","source":{"type":"base64","media_type":media,"data":data}})
}

fn add_user_turn(body: &mut Value, reply: &Resp, next: Value) {
    assert_eq!(reply.status, 200, "{}", reply.body);
    body["messages"]
        .as_array_mut()
        .unwrap()
        .extend([json!({"role":"assistant","content":reply.json()["content"]}), next]);
}

fn picture_tool_gateway() -> Gateway {
    let mut args = codex_args().to_vec();
    args.extend(["--max-runs", "1"]);
    Gateway::start(
        script(json!([
            {"when":"Next question","steps":[{"text":"Next answer"}]},
            {"when":"lookup","steps":[{"tools":[{"name":"lookup","input":{}}]},{"text":"First answer"}]},
        ])),
        &args,
        Some(KEY),
    )
}

fn picture_tool_history(g: &Gateway, id: &str, padding: usize) -> Value {
    let mut body = json!({
        "model":CODEX_MODEL,"max_tokens":64,
        "tools":[{"name":"lookup","input_schema":{"type":"object"}}],
        "messages":[user(&format!("lookup{}", "x".repeat(padding)))]
    });
    let first = picture_session(g, Some(id), &body);
    assert_eq!(first.status, 200, "{}", first.body);
    add_user_turn(
        &mut body,
        &first,
        json!({"role":"user","content":[{
            "type":"tool_result","tool_use_id":first.json()["content"][0]["id"],"content":[
                {"type":"text","text":"y".repeat(300)}, picture_block("image/png", PNG)
            ]
        }]}),
    );
    let answered = picture_session(g, Some(id), &body);
    assert_eq!(answered.json()["content"][0]["text"], "First answer", "{}", answered.body);
    add_user_turn(&mut body, &answered, user("Next question"));
    body
}

#[test]
fn codex_picture_history_matches_tool_results_and_sends_only_the_new_turn() {
    let g = picture_tool_gateway();
    for (i, case) in ["same", "changed", "added", "removed", "no-session"].into_iter().enumerate() {
        let previous = g.records();
        let mut body = picture_tool_history(&g, case, 0);
        let before = g.wait_records(2 * i + 1);
        assert_eq!(before.len(), 2 * i + 1, "{case}: the tool round must stay in its original process");
        let original = before.iter().find(|r| !previous.iter().any(|b| b["record_id"] == r["record_id"])).unwrap();
        assert_eq!(original["calls"][0]["content_types"], json!(["text", "image"]));
        let parts = body["messages"][2]["content"][0]["content"].as_array_mut().unwrap();
        match case {
            "changed" => parts[1] = picture_block("image/jpeg", JPEG),
            "added" => parts.push(picture_block("image/jpeg", JPEG)),
            "removed" => {
                parts.pop();
            }
            _ => {}
        }
        let reply = picture_session(&g, (case != "no-session").then_some(case), &body);
        assert_eq!(reply.status, 200, "{case}: {}", reply.body);
        assert_eq!(reply.json()["content"][0]["text"], "Next answer");
        let records = g.wait_records(2 * i + 2);
        let next = records.iter().find(|r| !before.iter().any(|b| b["record_id"] == r["record_id"])).unwrap();
        assert_eq!(next["resumed"], case == "same", "{case}");
        if case == "same" {
            assert_eq!(next["thread"], original["thread"]);
            assert_eq!(next["prompt"], "Next question");
            assert_eq!(next["images"], json!([]));
        } else {
            assert!(next["prompt"].as_str().unwrap().contains("<tool_result"), "{case}");
        }
        if case == "no-session" {
            g.assert_no_cli_left();
            assert!(
                !Path::new(next["images"][0]["path"].as_str().unwrap()).exists(),
                "a one-off keeps no picture file"
            );
        }
    }
}

#[test]
fn codex_oversized_restarts_leave_the_waiting_tool_call_intact() {
    let g = picture_tool_gateway();
    let mut follow = json!({
        "model":CODEX_MODEL,"max_tokens":64,
        "tools":[{"name":"lookup","input_schema":{"type":"object"}}],
        "messages":[user(&format!("lookup{}", "x".repeat(CODEX_CHARS - 100)))]
    });
    let first = picture_session(&g, Some("one"), &follow);
    let result = json!({"role":"user","content":[{
        "type":"tool_result","tool_use_id":first.json()["content"][0]["id"],"content":"y".repeat(300)
    }]});
    add_user_turn(&mut follow, &first, result);

    // The gateway has one slot. Neither eviction, a replacement turn, nor a
    // change of tools may take the waiting run for an impossible replay.
    let long = json!({"model":CODEX_MODEL,"max_tokens":64,"messages":[user(&"x".repeat(CODEX_CHARS + 1))]});
    let mut changed = follow.clone();
    changed["tools"][0]["description"] = json!("different");
    for (id, body) in [("other", &long), ("one", &long), ("one", &changed)] {
        let refused = picture_session(&g, Some(id), body);
        assert_eq!(refused.status, 400, "{}", refused.body);
        assert!(refused.body.contains("1048576"), "{}", refused.body);
    }
    let answer = picture_session(&g, Some("one"), &follow);
    assert_eq!(answer.json()["content"][0]["text"], "First answer", "{}", answer.body);
    assert_eq!(g.records().len(), 1);
}

#[test]
fn codex_picture_history_over_the_input_limit_can_resume() {
    let g = picture_tool_gateway();
    let body = picture_tool_history(&g, "long-picture", CODEX_CHARS - 100);
    let original = &g.wait_records(1)[0];
    assert_eq!(original["calls"][0]["content_types"], json!(["text", "image"]));
    let without = picture_session(&g, None, &body);
    assert_eq!(without.status, 400, "{}", without.body);
    assert_eq!(g.records().len(), 1);
    let mut over = body.clone();
    over["messages"][4] = user(&"é".repeat(CODEX_CHARS + 1));
    let reply = picture_session(&g, Some("long-picture"), &over);
    assert_eq!(reply.status, 400, "{}", reply.body);
    assert_eq!(g.records().len(), 1);
    let reply = picture_session(&g, Some("long-picture"), &body);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.json()["content"][0]["text"], "Next answer");
    let records = g.wait_records(2);
    let next = records.iter().find(|r| r["resumed"] == true).unwrap();
    assert_eq!(next["prompt"], "Next question");
    assert_eq!(next["thread"], original["thread"]);
    assert_eq!(next["images"], json!([]));
}

fn start_picture_files(g: &Gateway) -> (Value, std::path::PathBuf) {
    let mut body = json!({"model":CODEX_MODEL,"max_tokens":64,"messages":[
        {"role":"user","content":[{"type":"text","text":"Say hello"},picture_block("image/png",PNG)]}
    ]});
    let first = picture_session(g, Some("files"), &body);
    add_user_turn(&mut body, &first, user("Say two things"));
    let records = g.wait_records(1);
    let file = std::path::PathBuf::from(records[0]["images"][0]["path"].as_str().unwrap());
    g.assert_no_cli_left();
    assert!(file.is_file(), "the idle thread must retain its input picture");
    (body, file)
}

#[test]
fn codex_picture_files_follow_the_saved_thread_through_resume_and_eviction() {
    let mut args = codex_args().to_vec();
    args.extend(["--max-runs", "1"]);
    let g = Gateway::start(script(plain()), &args, Some(KEY));
    let (mut body, file) = start_picture_files(&g);
    let next = picture_session(&g, Some("files"), &body);
    assert_eq!(next.status, 200, "{}", next.body);
    let records = g.wait_records(2);
    assert!(records.iter().any(|r| r["resumed"] == true && r["prompt"] == "Say two things"));
    assert!(file.is_file(), "resuming must not remove the picture file");

    add_user_turn(
        &mut body,
        &next,
        json!({"role":"user","content":[
            {"type":"text","text":"Say hello"},picture_block("image/jpeg",JPEG)
        ]}),
    );
    let fresh = picture_session(&g, Some("files"), &body);
    assert_eq!(fresh.status, 200, "{}", fresh.body);
    let records = g.wait_records(3);
    assert!(!file.exists(), "a new picture starts a new thread");
    let fresh = records.iter().find(|r| r["images"].as_array().unwrap().len() == 2).unwrap();
    assert_eq!(fresh["resumed"], false);
    let files = fresh["images"].as_array().unwrap().iter().map(|i| Path::new(i["path"].as_str().unwrap()));
    assert!(files.clone().all(Path::is_file));
    let end = picture_session(
        &g,
        Some("evictor"),
        &json!({
            "model":CODEX_MODEL,"max_tokens":64,"messages":[user("Say hello")]
        }),
    );
    assert_eq!(end.status, 200, "{}", end.body);
    assert!(files.into_iter().all(|path| !path.exists()), "eviction must remove the pictures");
}

#[test]
fn codex_picture_files_are_removed_on_expiry() {
    let mut args = codex_args().to_vec();
    args.extend(["--codex-session-idle-timeout", "2"]);
    let g = Gateway::start(script(plain()), &args, Some(KEY));
    let (body, file) = start_picture_files(&g);
    wait_for("expired picture file removed", || !file.exists());
    let reply = picture_session(&g, Some("files"), &body);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(g.wait_records(2).iter().all(|r| r["resumed"] != true));
}

#[cfg(unix)]
#[test]
fn codex_picture_files_are_removed_on_shutdown() {
    let g = Gateway::start(script(plain()), &codex_args(), Some(KEY));
    let (_, file) = start_picture_files(&g);
    let status = std::process::Command::new("kill").args(["-TERM", &g.pid().to_string()]).status().unwrap();
    assert!(status.success());
    g.wait_exit(Duration::from_secs(20)).expect("the gateway must shut down");
    assert!(!file.exists());
}

#[test]
fn named_keys_never_share_a_thread_and_a_new_session_evicts_only_its_own_keys_history() {
    use model_gateway::keys::{KeyFile, KeyOptions};
    let dir = unique_dir();
    let path = dir.join("keys.json");
    let mut keys = KeyFile::default();
    let options = || KeyOptions { max_runs: Some(1), ..Default::default() };
    let (a, _) = keys.generate("one", options()).unwrap();
    let (b, _) = keys.generate("two", options()).unwrap();
    keys.save(&path).unwrap();
    let mut args = codex_args().to_vec();
    args.extend(["--keys", path.to_str().unwrap(), "--max-runs", "3"]);
    let mut scenarios = plain();
    scenarios
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"when":"compact","steps":[{"rollout":[{"type":"compacted"}]},{"text":"ok"}]}));
    let g = Gateway::start(script(scenarios), &args, None);
    let send = |key: &str, id: &str, messages: Value| {
        let body = json!({"model":CODEX_MODEL,"messages":messages});
        let resp = request_with(
            g.addr,
            "POST",
            "/v1/chat/completions",
            &format!("Authorization: Bearer {key}\r\nmodel-gateway-session: {id}\r\n"),
            Some(&body.to_string()),
        );
        assert_eq!(resp.status, 200, "{}", resp.body);
        resp.json()
    };
    let one = send(a.expose(), "same", json!([user("Say hello")]));
    let first = g.records().pop().unwrap();
    let home = Path::new(first["codex_home"].as_str().unwrap());
    let history = json!([user("Say hello"), one["choices"][0]["message"], user("Say two things")]);
    send(b.expose(), "same", history);
    let other = g.records().into_iter().find(|r| r["pid"] != first["pid"]).unwrap();
    let second = Path::new(other["codex_home"].as_str().unwrap());
    assert_ne!(home, second);
    assert!(home.exists() && second.exists());
    assert!(!args_of(&other).contains(&"resume".into()));
    send(a.expose(), "new", json!([user("compact")]));
    assert!(!home.exists() && second.exists());
    send(b.expose(), "new", json!([user("compact")]));
    assert!(!second.exists());
    g.assert_no_cli_left();
    for record in g.records() {
        assert!(!Path::new(record["codex_home"].as_str().unwrap()).exists());
    }
    drop(g);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn resumed_turn_uses_only_new_rollout_records_and_reconciles_tool_usage() {
    let steps = json!([{"when":"Say hello","steps":[{"text":"Hello"}]},
        {"when":"lookup","steps":[{"rollout":[{"type":"token_usage_record","payload":{"thread_id":"$thread","turn_token_usage":{"input_tokens":1500,"cached_input_tokens":1490,"output_tokens":4}}}]},
            {"tools":[{"name":"search_mail","input":{}}]},{"echo":true}]}]);
    let mut args = codex_args().to_vec();
    args.extend(["--codex-session-idle-timeout", "2"]);
    let g = Gateway::start(script(steps), &args, Some(KEY));
    let send = |body: Value| {
        request_with(
            g.addr,
            "POST",
            "/v1/chat/completions",
            &format!(
                "Authorization: Bearer {KEY}\r\nmodel-gateway-session: tool-turns\r\nmodel-gateway-usage: response\r\n"
            ),
            Some(&body.to_string()),
        )
        .json()
    };
    let one = send(json!({"model":CODEX_MODEL,"tools":tools(),"messages":[user("Say hello")]}));
    assert_eq!(one["choices"][0]["message"]["content"], "Hello");
    let messages = vec![user("Say hello"), json!({"role":"assistant","content":"Hello"}), user("lookup")];
    let first = send(json!({"model":CODEX_MODEL,"tools":tools(),"messages":messages}));
    assert_eq!(first["usage"]["prompt_tokens"], 1500, "{first}");
    let last = send(for_codex(follow_up(&messages, &calls_of_whole(&first), &[(0, "found")], false)));
    assert_eq!(last["usage"]["prompt_tokens"], 1920, "{last}");
    assert_eq!(last["usage"]["completion_tokens"], 5);
    let records = g.records();
    let r = records.iter().find(|r| r["resumed"] == true).unwrap();
    assert_ne!(records[0]["mcp_url"], records[1]["mcp_url"]);
    assert_ne!(records[0]["mcp_secret"], records[1]["mcp_secret"]);
    wait_for("cleanup", || !Path::new(r["codex_home"].as_str().unwrap()).exists());
}

#[test]
fn a_codex_model_answers_on_every_route_from_a_locked_down_cli() {
    let gateway = codex_gateway(plain(), &[]);
    let ids: Vec<String> = gateway.request("GET", "/v1/models", None, None).json()["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids, ["default", "haiku", "sonnet", "opus", "fable", CODEX_MODEL]);

    let messages = json!([{"role": "system", "content": "Be brief."}, user("Say hello")]);
    let v = gateway.chat(None, &json!({"model": CODEX_MODEL, "messages": messages})).json();
    assert_eq!(v["choices"][0]["message"]["content"], "Hello from the fake Codex.");
    assert_eq!(v["choices"][0]["finish_reason"], "stop");
    assert_eq!(v["model"], CODEX_MODEL);
    // Codex counts the cached tokens inside its input; they come out as each protocol has them.
    assert_eq!(v["usage"]["prompt_tokens"], 3420);
    assert_eq!(v["usage"]["prompt_tokens_details"]["cached_tokens"], 3400);
    assert_eq!(v["usage"]["completion_tokens"], 9);
    assert_eq!(v["usage"]["completion_tokens_details"]["reasoning_tokens"], 4);

    let body = json!({"model": CODEX_MODEL, "max_tokens": 64, "system": "Be brief.", "messages": [user("Say hello")]});
    let v = messages_route(&gateway, &body).json();
    assert_eq!(v["content"][0]["text"], "Hello from the fake Codex.");
    assert_eq!(v["stop_reason"], "end_turn");
    assert_eq!((&v["usage"]["input_tokens"], &v["usage"]["cache_read_input_tokens"]), (&json!(20), &json!(3400)));
    assert_eq!(v["usage"]["output_tokens"], 9);

    let body = json!({"model": CODEX_MODEL, "instructions": "Be brief.", "input": "Say hello"});
    let v = gateway.request("POST", "/v1/responses", None, Some(&body.to_string())).json();
    assert_eq!(v["status"], "completed");
    assert_eq!(v["output"][0]["content"][0]["text"], "Hello from the fake Codex.");
    assert_eq!(v["output"].as_array().unwrap().len(), 1);

    let body = json!({"model": CODEX_MODEL, "prompt": "Say hello"});
    let v = gateway.request("POST", "/v1/completions", None, Some(&body.to_string())).json();
    assert_eq!(v["choices"][0]["text"], "Hello from the fake Codex.");

    let records = gateway.wait_records(4);
    assert_eq!(records.len(), 4);
    for r in &records {
        assert_eq!(r["cli"], "codex");
        let args = args_of(r);
        let after =
            |flag: &str| -> Vec<&str> { args.windows(2).filter(|w| w[0] == flag).map(|w| w[1].as_str()).collect() };
        assert_eq!(args[..3], ["exec", "-", "--json"]);
        for flag in ["--skip-git-repo-check", "--ephemeral", "--ignore-user-config", "--ignore-rules"] {
            assert!(args.iter().any(|a| a == flag), "{flag}");
        }
        let set = after("-c");
        for value in ["sandbox_mode=\"read-only\"", "approval_policy=\"never\"", "web_search=\"disabled\""] {
            assert!(set.contains(&value), "{value}");
        }
        assert_eq!(after("--disable").len(), 16);
        for feature in ["shell_tool", "unified_exec", "multi_agent", "browser_use", "computer_use", "hooks", "apps"] {
            assert!(after("--disable").contains(&feature), "{feature}");
        }
        assert!(!args.iter().any(|a| a == "--enable" || a.contains("danger")));
        assert_eq!(after("-m"), [CODEX_MODEL]);
        assert!(!set.iter().any(|s| s.starts_with("model_reasoning_effort=")), "unknown slug passes through");
        assert!(!set.iter().any(|v| v.starts_with("mcp_servers")), "no MCP server without tools");
        // Codex's catalog as the run got it: no model in it has sub-agents or `apply_patch`.
        let models = r["catalog"]["models"].as_array().expect("a catalog file");
        assert_eq!(models.len(), 2);
        for model in models {
            assert!(model.get("multi_agent_version").is_none(), "{model}");
            assert_eq!(model["apply_patch_tool_type"], Value::Null, "{model}");
            assert!(model["context_window"].is_u64(), "the rest is kept: {model}");
        }
        // Nothing of the request is an argument: the prompt came on standard input, the system
        // prompt (when there is one) in a file.
        assert!(!args.iter().any(|a| a.contains("Say hello") || a.contains("Be brief")));
        assert_eq!(r["prompt"], "Say hello");
        assert_eq!((&r["cwd_is_work"], &r["work_entries"]), (&json!(true), &json!(0)), "an empty directory");
        // Its environment: nothing of the gateway's, no credential, none of Claude's own.
        let env = env_of(r);
        assert!(env.contains(&"CODEX_HOME".to_string()) && env.contains(&"PATH".to_string()));
        for never in [
            CANARY,
            "MODEL_GATEWAY_KEY",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CONFIG_DIR",
            "MCP_TOOL_TIMEOUT",
            "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
            "MAX_THINKING_TOKENS",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
            "MODEL_GATEWAY_MCP_SECRET",
        ] {
            assert!(!env.contains(&never.to_string()), "{never}");
        }
    }
    let with_system = records.iter().filter(|r| r["system"] == "Be brief.").count();
    assert_eq!(with_system, 3, "the three routes that sent a system prompt: {records:?}");
    gateway.assert_no_cli_left();
    // The run's directory, with the system prompt in it, is gone with the run.
    for r in &records {
        let args = args_of(r);
        let work = &args[args.iter().position(|a| a == "-C").unwrap() + 1];
        assert!(work.contains("model-gateway-") && !Path::new(work).exists(), "{work}");
    }
}

fn messages_route(gateway: &Gateway, body: &Value) -> Resp {
    messages(gateway.addr, None, body)
}

#[test]
fn whole_messages_stream_one_at_a_time_and_another_model_still_runs_claude() {
    let mut scenarios = plain();
    scenarios.as_array_mut().unwrap().push(json!({"when": "Ask Claude", "steps": [{"text": "Hello from Claude."}]}));
    let gateway = codex_gateway(scenarios, &[]);
    let body = json!({"model": CODEX_MODEL, "stream": true, "stream_options": {"include_usage": true},
        "messages": [user("Say two things")]});
    let resp = gateway.chat(None, &body);
    assert!(resp.head.to_ascii_lowercase().contains("text/event-stream"));
    let s = read_sse(&resp.body);
    // Two messages of one turn, a blank line between them; each came as one piece.
    assert_eq!(s.text, "First.\n\nSecond.");
    assert_eq!(s.finish.as_deref(), Some("stop"));
    assert!(s.done && s.error.is_none());
    let pieces: Vec<String> = resp
        .body
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .filter_map(|v| v["choices"][0]["delta"]["content"].as_str().map(str::to_owned))
        .filter(|t| !t.is_empty())
        .collect();
    assert_eq!(pieces, ["First.", "\n\nSecond."]);
    assert!(resp.body.contains("\"prompt_tokens\":3420"));

    let body = json!({"model": CODEX_MODEL, "max_tokens": 64, "stream": true, "messages": [user("Say two things")]});
    let (s, usage) = read_anthropic_sse(&messages_route(&gateway, &body).body);
    assert_eq!(s.text, "First.\n\nSecond.");
    assert_eq!(s.finish.as_deref(), Some("end_turn"));
    assert!(s.done);
    assert_eq!(usage["output_tokens"], 9);

    let body = json!({"model": CODEX_MODEL, "stream": true, "input": "Say two things"});
    let resp = gateway.request("POST", "/v1/responses", None, Some(&body.to_string()));
    assert!(resp.body.contains("event: response.completed"));
    assert!(resp.body.contains("\"text\":\"First.\\n\\nSecond.\""));

    // On the same gateway, a model that is not Codex's runs the Claude CLI as ever.
    let v = gateway.chat(None, &json!({"model": "haiku", "messages": [user("Ask Claude")]})).json();
    assert_eq!(v["choices"][0]["message"]["content"], "Hello from Claude.");
    let records = gateway.wait_records(4);
    let claude: Vec<&Value> = records.iter().filter(|r| r["cli"] != "codex").collect();
    assert_eq!(claude.len(), 1);
    assert!(claude[0]["args"].as_array().unwrap().iter().any(|a| a == "--tools"));
    // Neither CLI receives a thinking override by default.
    assert_eq!(claude[0]["max_thinking_tokens"], Value::Null);
    for codex in records.iter().filter(|r| r["cli"] == "codex") {
        assert!(!env_of(codex).contains(&"MAX_THINKING_TOKENS".to_string()), "{codex}");
    }
    gateway.assert_no_cli_left();
}

#[test]
fn a_failed_turn_and_a_cli_that_goes_away_are_told_in_the_gateways_own_words() {
    let gateway = codex_gateway(plain(), &[]);
    let body = json!({"model": CODEX_MODEL, "stream": true, "messages": [user("fail please")]});
    let s = read_sse(&gateway.chat(None, &body).body);
    assert_eq!(s.text, "partial");
    assert_eq!(s.error.as_deref(), Some("the Codex CLI reported an error"));
    assert!(s.done);
    let resp = gateway.chat(None, &json!({"model": CODEX_MODEL, "messages": [user("fail please")]}));
    assert_eq!(resp.status, 502);
    assert_eq!(resp.json()["error"]["message"], "the Codex CLI reported an error");
    assert!(resp.head.to_ascii_lowercase().contains("x-should-retry: true"));
    assert!(!resp.body.contains("CODEX-INTERNAL-ERROR-TEXT"));

    let resp = gateway.chat(None, &json!({"model": CODEX_MODEL, "messages": [user("vanish please")]}));
    assert_eq!(resp.status, 502);
    assert_eq!(resp.json()["error"]["message"], "the Codex CLI ended without an answer");
    let body = json!({"model": CODEX_MODEL, "max_tokens": 64, "messages": [user("vanish please")]});
    let resp = messages_route(&gateway, &body);
    assert_eq!(resp.status, 502);
    assert_eq!(resp.json()["error"]["message"], "the Codex CLI ended without an answer");
    gateway.assert_no_cli_left();
    let log = gateway.stop();
    assert!(!log.contains("CODEX-INTERNAL-ERROR-TEXT") && !log.contains("fail please"));
}

#[test]
fn a_codex_model_needs_the_codex_cli() {
    // Without --codex no such model is offered, and nothing is started for it.
    let gateway = Gateway::start(script(plain()), &[], None);
    let resp = gateway.chat(None, &json!({"model": CODEX_MODEL, "messages": [user("Say hello")]}));
    assert_eq!(resp.status, 404);
    assert_eq!(resp.json()["error"]["code"], "model_not_found");
    assert!(!gateway.request("GET", "/v1/models", None, None).body.contains(CODEX_MODEL));
    assert!(gateway.records().is_empty());
    drop(gateway);

    let (code, err) = start_fails(&["--codex-model", CODEX_MODEL], None);
    assert_ne!(code, Some(0));
    assert!(err.contains("--codex-model needs --codex"), "{err}");
    let (_, err) = start_fails(&["--codex", "codex", "--codex-model", "haiku"], None);
    assert!(err.contains("the Claude CLI serves"), "{err}");

    // A Codex CLI that is not there: the request is told so, in the gateway's words.
    let gateway =
        Gateway::start(script(plain()), &["--codex", "/no/such/codex-cli", "--codex-model", CODEX_MODEL], None);
    let resp = gateway.chat(None, &json!({"model": CODEX_MODEL, "messages": [user("Say hello")]}));
    assert_eq!(resp.status, 502);
    assert_eq!(resp.json()["error"]["message"], "the Codex CLI could not be started");
}

fn tool_steps() -> Value {
    json!([
        {"text": "Let me look."},
        {"tools": [{"name": "search_mail", "input": {"query": "invoice"}}, {"name": "list_folders", "input": {}}]},
        {"echo": true}
    ])
}

/// Codex makes its calls one after the other (seen with 0.170.0): each is a round of its own,
/// and all of them are answered in the one process.
#[test]
fn tool_calls_come_from_the_mcp_requests_and_the_run_goes_on() {
    let gateway =
        codex_gateway(json!([{"when": "Find my invoices", "steps": tool_steps()}]), &["--followup-timeout", "8"]);
    let first = vec![user("Find my invoices")];
    let body = json!({"model": CODEX_MODEL, "stream": true, "stream_options": {"include_usage": true},
        "messages": first, "tools": tools()});
    let resp = gateway.chat(None, &body);
    assert_eq!(resp.status, 200);
    let s = read_sse(&resp.body);
    assert_eq!(s.text, "Let me look.");
    assert_eq!(s.finish.as_deref(), Some("tool_calls"));
    assert_eq!(s.calls.len(), 1);
    assert!(s.calls[0].0.starts_with("call_") && s.calls[0].0.len() == 29);
    assert_eq!(s.calls[0].1, "search_mail");
    assert_eq!(serde_json::from_str::<Value>(&s.calls[0].2).unwrap(), json!({"query": "invoice"}));
    // A response that ends with tool calls has no usage of Codex's to give.
    assert!(resp.body.contains("\"prompt_tokens\":0") && resp.body.contains("\"completion_tokens\":0"));

    let records = gateway.wait_records(1);
    let pid = records[0]["pid"].as_u64().unwrap() as u32;
    assert!(pid_alive(pid));
    assert_eq!(records[0]["tools"], json!(["search_mail", "list_folders"]));
    assert_eq!(records[0]["handshake"], json!([200, 202]));
    // The secret came in the environment, under the name the arguments give, and is in no argument.
    let (args, env) = (args_of(&records[0]), env_of(&records[0]));
    let secret = records[0]["mcp_secret"].as_str().unwrap();
    assert!(secret.len() >= 32 && env.contains(&"MODEL_GATEWAY_MCP_SECRET".to_string()));
    assert_eq!(records[0]["mcp_secret_variable"], "MODEL_GATEWAY_MCP_SECRET");
    assert!(!args.iter().any(|a| a.contains(secret)));
    assert!(records[0]["mcp_url"].as_str().unwrap().starts_with("http://127.0.0.1:"));
    assert!(args.contains(&"mcp_servers.app.default_tools_approval_mode=\"approve\"".to_string()));
    assert_eq!(records[0]["tool_timeout_sec"], "23", "15 s later than the gateway gives up");
    assert_eq!(records[0]["exec_yield_ms"], "53000", "the script hands the turn back 30 s after that");

    // The second call arrives when the first is answered: the next response carries it.
    let mut follow = for_codex(follow_up(&first, &s.calls, &[(0, "2 invoices")], false));
    follow["tools"].as_array_mut().unwrap().reverse();
    let resp = gateway.chat(None, &follow);
    assert_eq!(resp.status, 200);
    let v = resp.json();
    assert_eq!(v["choices"][0]["finish_reason"], "tool_calls");
    assert!(v["choices"][0]["message"]["content"].is_null() || v["choices"][0]["message"]["content"] == "");
    let second = calls_of_whole(&v);
    assert_eq!(second.len(), 1);
    assert_eq!((second[0].1.as_str(), second[0].2.as_str()), ("list_folders", "{}"));
    assert_ne!(second[0].0, s.calls[0].0);
    assert!(pid_alive(pid));

    // Its result ends the turn: the answer, and the whole turn's usage.
    let mut history = first.clone();
    history.push(json!({"role": "assistant", "content": null, "tool_calls": [{"id": s.calls[0].0, "type": "function",
        "function": {"name": "search_mail", "arguments": s.calls[0].2}}]}));
    history.push(json!({"role": "tool", "tool_call_id": s.calls[0].0, "content": "2 invoices"}));
    let resp = gateway.chat(None, &for_codex(follow_up(&history, &second, &[(0, "Inbox, Archive")], false)));
    let v = resp.json();
    assert_eq!(v["choices"][0]["message"]["content"], "search_mail=2 invoices;list_folders=Inbox, Archive;");
    assert_eq!(v["choices"][0]["finish_reason"], "stop");
    assert_eq!(v["usage"]["prompt_tokens"], 3420);

    let records = gateway.records();
    assert_eq!(records.len(), 1, "one process for the whole conversation");
    let calls = records[0]["calls"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|c| c["status"] == 200 && c["is_error"] == false));
    gateway.assert_no_cli_left();
    assert!(!gateway.stop().contains("invoice"));
}

/// A Codex that does not know the setting for a later hand-back ends at once over it. The gateway
/// hears that with the catalog, so the run goes without the setting and is never refused.
#[test]
fn a_codex_that_does_not_know_the_late_hand_back_runs_without_it() {
    let gateway =
        codex_gateway(json!([{"when": "Find my invoices", "steps": tool_steps()}]), &["--followup-timeout", "8"]);
    std::fs::write(gateway.dir.join("no-exec-yield"), "").unwrap();
    let body = json!({"model": CODEX_MODEL, "messages": [user("Find my invoices")], "tools": tools()});
    let v = gateway.chat(None, &body).json();
    assert_eq!(v["choices"][0]["finish_reason"], "tool_calls", "{v}");
    let records = gateway.wait_records(1);
    assert_eq!(records[0]["tool_timeout_sec"], "23");
    assert!(records[0]["exec_yield_ms"].is_null(), "{}", records[0]["exec_yield_ms"]);
    // Only the catalog was asked with it: no run was started that could end over it.
    assert_eq!(std::fs::read_to_string(gateway.dir.join("refused.log")).unwrap(), "debug\n");
    wait_for("the operator is told", || gateway.log().contains("this Codex CLI does not take"));
    let log = gateway.stop();
    assert!(log.contains("features.code_mode.default_exec_yield_time_ms=53000") && !log.contains("invoice"));
}

/// Calls the model makes together reach the client together, on the Messages route too; a
/// client that takes one call at a time gets the first, and the model is told of the other.
#[test]
fn calls_made_together_are_one_turn() {
    let together = json!([
        {"tools": [{"name": "search_mail", "input": {"query": "a"}}, {"name": "list_folders", "input": {}}],
            "together": true, "no_call_id": true},
        {"echo": true}
    ]);
    let twice = json!([
        {"tools": [{"name": "search_mail", "input": {"query": "a"}}, {"name": "search_mail", "input": {"query": "b"}}],
            "together": true},
        {"echo": true}
    ]);
    let gateway = codex_gateway(
        json!([{"when": "Both at once", "steps": together}, {"when": "One at a time", "steps": twice}]),
        &["--followup-timeout", "8"],
    );
    let anthropic_tools = json!([
        {"name": "search_mail", "description": "Search.", "input_schema": {"type": "object",
            "properties": {"query": {"type": "string"}}}},
        {"name": "list_folders", "description": "List.", "input_schema": {"type": "object", "properties": {}}}
    ]);
    let first = json!({"role": "user", "content": "Both at once"});
    let body = json!({"model": CODEX_MODEL, "max_tokens": 1024, "messages": [first], "tools": anthropic_tools});
    let v = messages_route(&gateway, &body).json();
    assert_eq!(v["stop_reason"], "tool_use");
    let uses: Vec<&Value> = v["content"].as_array().unwrap().iter().filter(|b| b["type"] == "tool_use").collect();
    assert_eq!(uses.len(), 2, "{v}");
    let mut names: Vec<&str> = uses.iter().map(|u| u["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["list_folders", "search_mail"]);
    assert!(uses.iter().all(|u| u["id"].as_str().unwrap().starts_with("toolu_01")));
    let results: Vec<Value> = uses
        .iter()
        .map(|u| json!({"type": "tool_result", "tool_use_id": u["id"], "content": format!("R-{}", u["name"].as_str().unwrap())}))
        .collect();
    let body = json!({"model": CODEX_MODEL, "max_tokens": 1024, "tools": anthropic_tools, "messages": [
        first, {"role": "assistant", "content": v["content"]}, {"role": "user", "content": results}]});
    let v = messages_route(&gateway, &body).json();
    assert_eq!(v["content"][0]["text"], "search_mail=R-search_mail;list_folders=R-list_folders;");
    assert_eq!(v["stop_reason"], "end_turn");
    assert_eq!(gateway.records().len(), 1);

    let first = vec![user("One at a time")];
    let body = json!({"model": CODEX_MODEL, "messages": first, "tools": tools(), "parallel_tool_calls": false});
    let v = gateway.chat(None, &body).json();
    let calls = calls_of_whole(&v);
    assert_eq!(calls.len(), 1);
    let mut body = for_codex(follow_up(&first, &calls, &[(0, "found")], false));
    body["parallel_tool_calls"] = json!(false);
    let text = gateway.chat(None, &body).json()["choices"][0]["message"]["content"].as_str().unwrap().to_string();
    assert!(text.contains("search_mail=found;"), "{text}");
    assert!(text.contains("search_mail!=the client takes one tool call at a time"), "{text}");
    gateway.assert_no_cli_left();
}

#[test]
fn calls_that_cannot_be_handed_on_and_a_client_that_never_answers() {
    let gateway = codex_gateway(
        json!([
            {"when": "Call a stranger", "steps": [{"tools": [{"name": "delete_everything", "input": {}}]}, {"echo": true}]},
            {"when": "Call badly", "steps": [{"tools": [{"name": "search_mail", "arguments": [1, 2]}]}, {"echo": true}]},
            {"when": "Find my invoices", "steps": tool_steps()},
        ]),
        &["--followup-timeout", "1"],
    );
    // A tool the request never offered: the model is told, the client hears nothing of it.
    let body = json!({"model": CODEX_MODEL, "messages": [user("Call a stranger")], "tools": tools()});
    let v = gateway.chat(None, &body).json();
    assert_eq!(v["choices"][0]["message"]["content"], "delete_everything!=this tool is not one the client offers;");
    assert_eq!(v["choices"][0]["finish_reason"], "stop");
    // Arguments that are no JSON object are not made into a call of the gateway's own making.
    let body = json!({"model": CODEX_MODEL, "messages": [user("Call badly")], "tools": tools()});
    let resp = gateway.chat(None, &body);
    assert_eq!(resp.status, 502);
    assert_eq!(
        resp.json()["error"]["message"],
        "the model made a tool call whose arguments are too large or not a JSON object"
    );

    // No results in time: the run and its process end.
    let body = json!({"model": CODEX_MODEL, "messages": [user("Find my invoices")], "tools": tools()});
    let v = gateway.chat(None, &body).json();
    let calls = calls_of_whole(&v);
    assert_eq!(calls.len(), 1);
    wait_for("the parked run ends", || gateway.log().contains("no tool results in time"));
    gateway.assert_no_cli_left();
    // The results come too late: the conversation goes on in a fresh run, as for Claude.
    let late = for_codex(follow_up(&[user("Find my invoices")], &calls, &[(0, "late")], false));
    assert_eq!(gateway.chat(None, &late).status, 200);
    assert_eq!(gateway.wait_records(4).len(), 4);
}

fn image_steps() -> Value {
    json!([{"text": "Here it is."}, {"image": "png"}, {"image": "text"}, {"image": "jpeg"}])
}

const FORM_BOUNDARY: &str = "gateway:test-boundary";

fn post_image_form(gateway: &Gateway, path: &str, parts: &[(&str, &[u8])]) -> Resp {
    let mut body = Vec::new();
    for (disposition, bytes) in parts {
        write!(body, "--{FORM_BOUNDARY}\r\nContent-Disposition: form-data; {disposition}\r\n\r\n").unwrap();
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    write!(body, "--{FORM_BOUNDARY}--\r\n").unwrap();
    send_image_form(gateway, path, &body)
}

fn send_image_form(gateway: &Gateway, path: &str, body: &[u8]) -> Resp {
    let mut client = TcpStream::connect(gateway.addr).unwrap();
    client.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    write!(
        client,
        "POST {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\
        Content-Type: multipart/form-data; boundary=\"{FORM_BOUNDARY}\"\r\nContent-Length: {}\r\n\r\n",
        gateway.addr,
        body.len()
    )
    .unwrap();
    client.write_all(body).unwrap();
    let mut answer = Vec::new();
    client.read_to_end(&mut answer).unwrap();
    parse_response(&answer)
}

fn png_bytes() -> Vec<u8> {
    model_gateway::image::Image::from_base64("image/png", PNG, &model_gateway::config::Limits::default())
        .unwrap()
        .bytes()
        .unwrap()
}

/// Keep a tiny PNG body and give it a checksummed IHDR with the requested dimensions.
fn png_header_dimensions(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = png_bytes();
    bytes[16..20].copy_from_slice(&width.to_be_bytes());
    bytes[20..24].copy_from_slice(&height.to_be_bytes());
    let mut crc = u32::MAX;
    for &byte in &bytes[12..29] {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320u32 & 0u32.wrapping_sub(crc & 1));
        }
    }
    bytes[29..33].copy_from_slice(&(!crc).to_be_bytes());
    bytes
}

fn fixture_gateway(pixels: &RgbImage) -> (Gateway, Vec<u8>) {
    let gateway = codex_gateway(json!([{"when": "Draw", "steps": [{"image": "fixture"}]}]), &[]);
    let mut fixture = Vec::new();
    PngEncoder::new(&mut fixture)
        .write_image(pixels.as_raw(), pixels.width(), pixels.height(), ExtendedColorType::Rgb8)
        .unwrap();
    std::fs::write(gateway.dir.join("generated-fixture.png"), &fixture).unwrap();
    (gateway, fixture)
}

fn draw(gateway: &Gateway, mut options: Value) -> Resp {
    options["prompt"] = json!("Draw");
    gateway.request("POST", IMAGES, None, Some(&options.to_string()))
}

fn output_bytes(item: &Value, media: &str) -> Vec<u8> {
    let limits = model_gateway::config::Limits::default();
    let image = if let Some(url) = item["url"].as_str() {
        model_gateway::image::Image::from_url(url, &limits).unwrap()
    } else {
        model_gateway::image::Image::from_base64(media, item["b64_json"].as_str().unwrap(), &limits).unwrap()
    };
    assert_eq!(image.media_type, media);
    image.bytes().unwrap()
}

fn texture(width: u32, height: u32) -> RgbImage {
    let mut seed = 1u32;
    RgbImage::from_fn(width, height, |_, _| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let [r, g, b, _] = seed.to_le_bytes();
        Rgb([r, g, b])
    })
}

#[test]
fn images_generation_returns_one_base64_image_with_the_first_codex_model() {
    let prompt = "Draw a square bridge";
    let gateway = codex_gateway(json!([{"when": prompt, "steps": image_steps()}]), &["--codex-model", "gpt-second"]);
    let request = json!({"prompt": prompt, "n": 1});
    let response = gateway.request("POST", IMAGES, None, Some(&request.to_string()));
    assert_eq!(response.status, 200, "{}", response.body);
    let result = response.json();
    assert!(result["created"].as_u64().is_some_and(|t| t.abs_diff(model_gateway::keys::now()) < 60));
    assert_eq!(
        result,
        json!({"created": result["created"], "data": [{"b64_json": PNG}],
        "size": "1x1", "output_format": "png", "quality": "auto", "background": "auto"})
    );
    let records = gateway.records();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert!(args_of(record).windows(2).any(|pair| pair == ["-m", CODEX_MODEL]));
    assert_eq!(record["prompt"], prompt);
    let system = record["system"].as_str().unwrap();
    assert!(system.contains("(image_gen) exactly once"), "{system}");
    assert!(record["mcp_url"].is_null() && !args_of(record).iter().any(|arg| arg.contains(prompt)));
    gateway.assert_no_cli_left();
    assert!(!Path::new(record["generated_dir"].as_str().unwrap()).exists());
}

#[test]
fn images_generation_resizes_to_1024_square_with_a_center_crop() {
    let pixels = RgbImage::from_fn(1254, 836, |x, y| {
        if x < 209 {
            Rgb([255, 0, 0])
        } else if x >= 1045 {
            Rgb([0, 0, 255])
        } else if y < 418 {
            Rgb([0, 255, 0])
        } else {
            Rgb([255, 255, 0])
        }
    });
    let (gateway, _) = fixture_gateway(&pixels);
    let response = draw(&gateway, json!({"size":"1024x1024", "quality":"high", "background":"opaque"}));
    assert_eq!(response.status, 200, "{}", response.body);
    let output = response.json();
    assert_eq!(output["size"], "1024x1024");
    assert_eq!(output["output_format"], "png");
    assert_eq!(output["quality"], "high");
    assert_eq!(output["background"], "opaque");
    let file = output_bytes(&output["data"][0], "image/png");
    let rendered = image::load_from_memory(&file).unwrap().into_rgb8();
    assert_eq!(rendered.dimensions(), (1024, 1024));
    for x in [8, 512, 1015] {
        assert_eq!(rendered.get_pixel(x, 256).0, [0, 255, 0]);
        assert_eq!(rendered.get_pixel(x, 768).0, [255, 255, 0]);
    }
    assert!(gateway.records()[0]["system"].as_str().unwrap().contains("1024x1024"));
}

#[test]
fn images_generation_auto_preserves_png_bytes_and_dimensions() {
    let (gateway, source) = fixture_gateway(&texture(141, 80));
    let response = draw(&gateway, json!({"size": "auto", "response_format":"url"}));
    assert_eq!(response.status, 200, "{}", response.body);
    let output = response.json();
    assert_eq!(output["size"], "141x80");
    assert_eq!(output["output_format"], "png");
    let encoded = output_bytes(&output["data"][0], "image/png");
    assert_eq!(encoded, source);
}

#[test]
fn images_png_passthrough_rejects_a_corrupt_pixel_stream() {
    let (gateway, mut png) = fixture_gateway(&texture(72, 72));
    let body = png.windows(4).position(|b| b == b"IDAT").unwrap() + 4;
    png[body] ^= 0x80;
    std::fs::write(gateway.dir.join("generated-fixture.png"), png).unwrap();
    let r = draw(&gateway, json!({"size":"auto"}));
    assert_eq!(r.status, 502, "{}", r.body);
    assert_eq!(r.json()["error"]["code"], "image_processing_failed");
}

#[test]
fn images_generation_jpeg_uses_compression_and_is_smaller_than_png() {
    let (gateway, png) = fixture_gateway(&texture(320, 192));
    let jpeg = |options| {
        let response = draw(&gateway, options);
        assert_eq!(response.status, 200, "{}", response.body);
        let output = response.json();
        assert_eq!(output["output_format"], "jpeg");
        assert_eq!(output["size"], "320x192");
        let bytes = output_bytes(&output["data"][0], "image/jpeg");
        assert!(bytes.starts_with(b"\xff\xd8\xff"));
        assert_eq!(image::load_from_memory(&bytes).unwrap().into_rgb8().dimensions(), (320, 192));
        bytes
    };
    let normal = jpeg(json!({"output_format":"jpeg"}));
    let low = jpeg(json!({"output_format":"jpeg", "output_compression":30, "response_format":"url"}));
    assert!(low.len() < normal.len() && normal.len() < png.len());
}

#[test]
fn images_generation_webp_honors_compression_and_data_url_mime() {
    let (gateway, _) = fixture_gateway(&texture(96, 64));
    let webp = |quality| {
        let response =
            draw(&gateway, json!({"output_format":"webp", "output_compression":quality, "response_format":"url"}));
        assert_eq!(response.status, 200, "{}", response.body);
        let output = response.json();
        assert_eq!(output["output_format"], "webp");
        assert_eq!(output["size"], "96x64");
        let file = output_bytes(&output["data"][0], "image/webp");
        assert!(file.starts_with(b"RIFF") && &file[8..12] == b"WEBP");
        assert_eq!(image::load_from_memory(&file).unwrap().into_rgb8().dimensions(), (96, 64));
        file
    };
    assert!(webp(0).len() < webp(100).len());
}

#[test]
fn images_generation_validates_dimensions_format_and_compression_before_a_run() {
    let gateway = codex_gateway(plain(), &[]);
    for (options, param) in [
        (json!({"size":"63x1024"}), "size"),
        (json!({"size":"1024x4097"}), "size"),
        (json!({"size":"portrait"}), "size"),
        (json!({"output_format":"gif"}), "output_format"),
        (json!({"output_format":"jpeg", "output_compression":101}), "output_compression"),
        (json!({"output_format":"webp", "output_compression":-1}), "output_compression"),
        (json!({"output_format":"png", "output_compression":50}), "output_compression"),
        (json!({"output_format":"jpeg", "background":"transparent"}), "background"),
    ] {
        let response = draw(&gateway, options.clone());
        assert_eq!(response.status, 400, "{options}: {}", response.body);
        assert_eq!(response.json()["error"]["param"], param);
    }
    assert!(gateway.records().is_empty());
}

#[test]
fn images_generation_applies_max_image_bytes_to_the_encoded_result() {
    let gateway = codex_gateway(json!([{"when": "Draw", "steps": [{"image": "png"}]}]), &["--max-image-bytes", "80"]);
    let response = draw(&gateway, json!({"size":"64x64", "output_format":"jpeg"}));
    assert_eq!(response.status, 502, "{}", response.body);
    assert_eq!(response.json()["error"]["code"], "image_output_too_large");
}

#[test]
fn images_generation_rejects_oversized_source_dimensions_before_resizing() {
    let (gateway, _) = fixture_gateway(&texture(8193, 1));
    let response = draw(&gateway, json!({"size":"64x64"}));
    assert_eq!(response.status, 502, "{}", response.body);
    assert_eq!(response.json()["error"]["code"], "image_output_too_large");
}

#[test]
fn images_generation_accepts_aliases_and_returns_an_inline_url() {
    let gateway = codex_gateway(
        json!([{"when": "Draw", "steps": [{"image": "png"}]}]),
        &["--codex-model", "gpt-second", "--image-model", "gpt-second"],
    );
    let image_url = json!([{"url": format!("data:image/png;base64,{PNG}")}]);
    for (model, expected) in [("gpt-image-1", "gpt-second"), ("dall-e-3", "gpt-second"), (CODEX_MODEL, CODEX_MODEL)] {
        let prompt = format!("Draw {model}");
        let request = json!({"prompt": prompt, "model": model, "quality": "high",
            "background": "transparent", "response_format": "url", "user": "end-user",
            "ignored_field": true});
        let response = gateway.request("POST", "/images/generations", None, Some(&request.to_string()));
        assert_eq!(response.status, 200, "{}", response.body);
        assert_eq!(response.json()["data"], image_url);
        let record = gateway.records().into_iter().find(|r| r["prompt"] == prompt).unwrap();
        assert!(args_of(&record).windows(2).any(|pair| pair == ["-m", expected]));
        let system = record["system"].as_str().unwrap();
        for instruction in ["high", "transparent"] {
            assert!(system.contains(instruction), "{system}");
        }
        assert!(!system.contains("end-user"));
    }
    let listed = gateway.request("GET", "/v1/models", None, None).json();
    assert!(!listed["data"].as_array().unwrap().iter().any(|m| m["id"] == "gpt-image-1" || m["id"] == "dall-e-3"));
}

#[test]
fn images_generation_rejects_unknown_models_and_out_of_range_counts() {
    let gateway = codex_gateway(plain(), &[]);
    for (body, param) in [
        (json!({"prompt": "Draw", "model": "not-served"}), "model"),
        (json!({"prompt": "Draw", "model": "claude-sonnet-unknown"}), "model"),
        (json!({"prompt": "Draw", "n": 0}), "n"),
        (json!({"prompt": "Draw", "n": 5}), "n"),
        (json!({"prompt": "Draw", "size": "0x1024"}), "size"),
        (json!({"prompt": "Draw", "response_format": "jpeg"}), "response_format"),
        (json!({}), "prompt"),
    ] {
        let r = gateway.request("POST", IMAGES, None, Some(&body.to_string()));
        assert_eq!(r.status, 400, "{body}: {}", r.body);
        assert_eq!(r.json()["error"]["param"], param);
    }
    assert!(gateway.records().is_empty());

    let claude_only = Gateway::start(script(plain()), &[], None);
    let r = claude_only.request("POST", IMAGES, None, Some(r#"{"prompt":"Draw"}"#));
    assert_eq!(r.status, 404, "{}", r.body);
    assert!(r.json()["error"]["message"].as_str().unwrap().contains("needs the Codex CLI"));
    assert!(claude_only.records().is_empty());
}

#[test]
fn images_generation_falls_back_for_claude_model_ids() {
    let gateway = codex_gateway(
        json!([{"when": "Draw", "steps": [{"image": "png"}]}]),
        &["--model", "custom-claude", "--codex-model", "gpt-second", "--image-model", "gpt-second"],
    );
    for model in [
        "default",
        "haiku",
        "sonnet[1m]",
        "opus",
        "fable",
        "claude-haiku-4-5-20251001",
        "claude-3-5-sonnet-20241022[1m]",
        "claude-opus-4-6[1m]",
        "custom-claude",
    ] {
        let body = json!({"prompt": "Draw", "model": model});
        let r = gateway.request("POST", IMAGES, None, Some(&body.to_string()));
        assert_eq!(r.status, 200, "{model}: {}", r.body);
        assert_eq!(r.json()["data"], json!([{"b64_json": PNG}]));
    }
    for record in gateway.records() {
        assert!(args_of(&record).windows(2).any(|pair| pair == ["-m", "gpt-second"]));
    }
}

#[test]
fn images_generation_runs_four_times_with_one_slot_and_counts_each_run() {
    let keys = unique_dir().join("keys.json");
    let mut args = codex_args().to_vec();
    args.extend(["--max-runs", "1", "--keys", keys.to_str().unwrap()]);
    let gateway = Gateway::start(script(json!([{"when": "Draw", "steps": [{"image": "png"}]}])), &args, None);
    let admin = AdminGateway::local(gateway.dir.join("state"), None);
    let key = admin.create_key(&NewKey { label: "phone".into(), max_runs: Some(1), ..Default::default() }).unwrap();
    let r = gateway.request("POST", IMAGES, Some(&key.key), Some(r#"{"prompt":"Draw","n":4}"#));
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["data"], Value::Array(vec![json!({"b64_json": PNG}); 4]));
    assert_eq!(gateway.records().len(), 4);
    let usage = admin.usage(1).unwrap();
    let row = usage.by_route.iter().find(|r| r.name == "images").unwrap();
    assert_eq!((row.counts.requests, row.counts.runs, row.counts.errors, row.counts.output), (1, 4, 0, 36));
    let _ = std::fs::remove_dir_all(keys.parent().unwrap());
}

#[test]
fn images_edits_accept_multipart_images_and_mask_in_order() {
    let gateway = codex_gateway(json!([{"when": "Make it blue", "steps": [{"image": "png"}]}]), &[]);
    let png = png_bytes();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut jpeg).encode(&[0, 0, 0], 1, 1, ExtendedColorType::Rgb8).unwrap();
    write!(jpeg, "\r\n--{FORM_BOUNDARY}--not-a-delimiter\r\n").unwrap();
    let r = post_image_form(
        &gateway,
        "/v1/images/edits",
        &[
            (r#"name="prompt""#, b"Make it blue"),
            (r#"filename="../one;\".png"; name="image""#, &png),
            (r#"name="image[]"; filename="two.jpg""#, &jpeg),
            (r#"name="mask"; filename="mask.png""#, &png),
            (r#"name="model""#, b"sonnet[1m]"),
            (r#"name="n""#, b"2"),
            (r#"name="size""#, b"64x96"),
            (r#"name="quality""#, b"high"),
            (r#"name="background""#, b"transparent"),
        ],
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let output = r.json();
    assert_eq!(output["size"], "64x96");
    let data = output["data"].as_array().unwrap();
    assert_eq!(data.len(), 2);
    for item in data {
        let file = output_bytes(item, "image/png");
        assert_eq!(image::load_from_memory(&file).unwrap().into_rgb8().dimensions(), (64, 96));
    }
    let records = gateway.records();
    assert_eq!(records.len(), 2);
    for record in records {
        let images = record["images"].as_array().unwrap();
        assert_eq!(images.len(), 3);
        assert_eq!(images[0]["head"], "89504e470d0a1a0a");
        assert_eq!(images[1]["head"].as_str().unwrap().get(..8), Some("ffd8ffe0"));
        assert_eq!(images[1]["bytes"], jpeg.len());
        assert_eq!(images[2]["head"], images[0]["head"]);
        assert!(images.iter().all(|i| !i["path"].as_str().unwrap().contains("mask.png")));
        let prompt = record["prompt"].as_str().unwrap();
        assert!(prompt.contains("Mask for the first input image: [image 3]"), "{prompt}");
        let system = record["system"].as_str().unwrap();
        for fragment in ["Edit the attached", "Transparent areas are where to edit", "64x96", "high"] {
            assert!(system.contains(fragment), "{system}");
        }
    }
}

#[test]
fn images_edits_accept_inline_json_and_enforce_upload_limits() {
    let gateway = codex_gateway(
        json!([{"when": "Change", "steps": [{"image": "png"}]}]),
        &["--max-images", "2", "--max-image-bytes", "80"],
    );
    let path = "/images/edits";
    let image = json!({"image_url": format!("data:image/png;base64,{PNG}")});
    let post = |body: Value| gateway.request("POST", path, None, Some(&body.to_string()));
    let r = post(json!({"prompt": "Change", "images": [image], "mask": image}));
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["data"], json!([{"b64_json": PNG}]));
    assert_eq!(gateway.records()[0]["images"].as_array().unwrap().len(), 2);

    let r = post(json!({"prompt": "Change", "images": [image, image], "mask": image}));
    assert_eq!(r.json()["error"]["code"], "too_many_images");
    let r = post(json!({"prompt": "Change", "images": [{"image_url": "https://example.invalid/image.png"}]}));
    assert_eq!(r.json()["error"]["code"], "image_url_not_supported");

    let mut large = png_bytes();
    large.resize(81, 0);
    let large_url = format!("data:image/png;base64,{}", model_gateway::image::encode(&large));
    let r = post(json!({"prompt": "Change", "images": [{"image_url": large_url}]}));
    assert_eq!(r.json()["error"]["code"], "image_too_large");
    let r = post_image_form(&gateway, path, &[(r#"name="prompt""#, b"Change"), (r#"name="image""#, &large)]);
    assert_eq!(r.json()["error"]["code"], "image_too_large");
    let bad = format!("--{FORM_BOUNDARY}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nChange");
    assert_eq!(send_image_form(&gateway, path, bad.as_bytes()).status, 400);
    assert_eq!(gateway.records().len(), 1);
}

#[test]
fn images_validate_attachment_headers_and_the_combined_decoded_budget_before_codex() {
    let gateway = codex_gateway(plain(), &[]);
    let png_url =
        |bytes: &[u8]| json!({"image_url": format!("data:image/png;base64,{}", model_gateway::image::encode(bytes))});
    let big = png_header_dimensions(4097, 4096);
    let at_limit = png_header_dimensions(4096, 4096);
    let post = |body: Value| gateway.request("POST", "/v1/images/edits", None, Some(&body.to_string()));
    let r = post(json!({"prompt":"Edit", "images":[png_url(&big)]}));
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(r.json()["error"]["param"], "images");
    assert!(r.body.contains("attachment dimensions"));
    let r = post_image_form(
        &gateway,
        "/v1/images/edits",
        &[(r#"name="prompt""#, b"Edit"), (r#"name="image""#, &png_bytes()), (r#"name="mask""#, &big)],
    );
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(r.json()["error"]["param"], "mask");
    assert!(r.body.contains("attachment dimensions"));

    // Each of these headers is within the per-image limit. The mask tips the aggregate over.
    let r =
        post(json!({"prompt":"Edit", "images":[png_url(&at_limit), png_url(&at_limit)], "mask":png_url(&png_bytes())}));
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(r.json()["error"]["param"], "mask");
    assert!(r.body.contains("combined 128 MiB"));
    let r = post_image_form(&gateway, "/v1/images/variations", &[(r#"name="image""#, b"\x89PNG\r\n\x1a\n")]);
    assert_eq!(r.status, 400, "{}", r.body);
    assert!(r.body.contains("readable image header"));
    assert!(gateway.records().is_empty());
}

#[test]
fn images_multipart_limits_parts_including_ignored_fields() {
    let gateway = codex_gateway(json!([{"when":"Create a variation", "steps":[{"image":"png"}]}]), &[]);
    let png = png_bytes();
    let mut parts = vec![(r#"name="ignored""#, b"skip".as_slice()); 64];
    parts.push((r#"name="image""#, &png));
    let r = post_image_form(&gateway, "/v1/images/variations", &parts);
    assert_eq!(r.status, 400, "{}", r.body);
    assert!(r.body.contains("at most 64 parts"));
    assert!(gateway.records().is_empty());
    let r = post_image_form(&gateway, "/v1/images/variations", &parts[1..]);
    assert_eq!(r.status, 200, "{}", r.body);
}

#[test]
fn images_reject_streaming_on_json_and_multipart_routes_before_codex() {
    let gateway = codex_gateway(plain(), &[]);
    let edit = json!({"prompt":"Edit", "images":[{"image_url":format!("data:image/png;base64,{PNG}")}], "stream":true});
    for r in [
        draw(&gateway, json!({"stream":true})),
        gateway.request("POST", "/v1/images/edits", None, Some(&edit.to_string())),
        post_image_form(
            &gateway,
            "/v1/images/variations",
            &[(r#"name="image""#, &png_bytes()), (r#"name="stream""#, b"true")],
        ),
    ] {
        assert_eq!(r.status, 400, "{}", r.body);
        assert_eq!(r.json()["error"]["param"], "stream");
        assert_eq!(r.json()["error"]["message"], "streaming image responses are not supported");
    }
    assert!(gateway.records().is_empty());
}

#[test]
fn images_variations_pass_the_source_to_codex_and_return_an_inline_url() {
    let gateway = codex_gateway(json!([{"when": "Create a variation", "steps": [{"image": "png"}]}]), &[]);
    let r = post_image_form(
        &gateway,
        "/v1/images/variations",
        &[
            (r#"name="image"; filename="one.png""#, &png_bytes()),
            (r#"name="model""#, b"dall-e-2"),
            (r#"name="response_format""#, b"url"),
            (r#"name="output_format""#, b"webp"),
            (r#"name="output_compression""#, b"65"),
            (r#"name="size""#, b"96x64"),
        ],
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let output = r.json();
    assert_eq!(output["output_format"], "webp");
    assert_eq!(output["size"], "96x64");
    let file = output_bytes(&output["data"][0], "image/webp");
    assert_eq!(image::load_from_memory(&file).unwrap().into_rgb8().dimensions(), (96, 64));
    let record = &gateway.records()[0];
    assert_eq!(record["images"].as_array().unwrap().len(), 1);
    assert!(record["prompt"].as_str().unwrap().contains("[image 1]"));
    assert!(record["system"].as_str().unwrap().contains("source for a variation"));
    let r = post_image_form(&gateway, "/images/variations", &[(r#"name="n""#, b"1")]);
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["error"]["param"], "image");
}

#[test]
fn images_generation_reports_a_missing_image_and_accounts_for_the_turn() {
    let gateway = codex_gateway(plain(), &[]);
    let request = json!({"prompt": "Say hello", "size": "auto", "response_format": "b64_json"});
    let r = gateway.request("POST", IMAGES, None, Some(&request.to_string()));
    assert_eq!(r.status, 502, "{}", r.body);
    assert_eq!(
        r.json()["error"],
        json!({"type": "server_error", "code": "no_image_generated", "param": null,
        "message": "Hello from the fake Codex."})
    );
    let usage = AdminGateway::local(gateway.dir.join("state"), None).usage(1).unwrap();
    let row = usage.by_route.iter().find(|r| r.name == "images").unwrap();
    assert_eq!((row.counts.requests, row.counts.runs, row.counts.errors), (1, 1, 1));
    assert_eq!((row.counts.input, row.counts.cache_read, row.counts.output), (20, 3400, 9));
    let log = gateway.stop();
    assert!(log.contains("POST /v1/images/generations 502"));
    assert!(!log.contains("Say hello") && !log.contains("Hello from the fake Codex."));
}

#[test]
fn images_report_moderation_stage_from_model_text_or_a_failed_turn() {
    const MESSAGE: &str = "The image was refused by OpenAI's content filter. Try rewording the prompt.";
    let reason = "tools safety filter blocked output";
    let live_reason = "I couldn’t generate the image because the image tool flagged the output for violence.";
    let output_with_prompt = "The image tool flagged the output for violence, so try changing the prompt.";
    let input_reason = "The image prompt was flagged for graphic violence.";
    let input_without_output = "There is no output because the prompt was rejected by the safety filter.";
    let unknown_reason = "The image was blocked by OpenAI’s content filter.";
    let generic_reason = "This was rejected as a result of our safety system.";
    let long_reason = format!("The image was blocked by OpenAI’s content filter. {}", "More context. ".repeat(30));
    let gateway = codex_gateway(
        json!([
            {"when": "Short reason", "steps": [{"text": reason}]},
            {"when": "Live wording", "steps": [{"text": live_reason}]},
            {"when": "Output and advice", "steps": [{"text": output_with_prompt}]},
            {"when": "Prompt wording", "steps": [{"text": input_reason}]},
            {"when": "Prompt with no picture", "steps": [{"text": input_without_output}]},
            {"when": "Unclear stage", "steps": [{"text": unknown_reason}]},
            {"when": "Generic reason", "steps": [{"text": generic_reason}]},
            {"when": "Long reason", "steps": [{"text": long_reason}]},
            {"when": "Create a variation", "steps": [{"error": "tools safety filter blocked output (CLI diagnostic)"}]},
            {"when": "Structured input", "steps": [{"error": {"code":"moderation_blocked",
                "moderation_details":{"moderation_stage":"input"}}}]},
            {"when": "Legacy code only", "steps": [{"error": {"code":"content_policy_violation"}}]},
        ]),
        &[],
    );
    let request = |prompt| gateway.request("POST", IMAGES, None, Some(&json!({"prompt": prompt}).to_string()));
    let short = request("Short reason");
    let long = request("Long reason");
    let failed = post_image_form(&gateway, "/v1/images/variations", &[(r#"name="image""#, &png_bytes())]);
    for (response, message, stage) in [
        (short, format!("{MESSAGE} {reason}"), Some("output")),
        (request("Live wording"), format!("{MESSAGE} {live_reason}"), Some("output")),
        (request("Output and advice"), format!("{MESSAGE} {output_with_prompt}"), Some("output")),
        (request("Prompt wording"), format!("{MESSAGE} {input_reason}"), Some("input")),
        (request("Prompt with no picture"), format!("{MESSAGE} {input_without_output}"), Some("input")),
        (request("Unclear stage"), format!("{MESSAGE} {unknown_reason}"), None),
        (request("Generic reason"), format!("{MESSAGE} {generic_reason}"), None),
        (long, MESSAGE.to_owned(), None),
        (failed, MESSAGE.to_owned(), Some("output")),
        (request("Structured input"), MESSAGE.to_owned(), Some("input")),
        (request("Legacy code only"), MESSAGE.to_owned(), None),
    ] {
        assert_image_moderation(response, &message, stage);
    }

    // The same terminal Codex error on a text route keeps its usual gateway error.
    let chat = gateway.chat(None, &json!({"model": CODEX_MODEL, "messages": [user("Create a variation")]}));
    assert_eq!(chat.status, 502);
    assert_eq!(chat.json()["error"]["message"], "the Codex CLI reported an error");
}

fn assert_image_moderation(response: Resp, message: &str, stage: Option<&str>) {
    assert_eq!(response.status, 400, "{}", response.body);
    let mut expected = json!({"type": "invalid_request_error", "code": "moderation_blocked",
        "param": null, "message": message});
    if let Some(stage) = stage {
        expected["moderation_details"] = json!({"moderation_stage": stage});
    }
    assert_eq!(response.json(), json!({"error": expected}));
    assert!(response.head.to_ascii_lowercase().contains("x-should-retry: false"));
}

#[test]
fn images_use_the_image_tool_result_as_moderation_evidence() {
    const MESSAGE: &str = "The image was refused by OpenAI's content filter. Try rewording the prompt.";
    let prompt_reason = "The prompt was rejected by the safety filter.";
    let gateway = codex_gateway(
        json!([
            {"when":"Output tool failure", "steps":[{"item":{"type":"mcp_tool_call", "tool":"image_gen",
                "status":"failed", "error":{"message":"safety policy violation"}}}]},
            {"when":"Input tool failure", "steps":[{"item":{"type":"image_generation", "status":"failed",
                "error":{"message":prompt_reason}}}]},
            {"when":"Successful tool", "steps":[{"item":{"type":"image_generation", "status":"completed"}},
                {"text":prompt_reason}]},
            {"when":"Tool diagnostic", "steps":[{"error":"image generation failed: blocked by the safety filter"}]},
            {"when":"Other tool", "steps":[{"item":{"type":"mcp_tool_call", "tool":"unrelated",
                "status":"failed", "error":{"message":"moderation rejected the image"}}}]},
        ]),
        &[],
    );
    let request = |prompt| gateway.request("POST", IMAGES, None, Some(&json!({"prompt": prompt}).to_string()));
    assert_image_moderation(request("Output tool failure"), MESSAGE, Some("output"));
    assert_image_moderation(request("Input tool failure"), MESSAGE, Some("input"));
    assert_image_moderation(request("Successful tool"), &format!("{MESSAGE} {prompt_reason}"), None);
    assert_image_moderation(request("Tool diagnostic"), MESSAGE, Some("output"));
    let other = request("Other tool");
    assert_eq!(other.status, 502, "{}", other.body);
    assert_eq!(other.json()["error"]["code"], "no_image_generated");
}

fn image_rollout(tool_message: &str) -> Value {
    json!([
        {"timestamp":"2026-12-05T13:37:00Z", "type":"event_msg", "payload":{
            "type":"item_completed", "item":{"type":"Extension", "kind":"image_gen.generation",
            "status":"failed", "revisedPrompt":"private revised prompt", "result":"", "failure":null}}},
        {"timestamp":"2026-12-05T13:37:00Z", "type":"response_item", "payload":{
            "type":"custom_tool_call", "call_id":"call_image", "name":"exec",
            "input":"await tools.image_gen__imagegen({prompt: 'private tool input'});"}},
        {"timestamp":"2026-12-05T13:37:00Z", "type":"response_item", "payload":{
            "type":"custom_tool_call_output", "call_id":"call_image", "output":format!("Script error:\n{tool_message}")}}
    ])
}

fn image_upstream_message(heading: &str, error: &Value) -> String {
    let body = serde_json::to_string_pretty(&json!({"error": error})).unwrap();
    format!("image generation failed: http {heading}: Some({})", json!(body))
}

#[test]
fn images_pass_through_the_recorded_moderation_error_for_both_stages() {
    let upstream = |stage, categories: Value| {
        json!({
            "message": "Your request was rejected by the safety system. If you believe this is an error, contact us at help.openai.com and include the request ID 1ef75cad-….",
            "type":"image_generation_user_error", "param":null, "code":"moderation_blocked",
            "moderation_details":{"moderation_stage":stage, "categories":categories}
        })
    };
    let output = upstream("output", json!(["other"]));
    let input = upstream("input", json!(["violence", "other"]));
    let gateway = codex_gateway(
        json!([
            {"when":"Output stage", "steps":[
                {"text":"I’m using the imagegen skill…"},
                {"text":"The image tool rejected the request. No illustration was generated."},
                {"rollout":image_rollout(&image_upstream_message("400 Bad Request", &output)), "after_turn":true}
            ]},
            {"when":"Input stage", "steps":[
                {"text":"The tool blocked the result."},
                {"rollout":image_rollout(&image_upstream_message("400 Bad Request", &input))}
            ]}
        ]),
        &[],
    );
    for (prompt, error) in [("Output stage", output), ("Input stage", input)] {
        let response = gateway.request("POST", IMAGES, None, Some(&json!({"prompt":prompt}).to_string()));
        assert_eq!(response.status, 400, "{}", response.body);
        assert_eq!(response.json(), json!({"error":error}));
    }
    let records = gateway.wait_records(2);
    for record in records {
        assert!(!record["args"].as_array().unwrap().iter().any(|arg| arg == "--ephemeral"));
        let home = Path::new(record["codex_home"].as_str().unwrap());
        assert_ne!(home, gateway.dir);
        let rollout = Path::new(record["rollout"].as_str().unwrap());
        assert!(rollout.starts_with(home));
        wait_for("the private rollout and run directory to be removed", || {
            !rollout.exists() && !home.parent().unwrap().parent().unwrap().exists()
        });
    }
    assert!(!gateway.dir.join("sessions").exists());
}

#[test]
fn images_use_rollout_failures_and_only_guess_with_a_missing_rollout() {
    let fallback = "tools safety filter blocked output";
    let non_json = "image generation failed: the image tool was unavailable";
    let unavailable = "The image service is unavailable";
    let server_error = image_upstream_message("503 Service Unavailable", &json!({"message":unavailable}));
    let unrelated = json!([{"type":"response_item", "payload":{
        "type":"custom_tool_call_output", "call_id":"unrelated", "output":format!("Script error:\n{server_error}")}}]);
    let gateway = codex_gateway(
        json!([
            {"when":"Plain failure", "steps":[{"rollout":image_rollout(non_json)}, {"text":fallback}]},
            {"when":"Server failure", "steps":[{"rollout":image_rollout(&server_error)}, {"error":"turn failed"}]},
            {"when":"Unrelated record", "steps":[{"rollout":unrelated}, {"text":fallback}]},
            {"when":"Missing recording", "steps":[{"text":fallback}]}
        ]),
        &[],
    );
    let request = |prompt| gateway.request("POST", IMAGES, None, Some(&json!({"prompt":prompt}).to_string()));
    for (prompt, message) in [("Plain failure", non_json), ("Server failure", unavailable)] {
        let response = request(prompt);
        assert_eq!(response.status, 502, "{}", response.body);
        assert_eq!(
            response.json()["error"],
            json!({"type":"server_error", "code":"image_tool_failed", "param":null, "message":message})
        );
    }
    let response = request("Unrelated record");
    assert_eq!(response.status, 502, "{}", response.body);
    assert_eq!(response.json()["error"]["code"], "no_image_generated");
    let response = request("Missing recording");
    assert_image_moderation(response,
        "The image was refused by OpenAI's content filter. Try rewording the prompt. tools safety filter blocked output",
        Some("output"));
}

#[test]
fn a_disconnected_image_run_removes_its_private_rollout() {
    let gateway = codex_gateway(
        json!([
            {"when":"Hang with rollout", "steps":[{"rollout":image_rollout("image generation failed: waiting")}, {"hang_ms":30000}]}
        ]),
        &[],
    );
    let client = send(gateway.addr, "POST", IMAGES, None, Some(r#"{"prompt":"Hang with rollout"}"#), false);
    let mut saved = None;
    wait_for("the fake CLI to write its rollout", || {
        saved =
            gateway.records().into_iter().find_map(|record| record["rollout"].as_str().map(std::path::PathBuf::from));
        saved.as_ref().is_some_and(|path| path.is_file())
    });
    let rollout = saved.unwrap();
    let root = rollout.ancestors().nth(7).unwrap();
    assert_ne!(root, gateway.dir);
    drop(client);
    wait_for("the disconnected run directory to be removed", || !root.exists());
}

#[test]
fn images_keep_other_empty_runs_at_502_and_return_successful_images() {
    let reason = "tools safety filter blocked output";
    let gateway = codex_gateway(
        json!([
            {"when": "Temporary block", "steps": [{"text": "Image generation was blocked by a rate limit."}]},
            {"when": "Unrelated filter", "steps": [{"text": "The image was not blocked by the safety filter."}]},
            {"when": "Other flag", "steps": [{"text":"The tool flagged the output for being too large."}]},
            {"when": "Retry notice", "steps": [{"dropped": reason}, {"text":"The connection was lost."}]},
            {"when": "Successful image", "steps": [{"text": reason}, {"image": "png"}]},
        ]),
        &[],
    );
    let request = |prompt| gateway.request("POST", IMAGES, None, Some(&json!({"prompt": prompt}).to_string()));
    for prompt in ["Temporary block", "Unrelated filter", "Other flag", "Retry notice"] {
        let response = request(prompt);
        assert_eq!(response.status, 502, "{prompt}: {}", response.body);
        assert_eq!(response.json()["error"]["code"], "no_image_generated");
    }
    let response = request("Successful image");
    assert_eq!(response.status, 200, "{}", response.body);
    assert_eq!(response.json()["data"], json!([{"b64_json": PNG}]));
}

#[test]
fn images_use_the_shared_error_mapping_for_failed_or_exited_runs() {
    let gateway = codex_gateway(
        json!([
            {"when":"Failed", "steps":[{"text":"The image was blocked by the safety filter."}, {"error":"connection lost"}]},
            {"when":"Exited", "steps":[{"text":"partial reply"}, {"exit":3}]},
        ]),
        &[],
    );
    for (prompt, expected) in
        [("Failed", "the Codex CLI reported an error"), ("Exited", "the Codex CLI ended without an answer")]
    {
        let response = gateway.request("POST", IMAGES, None, Some(&json!({"prompt":prompt}).to_string()));
        assert_eq!(response.status, 502, "{}", response.body);
        assert_eq!(response.json()["error"]["code"], "server_error");
        assert_eq!(response.json()["error"]["message"], expected);
        assert!(response.head.to_ascii_lowercase().contains("x-should-retry: true"));
    }
}

#[test]
fn images_admission_refuses_when_the_byte_budget_is_occupied_and_refunds_on_disconnect() {
    let gateway = codex_gateway(
        json!([
            {"when":"Hang", "steps":[{"hang_ms":30000}]}, {"when":"Draw", "steps":[{"image":"png"}]},
        ]),
        &["--max-image-bytes", "16777216", "--max-runs", "8"],
    );
    let first = send(gateway.addr, "POST", IMAGES, None, Some(r#"{"prompt":"Hang","n":4}"#), false);
    assert_eq!(gateway.wait_records(1).len(), 1);
    let response = draw(&gateway, json!({"n":4}));
    assert_eq!(response.status, 429, "{}", response.body);
    assert_eq!(response.json()["error"]["code"], "rate_limit_exceeded");
    assert!(response.head.to_ascii_lowercase().contains("retry-after: 1"));
    assert_eq!(gateway.records().len(), 1);
    drop(first);
    wait_for("image budget to be released", || {
        let r = draw(&gateway, json!({"n":4}));
        if r.status == 429 {
            return false;
        }
        assert_eq!(r.status, 200, "{}", r.body);
        assert_eq!(r.json()["data"].as_array().unwrap().len(), 4);
        true
    });
}

#[test]
fn images_generation_requires_auth_and_uses_the_chat_scope() {
    let files = unique_dir();
    let keys = files.join("keys.json");
    let mut args = codex_args().to_vec();
    args.extend(["--keys", keys.to_str().unwrap()]);
    let gateway = Gateway::start(script(json!([{"when": "Draw", "steps": [{"image": "png"}]}])), &args, None);
    let admin = AdminGateway::local(gateway.dir.join("state"), None);
    let make_key = |label: &str, routes, models| {
        admin.create_key(&NewKey { label: label.into(), routes, models, ..Default::default() }).unwrap()
    };
    let chat = make_key("chat only", Some(vec!["chat".into()]), Some(vec![CODEX_MODEL.into()]));
    let responses = make_key("responses only", Some(vec!["responses".into()]), None);
    let claude = make_key("claude only", Some(vec!["chat".into()]), Some(vec!["haiku".into()]));
    let all = make_key("all routes", None, None);
    let post = |key| gateway.request("POST", IMAGES, key, Some(r#"{"prompt":"Draw","model":"gpt-image-1"}"#));
    let denied = post(None);
    assert_eq!(denied.status, 401);
    assert!(denied.head.to_ascii_lowercase().contains("www-authenticate: bearer"));
    let denied = post(Some(&responses.key));
    assert_eq!(denied.status, 403);
    assert_eq!(denied.json()["error"]["message"], "this key may not use this route");
    let denied = gateway.request("POST", IMAGES, Some(&claude.key), Some(r#"{"prompt":"Draw","model":"haiku"}"#));
    assert_eq!(denied.status, 403);
    assert_eq!(denied.json()["error"]["message"], "this key may not use this model");
    assert_eq!(post(Some(&chat.key)).status, 200);
    assert_eq!(post(Some(&all.key)).status, 200);
    assert_eq!(gateway.records().len(), 2);
    let _ = std::fs::remove_dir_all(files);
}

#[test]
fn a_disconnected_images_request_releases_its_codex_run_slot() {
    let gateway = codex_gateway(
        json!([{"when": "Hang", "steps": [{"hang_ms": 30000}]}, {"when": "Draw", "steps": [{"image": "png"}]}]),
        &["--max-runs", "1"],
    );
    let stream = send(gateway.addr, "POST", IMAGES, None, Some(r#"{"prompt":"Hang","n":4}"#), false);
    let records = gateway.wait_records(1);
    let pid = records[0]["pid"].as_u64().unwrap() as u32;
    let status = AdminGateway::local(gateway.dir.join("state"), None).status().gateway.unwrap();
    assert_eq!(status.runs[0].route, "images");
    let draw = || gateway.request("POST", IMAGES, None, Some(r#"{"prompt":"Draw"}"#));
    assert_eq!(draw().status, 429);
    drop(stream);
    assert!(wait_gone(pid, Duration::from_secs(10)), "the Codex CLI outlived its client");
    wait_for("the end of the image run is logged", || gateway.log().contains("run ended: the client went away"));
    assert_eq!(draw().status, 200);
    assert_eq!(gateway.records().len(), 2);
}

#[test]
fn generated_images_come_back_in_the_answer_and_leave_the_machine() {
    let gateway = codex_gateway(
        json!([
            {"when": "Draw a bridge", "steps": image_steps()},
            {"when": "Only the picture", "steps": [{"image": "png"}]},
            {"when": "Draw and fail", "steps": [{"image": "png"}, {"error": "boom"}]},
        ]),
        &[],
    );
    let png = format!("![image](data:image/png;base64,{PNG})");
    let both = format!("Here it is.\n\n{png}\n\n![image](data:image/jpeg;base64,{JPEG})");

    // Whole and streamed, in the text; a stop sequence that is in the image's data cuts nothing.
    let body = json!({"model": CODEX_MODEL, "messages": [user("Draw a bridge")], "stop": ["iVBOR"], "max_tokens": 8});
    let v = gateway.chat(None, &body).json();
    assert_eq!(v["choices"][0]["message"]["content"].as_str().unwrap(), both);
    assert_eq!(v["choices"][0]["finish_reason"], "stop");
    let body = json!({"model": CODEX_MODEL, "stream": true, "messages": [user("Draw a bridge")]});
    let s = read_sse(&gateway.chat(None, &body).body);
    assert_eq!(s.text, both);
    assert!(s.done && s.error.is_none());
    let body = json!({"model": CODEX_MODEL, "max_tokens": 1024, "messages": [user("Draw a bridge")]});
    assert_eq!(messages_route(&gateway, &body).json()["content"][0]["text"].as_str().unwrap(), both);
    let body = json!({"model": CODEX_MODEL, "prompt": "Only the picture"});
    let v = gateway.request("POST", "/v1/completions", None, Some(&body.to_string())).json();
    assert_eq!(v["choices"][0]["text"].as_str().unwrap(), png, "no blank line before the only thing there is");

    // The Responses route: the same text, and an output item for each image.
    let body = json!({"model": CODEX_MODEL, "input": "Draw a bridge"});
    let v = gateway.request("POST", "/v1/responses", None, Some(&body.to_string())).json();
    let output = v["output"].as_array().unwrap();
    assert_eq!(output.len(), 3, "{v}");
    assert_eq!(output[0]["content"][0]["text"].as_str().unwrap(), both);
    assert_eq!(output[1]["type"], "image_generation_call");
    assert_eq!((&output[1]["status"], &output[1]["result"]), (&json!("completed"), &json!(PNG)));
    assert!(output[1]["id"].as_str().unwrap().starts_with("ig_"));
    assert_eq!(output[2]["result"], JPEG);
    let body = json!({"model": CODEX_MODEL, "stream": true, "input": "Draw a bridge"});
    let resp = gateway.request("POST", "/v1/responses", None, Some(&body.to_string()));
    let events: Vec<Value> =
        resp.body.lines().filter_map(|l| l.strip_prefix("data: ")).map(|d| serde_json::from_str(d).unwrap()).collect();
    let done: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "response.output_item.done" && e["item"]["type"] == "image_generation_call")
        .collect();
    assert_eq!(done.len(), 2);
    assert_eq!((&done[0]["output_index"], &done[0]["item"]["result"]), (&json!(1), &json!(PNG)));
    let last = events.last().unwrap();
    assert_eq!(last["type"], "response.completed");
    assert_eq!(last["response"]["output"].as_array().unwrap().len(), 3);

    // A run that fails after it generated one: nothing is sent, nothing is kept.
    let resp = gateway.chat(None, &json!({"model": CODEX_MODEL, "messages": [user("Draw and fail")]}));
    assert_eq!(resp.status, 502);
    gateway.assert_no_cli_left();
    let records = gateway.records();
    assert_eq!(records.len(), 7);
    for r in &records {
        let dir = r["generated_dir"].as_str().unwrap();
        assert!(dir.contains("generated_images") && !Path::new(dir).exists(), "{dir} was left behind");
    }
    assert!(gateway.dir.join("generated_images").exists(), "only the runs' own folders are removed");
    let log = gateway.stop();
    assert!(!log.contains(PNG) && !log.contains("iVBOR"));
}

#[test]
fn an_image_over_the_limit_is_left_out() {
    let steps = json!([{"text": "Two."}, {"image": "png", "bytes": 4000}, {"image": "png"}]);
    let gateway = codex_gateway(json!([{"when": "Draw a bridge", "steps": steps}]), &["--max-image-bytes", "1000"]);
    let v = gateway.chat(None, &json!({"model": CODEX_MODEL, "messages": [user("Draw a bridge")]})).json();
    assert_eq!(
        v["choices"][0]["message"]["content"].as_str().unwrap(),
        format!("Two.\n\n![image](data:image/png;base64,{PNG})")
    );
    gateway.assert_no_cli_left();
    let dir = gateway.records()[0]["generated_dir"].as_str().unwrap().to_string();
    assert!(!Path::new(&dir).exists());
}

#[test]
fn an_image_of_the_request_reaches_codex_as_a_file() {
    let gateway = codex_gateway(json!([{"when": "What is this", "steps": [{"text": "A dot."}]}]), &[]);
    let content = json!([
        {"type": "text", "text": "What is this? "},
        {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{PNG}")}},
        {"type": "text", "text": " And this? "},
        {"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{JPEG}")}}
    ]);
    let body = json!({"model": CODEX_MODEL, "messages": [{"role": "user", "content": content}]});
    let v = gateway.chat(None, &body).json();
    assert_eq!(v["choices"][0]["message"]["content"], "A dot.");
    let record = &gateway.wait_records(1)[0];
    // The text says where each image was; the images are files of the run's private directory.
    assert_eq!(record["prompt"], "What is this? [image 1] And this? [image 2]");
    let images = record["images"].as_array().unwrap();
    assert_eq!(images.len(), 2);
    assert_eq!((&images[0]["bytes"], &images[0]["head"]), (&json!(69), &json!("89504e470d0a1a0a")));
    assert_eq!((&images[1]["bytes"], &images[1]["head"]), (&json!(11), &json!("ffd8ffe000104a46")));
    let args = args_of(record);
    let n = args.len();
    assert_eq!((args[n - 4].as_str(), args[n - 2].as_str()), ("-i", "-i"), "the images are the last arguments");
    assert_eq!((&json!(args[n - 3]), &json!(args[n - 1])), (&images[0]["path"], &images[1]["path"]));
    assert!(args[n - 3].contains("model-gateway-") && args[n - 3].ends_with("image-1.png"));
    assert!(args[n - 1].ends_with("image-2.jpeg"));
    assert!(!args.iter().any(|a| a.contains(PNG) || a.contains("What is this")));
    gateway.assert_no_cli_left();
    assert!(!Path::new(&args[n - 3]).exists(), "the file went with the run's directory");
}

#[test]
fn check_and_status_show_the_codex_cli_and_its_models() {
    let dir = unique_dir();
    let state = dir.join("state");
    let out = operator_command()
        .args(["check", "--codex", "/opt/codex/bin/codex", "--codex-model", "gpt-6.2-sol", "--state-dir"])
        .arg(&state)
        .env_remove("MODEL_GATEWAY_KEY")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{text}");
    let line = text.lines().find(|l| l.starts_with("codex ")).unwrap();
    assert!(line.contains("codex") && line.contains("for gpt-6.2-sol"), "{line}");
    assert!(text.lines().any(|l| l.starts_with("models ") && l.ends_with("fable, gpt-6.2-sol")), "{text}");
    let out =
        operator_command().args(["check", "--state-dir"]).arg(&state).env_remove("MODEL_GATEWAY_KEY").output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("none (no --codex)"));
    let _ = std::fs::remove_dir_all(&dir);

    let gateway = codex_gateway(plain(), &[]);
    let status = |json: bool| {
        let mut command = operator_command();
        command.arg("status").arg("--state-dir").arg(gateway.dir.join("state"));
        if json {
            command.arg("--json");
        }
        String::from_utf8_lossy(&command.output().unwrap().stdout).into_owned()
    };
    let text = status(false);
    assert!(text.lines().any(|l| l.starts_with("codex: ") && l.ends_with(&format!("serves {CODEX_MODEL}"))), "{text}");
    let v: Value = serde_json::from_str(&status(true)).unwrap();
    assert_eq!(v["config"]["codex_models"], json!([CODEX_MODEL]));
    assert!(v["config"]["codex"].as_str().unwrap().contains("fake-codex"));
    assert!(v["models"].as_array().unwrap().contains(&json!(CODEX_MODEL)));
}
