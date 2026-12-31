//! The real gateway with fake-agy standing in for Google's Antigravity CLI (`agy`):
//! model routing, argument building, effort/suffix conflict handling, streaming and non-streaming
//! answers, errors, MCP tool routing, pictures, and safety lockdown.

mod support;

use std::path::Path;

use serde_json::{json, Value};
use support::*;

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

fn picture_id(data: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(data)[..16].iter().map(|byte| format!("{byte:02x}")).collect()
}

fn image_url(data: &str) -> Value {
    json!({"type":"image_url","image_url":{"url":format!("data:image/png;base64,{data}")}})
}

fn script(scenarios: Value) -> Value {
    json!({ "scenarios": scenarios })
}

#[test]
fn discovery_requires_approval_and_routes_without_restart() {
    let mut args = agy_args().to_vec();
    args.extend(codex_args());
    let gateway = Gateway::start(json!({"catalog":true,"scenarios":plain()}), &args, None);
    let client = model_gateway::admin::Client::new(&gateway.dir.join("state")).unwrap();
    let status = || client.call(json!({"cmd":"status"})).unwrap();
    let approve = |provider: &str, model: &str| {
        client.call(json!({"cmd":"discovery","action":"approve","provider":provider,"model":model}))
    };
    let before = status();
    assert_eq!(before["discovery"]["enabled"], false);
    assert!(approve("Antigravity", "gemini-helium").is_err());
    let panel = model_gateway::panel::Gateway::local(gateway.dir.join("state"), None);
    let plan = panel.discovery_planned("enable", "", "", None).unwrap_err().plan.unwrap();
    assert_eq!(status()["discovery"]["enabled"], false);
    panel.discovery_planned("enable", "", "", Some(&plan)).unwrap();
    let started = std::time::Instant::now();
    let checked = loop {
        let s = status();
        if !s["discovery"]["checked"].is_null() {
            break s;
        }
        assert!(started.elapsed().as_secs() < 30);
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(checked["models"], before["models"]);
    assert_eq!(checked["discovery"]["failed"], json!([]));
    assert_eq!(
        checked["discovery"]["candidates"]["Antigravity"],
        json!(["gemini-helium", "gemini-helium-high", "gemini-helium-low"])
    );
    assert!(approve("Claude", "gemini-helium").is_err());
    assert!(approve("Codex", "unlisted").is_err());
    for (provider, id) in [("Antigravity", "gemini-helium"), ("Claude", "claude-sonnet-test"), ("Codex", "gpt-6.2-sol")]
    {
        let path = format!("/v1/models/{id}");
        assert_eq!(gateway.request("GET", &path, None, None).status, 404);
        let plan = panel.discovery_planned("approve", provider, id, None).unwrap_err().plan.unwrap();
        assert_eq!(gateway.request("GET", &path, None, None).status, 404);
        panel.discovery_planned("approve", provider, id, Some(&plan)).unwrap();
        assert!(approve(provider, id).is_err());
        assert_eq!(gateway.request("GET", &path, None, None).json()["id"], id);
    }
    let after = status();
    assert_eq!(after["pid"], before["pid"]);
    assert_eq!(after["config"]["agy_models"], json!([AGY_MODEL, "gemini-helium"]));
    assert_eq!(after["config"]["codex_models"], json!([CODEX_MODEL, "gpt-6.2-sol"]));
    client.call(json!({"cmd":"discovery","action":"pause"})).unwrap();
    assert!(approve("Antigravity", "gemini-helium-low").is_err());
    assert_eq!(status()["models"], after["models"]);
    let reply = gateway.chat(None, &json!({"model":"gemini-helium","messages":[user("Say hello")]})).json();
    assert_eq!(reply["choices"][0]["message"]["content"], "Hello from fake agy.");
}

fn agy_gateway(scenarios: Value, extra: &[&str]) -> Gateway {
    let mut args = agy_args().to_vec();
    args.extend_from_slice(extra);
    Gateway::start(script(scenarios), &args, None)
}

fn plain() -> Value {
    json!([
        {"when": "Say hello", "ps_warning": true, "steps": [{"text": "Hello from fake agy."}]},
        {"when": "Result only", "steps": [{"text": "Fallback text.", "no_deltas": true}]},
        {"when": "fail please", "steps": [{"error": "AGY-INTERNAL-ERROR-SECRET"}]},
        {"when": "capacity please", "steps": [{"error": "No capacity available for model AGY-INTERNAL-ERROR-SECRET on the server"}]},
        {"when": "unknown reset please", "steps": [{"error": "Individual quota reached."}]},
        {"when": "used up please", "steps": [{"error": "5-hour third-party usage limit reached. Switch to Gemini models or wait for your limit to reset. Resets in 4h29m17s."}]},
        {"when": "no time please", "steps": [{"text": "Partly. "}, {"error": "Individual quota reached. Resets in a while."}]},
        {"when": "vanish please", "steps": [{"exit": 3}]},
        {"when": "Ask Claude", "steps": [{"text": "Hello from Claude."}]},
        {"when": "Ask Codex", "steps": [{"text": "Hello from Codex."}]},
    ])
}

fn args_of(record: &Value) -> Vec<String> {
    record["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect()
}

fn env_of(record: &Value) -> Vec<String> {
    record["env"].as_array().unwrap().iter().map(|e| e.as_str().unwrap().to_ascii_uppercase()).collect()
}

fn weather_tool() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "get_weather",
            "description": "Weather in a city.",
            "parameters": {
                "type": "object",
                "properties": {"city": {"type": "string"}},
                "required": ["city"]
            }
        }
    })
}

#[test]
fn agy_answers_on_every_route_from_a_locked_down_cli() {
    let gateway = agy_gateway(plain(), &[]);
    let ids: Vec<String> = gateway.request("GET", "/v1/models", None, None).json()["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids, ["default", "haiku", "sonnet", "opus", "fable", AGY_MODEL]);

    // OpenAI chat completions (whole)
    let messages_body = json!([{"role": "system", "content": "Be brief."}, user("Say hello")]);
    let v = gateway.chat(None, &json!({"model": AGY_MODEL, "messages": messages_body})).json();
    assert_eq!(v["choices"][0]["message"]["content"], "Hello from fake agy.");
    assert_eq!(v["choices"][0]["finish_reason"], "stop");
    assert_eq!(v["model"], AGY_MODEL);
    // agy reports input_tokens excluding cache_read_tokens: prompt_tokens = 420 + 300 = 720.
    assert_eq!(v["usage"]["prompt_tokens"], 720);
    assert_eq!(v["usage"]["prompt_tokens_details"]["cached_tokens"], 300);
    assert_eq!(v["usage"]["completion_tokens"], 110);
    assert_eq!(v["usage"]["completion_tokens_details"]["reasoning_tokens"], 70);

    // Anthropic Messages (whole)
    let body = json!({"model": AGY_MODEL, "max_tokens": 64, "system": "Be brief.", "messages": [user("Say hello")]});
    let v = messages(gateway.addr, None, &body).json();
    assert_eq!(v["content"][0]["text"], "Hello from fake agy.");
    assert_eq!(v["stop_reason"], "end_turn");
    assert_eq!((&v["usage"]["input_tokens"], &v["usage"]["cache_read_input_tokens"]), (&json!(420), &json!(300)));
    assert_eq!(v["usage"]["output_tokens"], 110);

    // OpenAI Responses (whole)
    let body = json!({"model": AGY_MODEL, "instructions": "Be brief.", "input": "Say hello"});
    let v = gateway.request("POST", "/v1/responses", None, Some(&body.to_string())).json();
    assert_eq!(v["status"], "completed");
    assert_eq!(v["output"][0]["content"][0]["text"], "Hello from fake agy.");

    // Legacy completions (whole)
    let body = json!({"model": AGY_MODEL, "prompt": "Say hello"});
    let v = gateway.request("POST", "/v1/completions", None, Some(&body.to_string())).json();
    assert_eq!(v["choices"][0]["text"], "Hello from fake agy.");

    let records = gateway.wait_records(4);
    assert_eq!(records.len(), 4);
    for r in &records {
        assert_eq!(r["cli"], "agy");
        let args = args_of(r);
        let after =
            |flag: &str| -> Vec<&str> { args.windows(2).filter(|w| w[0] == flag).map(|w| w[1].as_str()).collect() };
        assert_eq!(args[0], "--print=");
        assert_eq!(after("--output-format"), ["stream-json"]);
        assert_eq!(after("--input-format"), ["stream-json"]);
        assert!(args.iter().any(|a| a == "--disable-slash-commands"));
        assert_eq!(after("--agent"), ["gateway"]);
        assert_eq!(after("--model"), [AGY_MODEL]);
        assert!(after("--effort").is_empty(), "bare family keeps AGY's own default");
        assert!(!args.iter().any(|a| a.contains("danger") || a == "--mode" || a == "--add-dir"));
        assert!(!args.iter().any(|a| a.contains("Say hello") || a.contains("Be brief")));

        // Custom agent strips built-in tools and carries system prompt.
        let md = r["agent_md"].as_str().expect("gateway.md written");
        assert!(md.contains("excludeDefaultComponents: true"));
        assert!(md.contains("tools: []"));
        assert!(md.contains("commandExecutionPolicy: off"));

        // Settings deny every built-in action + mcp(*) when no tools are offered.
        let s = &r["settings"];
        assert_eq!(s["agentMode"], "");
        assert_eq!(s["toolPermission"], "strict");
        assert_eq!(s["allowNonWorkspaceAccess"], false);
        assert_eq!(s["enableTerminalSandbox"], true);
        assert_eq!(s["disableSlashCommands"], true);
        assert_eq!(s["permissions"]["allow"], json!([]));
        let deny: Vec<&str> =
            s["permissions"]["deny"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        for rule in [
            "read_file(*)",
            "write_file(*)",
            "command(*)",
            "unsandboxed(*)",
            "read_url(*)",
            "execute_url(*)",
            "download_url(*)",
            "mcp(*)",
        ] {
            assert!(deny.contains(&rule), "{rule}");
        }
        assert!(r["mcp_config"].is_null(), "no mcp_config.json without tools");
        assert_eq!(r["cwd_non_agents"], 0, "working directory has nothing besides .agents");

        // Scrubbed environment.
        let env = env_of(r);
        assert!(env.contains(&"PATH".to_string()));
        for never in [
            CANARY,
            "MODEL_GATEWAY_KEY",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "MCP_TOOL_TIMEOUT",
            "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
            "MAX_THINKING_TOKENS",
        ] {
            assert!(!env.contains(&never.to_string()), "{never}");
        }
    }
    let with_system =
        records.iter().filter(|r| r["agent_md"].as_str().is_some_and(|s| s.contains("Be brief."))).count();
    assert_eq!(with_system, 3);
    gateway.assert_no_cli_left();
    for r in &records {
        let cwd = r["cwd"].as_str().unwrap();
        assert!(cwd.contains("model-gateway-") && !Path::new(cwd).exists(), "{cwd}");
    }
}

#[test]
fn streaming_and_result_fallback_and_three_backend_routing() {
    let mut extra = codex_args().to_vec();
    extra.extend(["--agy-model", "gemini-4-neon-high"]);
    let gateway = agy_gateway(plain(), &extra);

    // Streaming OpenAI chat completions (incremental text_delta chunks)
    let body = json!({
        "model": AGY_MODEL,
        "stream": true,
        "stream_options": {"include_usage": true},
        "messages": [user("Say hello")]
    });
    let resp = gateway.chat(None, &body);
    assert!(resp.head.to_ascii_lowercase().contains("text/event-stream"));
    let s = read_sse(&resp.body);
    assert_eq!(s.text, "Hello from fake agy.");
    assert_eq!(s.finish.as_deref(), Some("stop"));
    assert!(s.done && s.error.is_none());
    assert!(resp.body.contains("\"prompt_tokens\":720"));

    // Streaming Anthropic Messages
    let body = json!({"model": AGY_MODEL, "max_tokens": 64, "stream": true, "messages": [user("Say hello")]});
    let (s, usage) = read_anthropic_sse(&messages(gateway.addr, None, &body).body);
    assert_eq!(s.text, "Hello from fake agy.");
    assert_eq!(s.finish.as_deref(), Some("end_turn"));
    assert!(s.done);
    assert_eq!(usage["output_tokens"], 110);

    // Fallback to result.response when no text_delta events were emitted
    let v = gateway.chat(None, &json!({"model": AGY_MODEL, "messages": [user("Result only")]})).json();
    assert_eq!(v["choices"][0]["message"]["content"], "Fallback text.");

    // Suffixed model with conflicting request effort: gateway strips the suffix so agy succeeds!
    let v = gateway
        .chat(
            None,
            &json!({"model": "gemini-4-neon-high", "reasoning_effort": "medium", "messages": [user("Say hello")]}),
        )
        .json();
    assert_eq!(v["choices"][0]["message"]["content"], "Hello from fake agy.");

    // Suffixed model with matching request effort: gateway omits redundant --effort.
    let v = gateway
        .chat(
            None,
            &json!({"model": "gemini-4-neon-high", "reasoning_effort": "high", "messages": [user("Say hello")]}),
        )
        .json();
    assert_eq!(v["choices"][0]["message"]["content"], "Hello from fake agy.");

    // Claude and Codex still route to their own CLIs on the same gateway.
    let v = gateway.chat(None, &json!({"model": "haiku", "messages": [user("Ask Claude")]})).json();
    assert_eq!(v["choices"][0]["message"]["content"], "Hello from Claude.");
    let v = gateway.chat(None, &json!({"model": CODEX_MODEL, "messages": [user("Ask Codex")]})).json();
    assert_eq!(v["choices"][0]["message"]["content"], "Hello from Codex.");

    let records = gateway.wait_records(7);
    let agy_recs: Vec<&Value> = records.iter().filter(|r| r["cli"] == "agy").collect();
    assert_eq!(agy_recs.len(), 5);
    assert!(agy_recs.iter().any(|r| {
        let a = args_of(r);
        a.windows(2).any(|w| w == ["--model", "gemini-4-neon"]) && a.windows(2).any(|w| w == ["--effort", "medium"])
    }));
    assert!(agy_recs.iter().any(|r| {
        let a = args_of(r);
        a.windows(2).any(|w| w == ["--model", "gemini-4-neon-high"]) && !a.iter().any(|x| x == "--effort")
    }));
    gateway.assert_no_cli_left();
}

#[test]
fn agy_errors_and_exits_and_an_image() {
    let gateway = agy_gateway(plain(), &[]);

    // Error result -> 502 with fixed gateway sentence, never leaking CLI error text.
    let r = gateway.chat(None, &json!({"model": AGY_MODEL, "messages": [user("fail please")]}));
    assert_eq!(r.status, 502, "{}", r.body);
    assert!(r.head.to_ascii_lowercase().contains("x-should-retry: true"));
    assert_eq!(r.json()["error"]["message"], "the Antigravity CLI reported an error");
    assert!(!r.body.contains("AGY-INTERNAL-ERROR-SECRET"));

    // Sudden exit without result -> 502 with fixed ended sentence.
    let r = gateway.chat(None, &json!({"model": AGY_MODEL, "messages": [user("vanish please")]}));
    assert_eq!(r.status, 502, "{}", r.body);
    assert_eq!(r.json()["error"]["message"], "the Antigravity CLI ended without an answer");

    // An image starts agy, which gets it through a tool of the gateway's.
    let body = json!({
        "model": AGY_MODEL,
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": "What is this?"},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{PNG}")}}
            ]
        }]
    });
    let r = gateway.chat(None, &body);
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(gateway.wait_records(3).len(), 3);
    gateway.assert_no_cli_left();
}

/// A used-up Antigravity plan is a usage limit on every route, with the time it ends when `agy` gives
/// one, and in the gateway's own words.
#[test]
fn a_used_up_plan_is_a_usage_limit_with_its_end() {
    const LIMIT: &str = "the usage limit of the gateway's Antigravity login is reached";
    let gateway = agy_gateway(plain(), &[]);
    let ask = |path: &str, text: &str, stream: bool| {
        let mut body = json!({"model": AGY_MODEL, "max_tokens": 1024, "stream": stream, "messages": [user(text)]});
        match path {
            "/v1/responses" => body = json!({"model": AGY_MODEL, "stream": stream, "input": text}),
            "/v1/completions" => body = json!({"model": AGY_MODEL, "stream": stream, "prompt": text}),
            "/v1/complete" => {
                body = json!({"model": AGY_MODEL, "stream": stream,
                "max_tokens_to_sample": 1024, "prompt": format!("\n\nHuman: {text}\n\nAssistant:")})
            }
            _ => {}
        }
        let r = gateway.request("POST", path, None, Some(&body.to_string()));
        for raw in ["third-party", "Switch to Gemini", "4h29m17s", "Individual quota", "a while"] {
            assert!(!r.body.contains(raw), "{path}: {}", r.body);
        }
        r
    };
    for (path, kind) in [
        ("/v1/chat/completions", "requests"),
        ("/v1/responses", "requests"),
        ("/v1/messages", "rate_limit_error"),
        ("/v1/completions", "requests"),
        ("/v1/complete", "rate_limit_error"),
    ] {
        let from = std::time::SystemTime::now() + std::time::Duration::from_secs(4 * 3600 + 29 * 60 + 16);
        let r = ask(path, "used up please", false);
        assert_eq!(r.status, 429, "{path}: {}", r.body);
        let head = r.head.to_ascii_lowercase();
        assert!(head.contains("x-should-retry: false"), "{}", r.head);
        let retry = r.header("retry-after").unwrap().parse::<u64>().unwrap();
        assert!((16_150..=16_157).contains(&retry));
        let error = r.json()["error"].clone();
        assert_eq!(error["type"], kind);
        if kind == "requests" {
            assert_eq!(error["code"], "rate_limit_exceeded");
        }
        let at = error["resets_at"].as_u64().unwrap();
        assert!((model_gateway::keys::now() + retry).abs_diff(at) <= 1);
        let resets = error["message"].as_str().unwrap().strip_prefix(LIMIT).unwrap().strip_prefix("; it resets at ");
        // Both are `YYYY-MM-DDTHH:MM:SSZ`, so their order is that of the times.
        let utc = |t: std::time::SystemTime| {
            model_gateway::log::utc(t.duration_since(std::time::SystemTime::UNIX_EPOCH).unwrap().as_secs())
        };
        let (earliest, latest) = (utc(from), utc(from + std::time::Duration::from_secs(120)));
        assert!((earliest.as_str()..=latest.as_str()).contains(&resets.unwrap()), "{error}");

        let early = ask(path, "unknown reset please", true);
        assert_eq!((early.status, early.header("retry-after")), (429, Some("300")));
        assert!(early.json()["error"].get("resets_at").is_none());
        let busy = ask(path, "capacity please", true);
        assert_eq!((busy.status, busy.header("retry-after")), (429, Some("5")));
        assert!(!busy.body.contains("AGY-INTERNAL-ERROR-SECRET") && !busy.body.contains("usage limit"));

        let streamed = ask(path, "no time please", true);
        assert_eq!(streamed.status, 200);
        assert!(streamed.body.contains("\"Part\"") && streamed.body.contains("\"ly. \""), "{}", streamed.body);
        assert!(streamed.body.contains(&format!("{LIMIT}; the reset time is unknown")), "{path}: {}", streamed.body);
        assert!(streamed.body.contains("\"retry_after\":300") && !streamed.body.contains("resets_at"));
        let word = if kind == "requests" { "rate_limit_exceeded" } else { kind };
        assert!(streamed.body.contains(word), "{}", streamed.body);
    }
    gateway.assert_no_cli_left();
}

#[test]
fn gateway_regression_antigravity_limit_and_capacity() {
    let g = agy_gateway(plain(), &[]);
    for stream in [false, true] {
        let ask = |prompt| g.chat(None, &json!({"model":AGY_MODEL,"stream":stream,"messages":[user(prompt)]}));
        let now = model_gateway::keys::now();
        let known = ask("used up please");
        assert_eq!(known.status, 429, "{}", known.body);
        let error = &known.json()["error"];
        let at = error["resets_at"].as_u64().expect("reset timestamp");
        assert!((now + 16_157..=model_gateway::keys::now() + 16_157).contains(&at));
        let retry: u64 = known.header("retry-after").unwrap().parse().unwrap();
        assert!((16_150..=16_157).contains(&retry));
        let unknown = ask("unknown reset please");
        assert_eq!(unknown.status, 429);
        assert_eq!(unknown.header("retry-after"), Some("300"));
        assert!(unknown.json()["error"].get("resets_at").is_none() && unknown.body.contains("reset time is unknown"));
    }
    let busy = g.chat(None, &json!({"model":AGY_MODEL,"messages":[user("capacity please")]}));
    assert_eq!((busy.status, busy.header("retry-after")), (429, Some("5")));
    assert!(busy.body.contains("Antigravity") && busy.body.contains("capacity") && !busy.body.contains("usage limit"));
    assert!(!busy.body.contains("AGY-INTERNAL-ERROR-SECRET"));
}

#[test]
fn pictures_use_a_unique_viewer_beside_a_named_client_tool() {
    let g = agy_gateway(
        forecast(json!([
            {"tools":[{"name":"gateway_view_picture_3","input":{"picture":picture_id(PNG)}}]},
            {"tools":[{"name":"gateway_view_picture","input":{}}]},
            {"text":"Done"}
        ])),
        &[],
    );
    let mut body = forecast_body();
    body["messages"][0]["content"] = json!([{"type":"text","text":"forecast"}, image_url(PNG)]);
    body["tools"] = json!(["gateway_view_picture", "gateway_view_picture_2"].map(|name| {
        let mut tool = weather_tool();
        tool["function"]["name"] = json!(name);
        tool
    }));
    body["tool_choice"] = json!({"type":"function","function":{"name":"gateway_view_picture"}});
    let call = g.chat(None, &body).json();
    assert_eq!(call["choices"][0]["message"]["tool_calls"][0]["function"]["name"], "gateway_view_picture");
    assert_eq!(content(&g.chat(None, &with_result(&body, &call, "client result")).json()), "Done");
    let record = &g.records()[0];
    assert!(record["prompt"].as_str().unwrap().contains("with the tool gateway_view_picture_3]"));
    assert_eq!(record["calls"][0]["images"], 1);
    assert_eq!(record["calls"][1]["text"], "client result");
}

#[test]
fn picture_only_tools_keep_json_answers_and_report_bad_images() {
    let broken = "iVBORw0KGgo=";
    let g = agy_gateway(
        forecast(json!([
            {"text":"Inspecting."},
            {"tools":[{"name":"gateway_view_picture","input":{"picture":picture_id(PNG)}},
                      {"name":"gateway_view_picture","input":{"picture":picture_id(broken)}}]},
            {"text":"{\"ok\":true}"}
        ])),
        &[],
    );
    let mut body = forecast_body();
    body["messages"][0]["content"] = json!([{"type":"text","text":"forecast"}, image_url(PNG), image_url(broken)]);
    body.as_object_mut().unwrap().remove("tools");
    body["tool_choice"] = json!("none");
    body["response_format"] = json!({"type":"json_object"});
    for stream in [false, true] {
        body["stream"] = json!(stream);
        let reply = g.chat(None, &body);
        assert_eq!(reply.status, 200, "{}", reply.body);
        let text = if stream { read_sse(&reply.body).text } else { content(&reply.json()).to_owned() };
        assert_eq!(text, r#"{"ok":true}"#);
    }
    for record in g.records() {
        assert_eq!(record["tools"], json!(["gateway_view_picture"]));
        assert_eq!(record["calls"][0]["images"], 1);
        assert_eq!(record["calls"][1]["is_error"], true);
        assert!(record["calls"][1]["text"].as_str().unwrap().contains("Tell the user"));
        assert!(record["agent_md"].as_str().unwrap().contains("Write no text before viewing pictures."));
        assert!(record["settings"]["permissions"]["deny"].as_array().unwrap().contains(&json!("read_file(*)")));
    }
    assert!(!g.log().contains(PNG));
}

#[test]
fn first_picture_in_a_text_only_session_enables_only_the_viewer_on_resume() {
    let g = Gateway::start(
        script(json!([
            {"when":"Next question","steps":[
                {"tools":[{"name":"gateway_view_picture","input":{"picture":picture_id(PNG)}}]},
                {"text":"Next answer"}
            ]},
            {"when":"Say hello","steps":[{"text":"First answer"}]}
        ])),
        &agy_args(),
        Some(KEY),
    );
    let first = first_body();
    let reply = session(&g, KEY, "late-picture", &first);
    let mut next = next_body(&first, &reply);
    next["messages"][3]["content"] = json!([{"type":"text","text":"Next question"}, image_url(PNG)]);
    assert_eq!(content(&session(&g, KEY, "late-picture", &next)), "Next answer");
    let records = g.records();
    assert_eq!(records.len(), 2);
    let resumed = records.iter().find(|r| is_resume(r)).unwrap();
    assert_eq!(resumed["tools"], json!(["gateway_view_picture"]));
    assert_eq!(resumed["calls"][0]["images"], 1);
    assert!(resumed["settings"]["permissions"]["deny"].as_array().unwrap().contains(&json!("read_file(*)")));
}

#[test]
fn an_older_picture_is_viewable_on_resume_and_a_changed_picture_replays() {
    let g = Gateway::start(
        script(json!([
            {"when":"Next question","steps":[
                {"tools":[{"name":"gateway_view_picture","input":{"picture":picture_id(PNG)}}]},
                {"text":"Next answer"}
            ]},
            {"when":"forecast","steps":[{"text":"First answer"}]}
        ])),
        &agy_args(),
        Some(KEY),
    );
    let first = json!({"model":AGY_MODEL,"messages":[{"role":"user","content":[
        {"type":"text","text":"forecast"}, image_url(PNG)
    ]}]});
    for changed in [false, true] {
        let id = if changed { "changed-picture" } else { "same-picture" };
        let reply = session(&g, KEY, id, &first);
        let mut next = next_body(&first, &reply);
        if changed {
            next["messages"][0]["content"][1] = image_url("iVBORw0KGgo=");
        }
        assert_eq!(content(&session(&g, KEY, id, &next)), "Next answer");
    }
    let records = g.records();
    let continued = records.iter().find(|r| is_resume(r)).unwrap();
    assert_eq!(continued["calls"][0]["images"], 1);
    let replayed = records.iter().find(|r| !is_resume(r) && !r["calls"].as_array().unwrap().is_empty()).unwrap();
    assert!(replayed["prompt"].as_str().unwrap().contains(&picture_id("iVBORw0KGgo=")));
    assert_eq!(replayed["calls"][0]["is_error"], true);
}

#[test]
fn pictures_beside_mid_turn_words_are_viewable_on_the_handoff_and_its_retry() {
    for missing in [false, true] {
        let g = agy_gateway(
            json!([
                {"when":"New directions","missing":missing,"steps":[
                    {"tools":[{"name":"gateway_view_picture","input":{"picture":picture_id(PNG)}}]},
                    {"text":"Done"}
                ]},
                {"when":"forecast","steps":[kept_call("get_weather","a")]}
            ]),
            &[],
        );
        let mut body = json!({"model":AGY_MODEL,"max_tokens":1024,"messages":[user("forecast")],
            "tools":[{"name":"get_weather","input_schema":{"type":"object"}}]});
        let first = messages(g.addr, None, &body).json();
        let call = first["content"].as_array().unwrap().iter().find(|c| c["type"] == "tool_use").unwrap();
        let image = json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":PNG}});
        let follow = json!({"role":"user","content":[
            {"type":"tool_result","tool_use_id":call["id"],"content":[{"type":"text","text":"Sunny"},image]},
            {"type":"text","text":"<system-reminder>\nThe user sent this while you were working. Read it before you go on:\n\nNew directions\n</system-reminder>"},
            image
        ]});
        body["messages"]
            .as_array_mut()
            .unwrap()
            .extend([json!({"role":"assistant","content":first["content"]}), follow]);
        let answer = messages(g.addr, None, &body);
        assert_eq!(answer.status, 200, "{}", answer.body);
        assert_eq!(answer.json()["content"][0]["text"], "Done");
        let records = g.records();
        let viewed = records.iter().find(|r| r["calls"][0]["name"] == "gateway_view_picture").unwrap();
        let prompt = viewed["prompt"].as_str().unwrap();
        let marker = format!("[picture {}", picture_id(PNG));
        let (result, words) = prompt.split_once("The user now says:").unwrap();
        assert!(result.contains("Sunny") && result.contains(&marker));
        assert!(words.contains("New directions") && words.contains(&marker));
        assert_eq!(viewed["calls"][0]["images"], 1);
        assert_eq!(is_resume(viewed), !missing);
    }
}

#[test]
fn agy_routes_client_tools_through_the_mcp_endpoint() {
    let scenarios = json!([
        {
            "when": "weather in Paris",
            "steps": [
                {"tools": [{"name": "get_weather", "input": {"city": "Paris"}}]},
                {"echo": true}
            ]
        }
    ]);
    let gateway = agy_gateway(scenarios, &[]);
    let first = json!({
        "model": AGY_MODEL,
        "messages": [user("What is the weather in Paris?")],
        "tools": [weather_tool()]
    });
    let r1 = gateway.chat(None, &first).json();
    assert_eq!(r1["choices"][0]["finish_reason"], "tool_calls");
    let call = &r1["choices"][0]["message"]["tool_calls"][0];
    let call_id = call["id"].as_str().unwrap().to_string();
    assert_eq!(call["function"]["name"], "get_weather");
    assert_eq!(
        serde_json::from_str::<Value>(call["function"]["arguments"].as_str().unwrap()).unwrap(),
        json!({"city": "Paris"})
    );

    // Follow-up with the tool result continues the parked agy process.
    let second = json!({
        "model": AGY_MODEL,
        "tools": [weather_tool()],
        "messages": [
            user("What is the weather in Paris?"),
            {"role": "assistant", "content": null, "tool_calls": [call]},
            {"role": "tool", "tool_call_id": call_id, "content": "Sunny 22C"}
        ]
    });
    let r2 = gateway.chat(None, &second).json();
    assert_eq!(r2["choices"][0]["finish_reason"], "stop");
    assert_eq!(r2["choices"][0]["message"]["content"], "get_weather=Sunny 22C;");
    assert_eq!(r1["usage"]["provisional"], true);
    assert_eq!(r2["usage"]["rounds"], 2);
    assert_eq!(r2["usage"]["prompt_tokens"], 720);

    let records = gateway.wait_records(1);
    assert_eq!(records.len(), 1, "one parked agy process handled both turns");
    let r = &records[0];
    assert_eq!(r["settings"]["toolPermission"], "request-review");
    assert_eq!(r["settings"]["permissions"]["allow"], json!(["mcp(app/*)"]));
    assert_eq!(r["mcp_config"]["mcpServers"]["app"]["tools"]["get_weather"]["eager"], true);
    assert_eq!(r["mcp_config"]["mcpServers"]["app"]["tools"]["read_result_part"]["eager"], true);
    assert_eq!(r["tools"], json!(["get_weather", "read_result_part", "gateway_view_picture"]));
    assert_eq!(r["handshake"], json!([200, 200, 202]));
    assert_eq!(r["calls"][0]["name"], "get_weather");
    assert_eq!(r["calls"][0]["text"], "Sunny 22C");
    gateway.assert_no_cli_left();
}

/// AGY cuts the middle out of a tool result over 10,240 bytes.
#[test]
fn long_tool_results_reach_the_model_whole_and_short_ones_unchanged() {
    let long = format!("{}MIDDLE-MARKER{}", "line of a file\n".repeat(2_035), "line of a file\n".repeat(2_034));
    let results = [
        ("Ankara", long),
        ("Beijing", "ü漢😀".repeat(3_000)),
        ("Cairo", "sunny".to_string()),
        ("Dakar", "x".repeat(10_240)),
    ];
    let calls: Vec<Value> =
        results.iter().map(|(city, _)| json!({"name":"get_weather","input":{"city":city}})).collect();
    let g = Gateway::start(
        script(json!([
            {"when":"Next question","steps":[{"text":"Next answer"}]},
            {"when":"four cities","steps":[{"tools":calls},{"echo":true}]}
        ])),
        &agy_args(),
        Some(KEY),
    );
    let mut body = json!({"model":AGY_MODEL,"tools":[weather_tool()],"messages":[user("Weather in four cities")]});
    let mut reply = session(&g, KEY, "long", &body);
    for (city, text) in &results {
        // AGY runs the calls of one step one after the other. The client hears of its own only.
        let calls = reply["choices"][0]["message"]["tool_calls"].as_array().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "get_weather");
        assert!(calls[0]["function"]["arguments"].as_str().unwrap().contains(city));
        let result = json!({"role":"tool","tool_call_id":calls[0]["id"],"content":text});
        body["messages"].as_array_mut().unwrap().extend([reply["choices"][0]["message"].clone(), result]);
        reply = session(&g, KEY, "long", &body);
    }
    let expected: String = results.iter().map(|(_, text)| format!("get_weather={text};")).collect();
    let answer = reply["choices"][0]["message"]["content"].as_str().unwrap();
    assert!(answer == expected, "the model did not get every result whole: {} bytes", answer.len());

    let record = g.records().pop().unwrap();
    let parts = record["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 6 + 2, "only the two long results came in parts");
    assert!(parts.iter().all(|p| p["tool"] == "read_result_part" && p["text"].as_str().unwrap().len() <= 10_240));

    // The parts are not in the client's history, and the kept conversation goes on all the same.
    let next = session(&g, KEY, "long", &next_body(&body, &reply));
    assert_eq!(next["choices"][0]["message"]["content"], "Next answer");
    assert_eq!(g.records().iter().filter(|r| is_resume(r)).count(), 1);
    g.assert_no_cli_left();
}

/// AGY cuts the end off an error over about 48 KiB.
#[test]
fn long_errors_reach_the_model_whole_and_an_unknown_part_is_refused_without_the_client() {
    for (repeats, parts) in [(5_000, 0), (15_000, 10)] {
        let g = agy_gateway(
            json!([{"when":"forecast","steps":[
                {"tools":[{"name":"read_result_part","input":{"result":"unknown","part":2}}]},
                {"echo":true},
                {"tools":[{"name":"get_weather","input":{"city":"Paris"}}]},
                {"echo":true}
            ]}]),
            &[],
        );
        let tool = json!({"name":"get_weather","input_schema":{"type":"object"}});
        let mut body = json!({"model":AGY_MODEL,"max_tokens":64_000,"tools":[tool],"messages":[user("forecast")]});
        let first = messages(g.addr, None, &body).json();
        let content = first["content"].as_array().unwrap();
        assert!(content[0]["text"]
            .as_str()
            .unwrap()
            .starts_with("read_result_part!=this tool result is not known here, or no longer available"));
        assert_eq!((content.len(), &content[1]["name"]), (2, &json!("get_weather")));
        let text = "failed ".repeat(repeats);
        let result = json!([{"type":"tool_result","tool_use_id":content[1]["id"],"is_error":true,"content":text}]);
        body["messages"]
            .as_array_mut()
            .unwrap()
            .extend([json!({"role":"assistant","content":content}), json!({"role":"user","content":result})]);
        let answer = messages(g.addr, None, &body).json();
        assert!(answer["content"][0]["text"] == format!("get_weather!={text};"), "an error of {} bytes", text.len());
        assert_eq!(g.records()[0]["parts"].as_array().unwrap().len(), parts);
        g.assert_no_cli_left();
    }
}

/// The text of a full part of a long result, in bytes.
const PART: usize = 9_728;

/// Text no two parts of which are the same.
fn numbered(bytes: usize) -> String {
    let mut text: String = (0..bytes / 8 + 1).map(|n| format!("{n:07}\n")).collect();
    text.truncate(bytes);
    text
}

fn part(text: &str, number: usize) -> &str {
    &text[(number - 1) * PART..text.len().min(number * PART)]
}

/// A call whose long result the fake keeps under this name, for `read` steps.
fn kept_call(tool: &str, key: &str) -> Value {
    json!({"tools":[{"name":tool,"input":{"city":key},"keep":key}]})
}

fn forecast(steps: Value) -> Value {
    json!([{"when":"forecast","steps":steps}])
}

fn forecast_body() -> Value {
    json!({"model":AGY_MODEL,"tools":[weather_tool()],"messages":[user("forecast")]})
}

/// The request with the result of the one call in `reply`.
fn with_result(body: &Value, reply: &Value, text: &str) -> Value {
    let message = &reply["choices"][0]["message"];
    assert_eq!(message["tool_calls"].as_array().map(Vec::len), Some(1), "{reply}");
    let mut body = body.clone();
    let result = json!({"role":"tool","tool_call_id":message["tool_calls"][0]["id"],"content":text});
    body["messages"].as_array_mut().unwrap().extend([message.clone(), result]);
    body
}

fn content(reply: &Value) -> &str {
    reply["choices"][0]["message"]["content"].as_str().unwrap_or_else(|| panic!("{reply}"))
}

#[test]
fn parts_can_be_read_after_the_conversation_goes_on_in_a_new_process() {
    let text = numbered(600_000);
    let reminder = "<system-reminder>Be brief.</system-reminder>";
    for reminded in [false, true] {
        let g = Gateway::start(
            script(json!([
                {"when":"Next question","steps":[{"read":[["a",62],["a",2]]},{"echo":true}]},
                {"when":"forecast","steps":[kept_call("get_weather", "a"),{"text":"Only the start."}]}
            ])),
            &agy_args(),
            Some(KEY),
        );
        let first = forecast_body();
        let mut follow = with_result(&first, &session(&g, KEY, "long", &first), &text);
        let mut given = text.clone();
        let mut notes = String::new();
        if reminded {
            // Goes to the model with the result, but stands on its own in the client's history.
            follow["messages"].as_array_mut().unwrap().push(user(reminder));
            notes = format!("{}{reminder}", model_gateway::openai::SENT_WITH_RESULTS);
            given += &notes;
        }
        let answer = session(&g, KEY, "long", &follow);
        assert_eq!(content(&answer), "Only the start.");
        let next = session(&g, KEY, "long", &next_body(&follow, &answer));
        // The first part has the notes too, and is shorter by as much.
        let shift = notes.len();
        let expected = format!("a62={};a2={};", &given[61 * PART - shift..], &given[PART - shift..2 * PART - shift]);
        assert!(content(&next) == expected, "{reminded}");
        let first_part = g.records().iter().find(|r| !is_resume(r)).unwrap()["calls"][0]["given"].clone();
        assert!(first_part.as_str().unwrap().ends_with(if reminded { &notes } else { &given[PART - 8..PART] }));
        assert_eq!(g.records().iter().filter(|r| is_resume(r)).count(), 1);
        g.assert_no_cli_left();
    }
}

#[test]
fn reads_of_parts_have_a_limit_and_use_no_round_of_the_client() {
    let mut args = agy_args().to_vec();
    args.extend(["--max-rounds", "1"]);
    let refused = |g: &Gateway, body: &Value, reads: usize| {
        let refused = g.chat(None, body);
        assert_eq!(refused.status, 502, "{}", refused.body);
        assert_eq!(refused.json()["error"]["message"], "the model read parts of long tool results too many times");
        g.assert_no_cli_left();
        // Some more may be refused before the process is ended.
        let parts = g.records()[0]["parts"].clone();
        let refused = |part: &&Value| part["text"] == "the model read parts of long tool results too many times";
        assert_eq!(parts.as_array().unwrap().iter().filter(|part| !refused(part)).count(), reads);
    };
    let g = Gateway::start(script(forecast(json!([{"read":[["none",2]],"times":1000}]))), &args, None);
    refused(&g, &forecast_body(), 100);
    // Two more for each of its two parts.
    let steps = json!([kept_call("get_weather", "a"), {"read":[["a",2]],"times":1000}]);
    let g = Gateway::start(script(forecast(steps)), &args, None);
    let body = forecast_body();
    refused(&g, &with_result(&body, &g.chat(None, &body).json(), &numbered(PART + 600)), 104);
}

#[test]
fn a_result_of_up_to_50_parts_is_to_be_read_whole_and_any_can_be() {
    let mut args = agy_args().to_vec();
    args.extend(["--max-rounds", "1"]);
    for (bytes, count, all) in [(50 * PART, 50, true), (50 * PART + 1, 51, false)] {
        let steps = json!([kept_call("get_weather", "a"), {"read":[["a","all"],["a","all"]]}, {"echo":true}]);
        let g = Gateway::start(script(forecast(steps)), &args, None);
        let (body, text) = (forecast_body(), numbered(bytes));
        let answer = g.chat(None, &with_result(&body, &g.chat(None, &body).json(), &text)).json();
        let once: String = (2..=count).map(|n| format!("a{n}={};", part(&text, n))).collect();
        assert!(content(&answer) == once.repeat(2), "{count}");
        let record = g.records().pop().unwrap();
        let given = record["calls"][0]["given"].as_str().unwrap();
        assert!(given.starts_with(&format!("[Part 1 of {count} ")));
        assert_eq!(given.contains("read all the others"), all);
        assert_eq!(given.contains("Read the others you need"), !all);
        assert!(given.contains("smaller batches"));
        g.assert_no_cli_left();
    }
}

#[test]
fn two_long_results_can_be_read_in_any_order_and_a_stream_shows_nothing_of_it() {
    let steps = json!([
        {"tools":[kept_call("get_weather", "a")["tools"][0], kept_call("get_weather", "b")["tools"][0]]},
        {"text":"Looking. "},
        {"read":[["b",3],["a",2],["b",2],["a",3]]},
        {"echo":true}
    ]);
    let g = agy_gateway(forecast(steps), &[]);
    let (a, b) = (numbered(25_000), numbered(29_000).replace('0', "x"));
    let body = forecast_body();
    let body = with_result(&body, &g.chat(None, &body).json(), &a);
    let mut body = with_result(&body, &g.chat(None, &body).json(), &b);
    body["stream"] = json!(true);
    let answer = g.chat(None, &body).body;
    let read = read_sse(&answer);
    let expected = format!("Looking. b3={};a2={};b2={};a3={};", part(&b, 3), part(&a, 2), part(&b, 2), part(&a, 3));
    assert!(read.text == expected, "{} bytes", read.text.len());
    assert!(read.calls.is_empty() && read.done && read.error.is_none());
    assert_eq!(read.finish.as_deref(), Some("stop"));
    assert!(!answer.contains("read_result_part"));
    assert_eq!(g.records()[0]["parts"].as_array().unwrap().len(), 4);
    g.assert_no_cli_left();
}

#[test]
fn a_clients_tool_with_the_readers_name_is_the_clients() {
    let steps = json!([kept_call("read_result_part", "a"), {"read":[["a",2]]}, {"echo":true}]);
    let g = agy_gateway(forecast(steps), &[]);
    let mut body = forecast_body();
    body["tools"][0]["function"]["name"] = json!("read_result_part");
    let call = g.chat(None, &body).json();
    assert_eq!(call["choices"][0]["message"]["tool_calls"][0]["function"]["name"], "read_result_part");
    let text = numbered(12_000);
    let answer = g.chat(None, &with_result(&body, &call, &text)).json();
    assert!(content(&answer) == format!("a2={};", part(&text, 2)));
    let record = g.records().pop().unwrap();
    assert_eq!(record["tools"], json!(["read_result_part", "read_result_part_2", "gateway_view_picture"]));
    assert_eq!(record["parts"][0]["tool"], "read_result_part_2");
    g.assert_no_cli_left();
}

#[test]
fn the_model_is_told_that_the_reader_is_the_gateways_and_not_the_call_asked_for() {
    for (note, choice, told, asked) in [
        ("on", json!("auto"), true, false),
        ("off", json!("auto"), false, false),
        ("off", json!("required"), true, true),
        ("on", json!({"type":"function","function":{"name":"read_result_part"}}), true, true),
    ] {
        let g = agy_gateway(plain(), &["--client-note", note]);
        let mut body = json!({"model":AGY_MODEL,"tools":[weather_tool()],"messages":[user("Say hello")]});
        body["tools"][0]["function"]["name"] = json!("read_result_part");
        body["tool_choice"] = choice.clone();
        assert_eq!(g.chat(None, &body).status, 200);
        let record = g.records().pop().unwrap();
        let system = record["agent_md"].as_str().unwrap();
        let reader = "The tool read_result_part_2 is the gateway's own: it runs in the gateway, not on the client's";
        assert_eq!(system.contains(reader), told, "{note} {choice}: {system}");
        assert_eq!(system.contains("is not the tool call you are asked for"), asked, "{note} {choice}: {system}");
    }
}

/// The step that asked for the parts ended and gave its usage; the step that is cut did not.
#[test]
fn an_answer_cut_after_a_read_counts_the_steps_before_it_and_its_own_text() {
    let usage = json!({"input_tokens":100,"cache_read_tokens":40,"output_tokens":30,"thinking_tokens":20});
    let steps = json!([
        kept_call("get_weather", "a"),
        {"text":"Let me look. ","done_usage":usage},
        {"read":[["a",2]]},
        {"text":"visible words STOP and what nobody sees"}
    ]);
    for (field, value, text, tokens) in [
        ("stop", json!(["STOP"]), "Let me look. visible words ", 30 + 4),
        // Four characters a token: 32, of which 19 belong to the last step.
        ("max_tokens", json!(8), "Let me look. visible words STOP a", 30 + 5),
    ] {
        let g = agy_gateway(forecast(steps.clone()), &[]);
        let mut body = forecast_body();
        body[field] = value;
        let answer = g.chat(None, &with_result(&body, &g.chat(None, &body).json(), &numbered(12_000))).json();
        assert_eq!(content(&answer), &text[..text.len().min(32)], "{field}");
        assert_eq!(answer["usage"]["completion_tokens"], tokens, "{field}");
        assert_eq!(answer["usage"]["prompt_tokens"], 140, "{field}");
        g.assert_no_cli_left();
    }
}

#[test]
fn an_answer_only_in_the_final_result_is_given_after_a_read_too() {
    for (last_only, end, expected) in [
        (false, json!({"text":"Final answer.","no_deltas":true}), "Looking. Final answer."),
        (true, json!({"text":"Final answer.","no_deltas":true}), "Looking. Final answer."),
        (false, json!({}), "Looking. "),
    ] {
        let steps = json!([kept_call("get_weather", "a"), {"text":"Looking. "}, {"read":[["a",2]]}, end]);
        let mut scenarios = forecast(steps);
        scenarios[0]["response_last"] = json!(last_only);
        let g = agy_gateway(scenarios, &[]);
        let body = forecast_body();
        let answer = g.chat(None, &with_result(&body, &g.chat(None, &body).json(), &numbered(12_000))).json();
        assert_eq!(content(&answer), expected, "{last_only}");
    }
}

#[test]
fn a_client_that_leaves_while_parts_are_read_ends_the_run() {
    let steps = json!([kept_call("get_weather", "a"), {"read":[["a",2]],"times":100,"pause_ms":300}]);
    let mut scenarios = forecast(steps);
    scenarios.as_array_mut().unwrap().insert(0, json!({"when":RECOVER,"steps":[{"text":"Recovered"}]}));
    let g = agy_gateway(scenarios, &[]);
    let body = forecast_body();
    let mut follow = with_result(&body, &g.chat(None, &body).json(), &numbered(AGY_BYTES));
    follow["stream"] = json!(true);
    let stream = send(g.addr, "POST", "/v1/chat/completions", None, Some(&follow.to_string()), true);
    let reads = || g.records()[0]["parts"].as_array().unwrap().len();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while reads() < 2 {
        assert!(std::time::Instant::now() < until, "no part was read");
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    drop(stream);
    g.assert_no_cli_left();
    assert!(reads() < 40, "{}", reads());
    // An identical follow-up resumes natively even though full history doesn't fit.
    follow["stream"] = json!(false);
    assert_eq!(content(&g.chat(None, &follow).json()), "Recovered");
    assert_eq!(g.records().iter().filter(|r| is_resume(r)).count(), 1);
    assert!(g.wait_log("run ended: the client went away"), "{}", g.log());
}

/// AGY gives in the end the texts of all steps, those of answers the client has already too.
#[test]
fn an_answer_is_told_from_the_text_before_a_client_call() {
    for (before, last, deltas, expected) in [
        ("Pending.\n", "Pending.\n", true, "Pending.\n"),
        ("Pending.\n", "Pending.\n", false, "Pending.\n"),
        ("Status: ", "Status: complete", false, "Status: complete"),
        ("Pending.\n", "", true, ""),
    ] {
        for size in [10, 12_000] {
            let end = if last.is_empty() { json!({}) } else { json!({"text":last,"no_deltas":!deltas}) };
            let steps = json!([{"text":before}, kept_call("get_weather", "a"), end]);
            let g = agy_gateway(forecast(steps), &[]);
            let body = forecast_body();
            let first = g.chat(None, &body).json();
            assert_eq!(content(&first), before);
            let answer = g.chat(None, &with_result(&body, &first, &numbered(size))).json();
            assert_eq!(answer["choices"][0]["message"]["content"].as_str().unwrap_or_default(), expected, "{deltas}");
        }
    }
}

/// A stop sequence is not made up of the end of one step and the start of the next.
#[test]
fn the_texts_before_and_after_a_read_are_apart() {
    let usage = json!({"input_tokens":100,"cache_read_tokens":40,"output_tokens":30,"thinking_tokens":20});
    let read = |before: &str, after: &str| json!([kept_call("get_weather", "a"), {"text":before,"done_usage":usage}, {"read":[["a",2]]}, {"text":after}]);
    for (before, after, text, tokens) in [
        ("Let me look.", "# It rains", "Let me look.\n\n# It rains", None),
        ("Let me look.\n", "# It rains", "Let me look.\n# It rains", None),
        ("A sign: S", "TOP is on it.", "A sign: S\n\nTOP is on it.", None),
        // What was held back for a stop sequence belongs to the step that has given its count.
        ("A sign: S", "abc STOP", "A sign: S\n\nabc ", Some(30 + 1)),
    ] {
        for stream in [false, true] {
            let g = agy_gateway(forecast(read(before, after)), &[]);
            let mut body = forecast_body();
            body["stop"] = json!(["STOP"]);
            let mut follow = with_result(&body, &g.chat(None, &body).json(), &numbered(12_000));
            follow["stream"] = json!(stream);
            let answer = g.chat(None, &follow);
            if stream {
                assert_eq!(read_sse(&answer.body).text, text);
                continue;
            }
            assert_eq!(content(&answer.json()), text);
            if let Some(tokens) = tokens {
                assert_eq!(answer.json()["usage"]["completion_tokens"], tokens);
            }
        }
    }
}

#[test]
fn a_json_answer_has_none_of_the_text_before_a_read() {
    let json_text = "{\"rain\":true}";
    let steps = json!([
        kept_call("get_weather", "a"),
        {"text":"I read the rest.\n"}, {"read":[["a",2]]},
        {"text":"One more call.\n"}, {"tools":[{"name":"get_weather","input":{"city":"b"}}]},
        {"text":"And again.\n"}, {"read":[["a",2]]},
        {"text":json_text}
    ]);
    for stream in [false, true] {
        let g = agy_gateway(forecast(steps.clone()), &[]);
        let mut body = forecast_body();
        body["response_format"] = json!({"type":"json_object"});
        let body = with_result(&body, &g.chat(None, &body).json(), &numbered(12_000));
        let call = g.chat(None, &body).json();
        assert_eq!(content(&call), "One more call.\n");
        let mut follow = with_result(&body, &call, "short");
        follow["stream"] = json!(stream);
        let answer = g.chat(None, &follow);
        let text = if stream { read_sse(&answer.body).text } else { content(&answer.json()).to_owned() };
        assert_eq!(text, json_text);
        let record = g.records().pop().unwrap();
        assert!(record["agent_md"].as_str().unwrap().contains("Write no text before you call it."));
        assert_eq!(g.records().len(), 1);
    }
}

/// A forced call in the first round and `auto` in the next is the ordinary pattern. The result is
/// too long for a new process to be told of it.
#[test]
fn a_choice_that_is_no_longer_forced_goes_on_in_the_waiting_run() {
    let named = json!({"type":"function","function":{"name":"get_weather"}});
    for choice in [json!("required"), named] {
        for later in [json!("auto"), choice.clone()] {
            let steps = json!([
                {"tools":[{"name":"other","input":{}}]},
                {"echo":true},
                kept_call("get_weather", "a"),
                {"read":[["a",62]]},
                {"tools":[{"name":"other","input":{}}, {"name":"get_weather","input":{"city":"b"}}]},
                {"text":"Rain and more rain STOP"}
            ]);
            let is_named = choice.is_object();
            let steps = if is_named { steps } else { json!(steps.as_array().unwrap()[2..]) };
            let g = agy_gateway(forecast(steps), &[]);
            let mut body = forecast_body();
            let mut other = weather_tool();
            other["function"]["name"] = json!("other");
            body["tools"].as_array_mut().unwrap().push(other);
            body["tool_choice"] = choice.clone();
            body["parallel_tool_calls"] = json!(false);
            let call = g.chat(None, &body).json();
            if is_named {
                assert_eq!(
                    content(&call),
                    "other!=the client asks for a call of get_weather now, and of no other tool;"
                );
            }
            assert_eq!(call["choices"][0]["message"]["tool_calls"][0]["function"]["name"], "get_weather");
            let mut next = with_result(&body, &call, &numbered(600_000));
            next["tool_choice"] = later.clone();
            next["parallel_tool_calls"] = json!(true);
            next["max_tokens"] = json!(1_000);
            let mut call = g.chat(None, &next).json();
            let name = |call: &Value| call["choices"][0]["message"]["tool_calls"][0]["function"]["name"].clone();
            if !is_named || later == "auto" {
                // The other tool is there as soon as it is no longer ruled out.
                assert_eq!(name(&call), "other", "{call}");
                next = with_result(&next, &call, "short");
                call = g.chat(None, &next).json();
            }
            assert_eq!(name(&call), "get_weather", "{call}");
            let mut next = with_result(&next, &call, "short");
            next["stop"] = json!([" STOP"]);
            next["max_tokens"] = json!(2);
            assert_eq!(content(&g.chat(None, &next).json()), "Rain and");
            assert_eq!(g.records().len(), 1);
            assert_eq!(
                g.records()[0]["tools"],
                json!(["get_weather", "other", "read_result_part", "gateway_view_picture"])
            );
            g.assert_no_cli_left();
        }
    }
}

/// A model that keeps calling another tool than the one asked for does not hold its slot until the
/// run's time is up: each call that is refused is one of the rounds the run may have.
#[test]
fn calls_refused_for_a_named_tool_count_as_rounds() {
    for (refused, ends) in [(2, false), (4, true)] {
        let mut steps = vec![json!({"tools":[{"name":"other","input":{}}]}); refused];
        steps.push(kept_call("get_weather", "a"));
        let g = agy_gateway(forecast(json!(steps)), &["--max-rounds", "3"]);
        let mut body = forecast_body();
        let mut other = weather_tool();
        other["function"]["name"] = json!("other");
        body["tools"].as_array_mut().unwrap().push(other);
        body["tool_choice"] = json!({"type":"function","function":{"name":"get_weather"}});
        let answer = g.chat(None, &body);
        if ends {
            assert_eq!(answer.status, 502, "{}", answer.body);
            assert!(answer.body.contains("the model used too many tool rounds"), "{}", answer.body);
        } else {
            let call = &answer.json()["choices"][0]["message"]["tool_calls"][0]["function"]["name"];
            assert_eq!(call, "get_weather", "{}", answer.body);
        }
        model_gateway::admin::Client::new(&g.dir.join("state")).unwrap().call(json!({"cmd":"evict"})).unwrap();
        g.assert_no_cli_left();
    }
}

/// A conversation keeps the system prompt it was begun with, so it goes on only for a turn that
/// asks for the same.
#[test]
fn a_turn_goes_on_only_in_a_conversation_that_was_told_its_choice() {
    for (next_choice, goes_on) in [("auto", false), ("required", true)] {
        let g = Gateway::start(script(with_lookup()), &agy_args(), Some(KEY));
        let mut body = lookup_body();
        body["tool_choice"] = json!("required");
        let mut follow = lookup_result(&body, &session(&g, KEY, "choice", &body));
        follow["tool_choice"] = json!("auto");
        let answer = session(&g, KEY, "choice", &follow);
        assert_eq!(content(&answer), "get_weather=sunny;");
        assert_eq!(g.records().len(), 1);
        let mut next = next_body(&follow, &answer);
        next["tool_choice"] = json!(next_choice);
        next["max_tokens"] = json!(500);
        session(&g, KEY, "choice", &next);
        let last = g.records().into_iter().find(|r| r["prompt"].as_str().unwrap().contains("Next question")).unwrap();
        assert_eq!(is_resume(&last), goes_on);
        let told = last["system"].as_str().unwrap().contains("Answer by calling one of the tools.");
        assert_eq!(told, next_choice == "required");
    }
}

#[test]
fn one_read_too_many_ends_the_run_whatever_follows_it() {
    let call = json!({"tools":[{"name":"get_weather","input":{"city":"b"}}]});
    for end in [json!({"text":"All is well."}), json!({"text":"All is well.","no_deltas":true}), json!({}), call] {
        for _ in 0..8 {
            let g = agy_gateway(forecast(json!([{"read":[["none",2]],"times":101}, end])), &[]);
            let answer = g.chat(None, &forecast_body());
            assert_eq!(answer.status, 502, "{}", answer.body);
            assert!(answer.body.contains("the model read parts of long tool results too many times"));
            g.assert_no_cli_left();
        }
    }
}

#[test]
fn a_read_beside_calls_of_the_client_is_not_shown_and_a_call_may_be_left_out() {
    for left_out in [false, true] {
        let calls = json!([{"name":"get_weather","input":{"city":"b"}}, {"part_of":"a","part":2},
            {"name":"get_weather","input":{"city":"c"}}]);
        let steps = json!([kept_call("get_weather", "a"), {"tools":calls,"together":true}, {"echo":true}]);
        let g = agy_gateway(forecast(steps), &[]);
        let (body, text) = (forecast_body(), numbered(12_000));
        let mut body = with_result(&body, &g.chat(None, &body).json(), &text);
        let mut message = g.chat(None, &body).json()["choices"][0]["message"].clone();
        let calls = message["tool_calls"].as_array_mut().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|c| c["function"]["name"] == "get_weather"));
        if left_out {
            calls.pop();
        }
        let results: Vec<Value> = calls
            .iter()
            .map(|c| json!({"role":"tool","tool_call_id":c["id"],"content":c["function"]["arguments"]}))
            .collect();
        let messages = body["messages"].as_array_mut().unwrap();
        messages.push(message);
        messages.extend(results);
        let answer = g.chat(None, &body).json();
        assert!(content(&answer).contains("read_result_part=[Part 2 of 2 of tool result"));
        assert_eq!(content(&answer).contains("get_weather!=the client sent no result for this call;"), left_out);
        assert_eq!(content(&answer).matches("get_weather={\"city\":").count(), if left_out { 1 } else { 2 });
        assert_eq!(g.records().len(), 1);
    }
}

/// On the other routes too, with a result marked as an error among them.
#[test]
fn several_long_results_can_be_read_after_a_resume_and_over_responses() {
    let g = Gateway::start(
        script(json!([
            {"when":"Next question","steps":[{"read":[["b",6],["a",2]]},{"echo":true}]},
            {"when":"forecast","steps":[
                {"tools":[kept_call("get_weather", "a")["tools"][0], kept_call("get_weather", "b")["tools"][0]],
                 "together":true},
                {"text":"Both are here."}
            ]}
        ])),
        &agy_args(),
        Some(KEY),
    );
    let headers = format!("x-api-key: {KEY}\r\nmodel-gateway-session: long\r\n");
    let send = |body: &Value| {
        let reply = request_with(g.addr, "POST", "/v1/messages", &headers, Some(&body.to_string()));
        assert_eq!(reply.status, 200, "{}", reply.body);
        reply.json()
    };
    let tool = json!({"name":"get_weather","input_schema":{"type":"object"}});
    let mut body = json!({"model":AGY_MODEL,"max_tokens":64_000,"tools":[tool],"messages":[user("forecast")]});
    let calls = send(&body)["content"].clone();
    assert_eq!(calls.as_array().unwrap().len(), 2);
    let (a, b) = (numbered(12_000), numbered(60_000).replace('0', "x"));
    let by_city = |call: &Value| {
        let error = call["input"]["city"] == "b";
        json!({"type":"tool_result","tool_use_id":call["id"],"is_error":error,"content":if error { &b } else { &a }})
    };
    let results: Vec<Value> = calls.as_array().unwrap().iter().map(by_city).collect();
    let more = [json!({"role":"assistant","content":calls}), json!({"role":"user","content":results})];
    body["messages"].as_array_mut().unwrap().extend(more);
    let answer = send(&body);
    assert_eq!(answer["content"][0]["text"], "Both are here.");
    let more = [json!({"role":"assistant","content":answer["content"]}), user("Next question")];
    body["messages"].as_array_mut().unwrap().extend(more);
    let next = send(&body);
    assert!(next["content"][0]["text"] == format!("b6={};a2={};", part(&b, 6), part(&a, 2)));
    assert_eq!(g.records().iter().filter(|r| is_resume(r)).count(), 1);

    let g = agy_gateway(forecast(json!([kept_call("get_weather", "a"), {"read":[["a",2]]}, {"echo":true}])), &[]);
    let tool = json!({"type":"function","name":"get_weather","parameters":{"type":"object"}});
    let mut body = json!({"model":AGY_MODEL,"tools":[tool],"input":[user("forecast")]});
    let ask = |body: &Value| g.request("POST", "/v1/responses", None, Some(&body.to_string())).json();
    let call = ask(&body)["output"][0].clone();
    let result = json!({"type":"function_call_output","call_id":call["call_id"],"output":a});
    body["input"].as_array_mut().unwrap().extend([call, result]);
    let answer = ask(&body);
    assert!(answer["output"][0]["content"][0]["text"] == format!("a2={};", part(&a, 2)), "{answer}");
    assert_eq!(answer["output"].as_array().unwrap().len(), 1);
}

#[test]
fn a_broken_screenshot_does_not_change_the_clients_tool_status() {
    for error in [false, true] {
        let g = agy_gateway(forecast(json!([kept_call("get_weather", "a"), {"text":"Done"}])), &[]);
        let mut body = json!({"model":AGY_MODEL,"max_tokens":1024,"messages":[user("forecast")],
            "tools":[{"name":"get_weather","input_schema":{"type":"object"}}]});
        let first = messages(g.addr, None, &body).json();
        let call = first["content"].as_array().unwrap().iter().find(|c| c["type"] == "tool_use").unwrap();
        let result = json!({"type":"tool_result","tool_use_id":call["id"],"is_error":error,"content":[
            {"type":"text","text":"Client status"},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw0KGgo="}}
        ]});
        body["messages"].as_array_mut().unwrap().extend([
            json!({"role":"assistant","content":first["content"]}),
            json!({"role":"user","content":[result]}),
        ]);
        assert_eq!(messages(g.addr, None, &body).json()["content"][0]["text"], "Done");
        let records = g.records();
        let call = &records[0]["calls"][0];
        assert_eq!(call["is_error"], error);
        assert_eq!(call["images"], 0);
        let text = call["text"].as_str().unwrap();
        assert!(text.contains("Client status") && text.contains("could not be decoded"));
    }
}

#[test]
fn a_short_tool_result_shows_one_overview_and_keeps_the_original_for_zoom() {
    // 1601 x 3, wide enough to need scaling even though the PNG compresses well.
    const WIDE: &str =
        "iVBORw0KGgoAAAANSUhEUgAABkEAAAADAQAAAAAMqZXMAAAAD0lEQVR4nGNgGAWjgFYAAAJeAAEkQ0mrAAAAAElFTkSuQmCC";
    let id = picture_id(WIDE);
    let g = agy_gateway(
        forecast(json!([
            kept_call("get_weather", "a"),
            {"tools":[{"name":"gateway_view_picture","input":{"picture":id,"region":"bottom-right"}}]},
            {"tools":[{"name":"gateway_view_picture","input":{"picture":id,"region":"bottom-right","subregion":"left"}}]},
            {"tools":[{"name":"gateway_view_picture","input":{"picture":id,"region":"unknown"}}]},
            {"text":"Done"}
        ])),
        &[],
    );
    let mut body = json!({"model":AGY_MODEL,"max_tokens":1024,"messages":[user("forecast")],
        "tools":[{"name":"get_weather","input_schema":{"type":"object"}}]});
    let first = messages(g.addr, None, &body).json();
    let call = first["content"].as_array().unwrap().iter().find(|c| c["type"] == "tool_use").unwrap();
    let image = json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":WIDE}});
    let result = json!({"type":"tool_result","tool_use_id":call["id"],"content":[image]});
    body["messages"]
        .as_array_mut()
        .unwrap()
        .extend([json!({"role":"assistant","content":first["content"]}), json!({"role":"user","content":[result]})]);
    let answer = messages(g.addr, None, &body);
    assert_eq!(answer.json()["content"][0]["text"], "Done");
    let calls = &g.records()[0]["calls"];
    assert_eq!(calls[0]["images"], 1);
    assert_eq!(calls[1]["images"], 1);
    assert!(calls[1]["text"].as_str().unwrap().contains("bottom-right region"));
    assert_eq!(calls[2]["images"], 1);
    assert!(calls[2]["text"].as_str().unwrap().contains("left within bottom-right"));
    assert_eq!(calls[3]["is_error"], true);
    assert_eq!(calls[3]["images"], 0);
}

#[test]
fn a_result_with_an_image_goes_to_the_run_that_waits_for_it_only_from_its_own_session() {
    let g = Gateway::start(script(with_lookup()), &agy_args(), Some(KEY));
    let tool = json!({"name":"get_weather","input_schema":{"type":"object"}});
    let mut body = json!({"model":AGY_MODEL,"max_tokens":1_000,"tools":[tool],"messages":[user("forecast")]});
    let send = |session: &str, body: &Value| {
        let headers = format!("x-api-key: {KEY}\r\nmodel-gateway-session: {session}\r\n");
        request_with(g.addr, "POST", "/v1/messages", &headers, Some(&body.to_string()))
    };
    let calls = send("one", &body).json()["content"].clone();
    let call = calls.as_array().unwrap().iter().find(|c| c["type"] == "tool_use").unwrap();
    let image = json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":PNG}});
    let result = json!([{"type":"tool_result","tool_use_id":call["id"],"content":[image]}]);
    let more = [json!({"role":"assistant","content":calls}), json!({"role":"user","content":result})];
    body["messages"].as_array_mut().unwrap().extend(more);
    let pid = u32::try_from(g.records()[0]["pid"].as_u64().unwrap()).unwrap();
    let refused = send("two", &body);
    assert_eq!(refused.status, 409, "{}", refused.body);
    assert!(pid_alive(pid));
    let answer = send("one", &body);
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert_eq!(answer.json()["stop_reason"], "end_turn");
    assert_eq!(g.records().len(), 1, "the waiting run took the result");
    assert!(wait_gone(pid, std::time::Duration::from_secs(10)), "the run went on waiting");
}

fn session(g: &Gateway, key: &str, id: &str, body: &Value) -> Value {
    let resp = request_with(
        g.addr,
        "POST",
        "/v1/chat/completions",
        &format!("Authorization: Bearer {key}\r\nmodel-gateway-session: {id}\r\n"),
        Some(&body.to_string()),
    );
    assert_eq!(resp.status, 200, "{}", resp.body);
    resp.json()
}

fn is_resume(record: &Value) -> bool {
    args_of(record).iter().any(|a| a == "--conversation")
}

fn first_body() -> Value {
    json!({"model":AGY_MODEL, "reasoning_effort":"low",
        "messages":[{"role":"system","content":"Be brief."}, user("Say hello")]})
}

fn next_body(first: &Value, reply: &Value) -> Value {
    let mut body = first.clone();
    body["messages"].as_array_mut().unwrap().extend([reply["choices"][0]["message"].clone(), user("Next question")]);
    body
}

#[test]
fn assistant_trailing_whitespace_survives_round_trips_and_word_edits_restart() {
    let g = Gateway::start(
        script(json!([
            {"when":"Say hello","steps":[{"text":"First answer \n"}]},
            {"when":"Next question","steps":[{"text":"Continued"}]}
        ])),
        &agy_args(),
        Some(KEY),
    );
    for (id, text, resume) in
        [("exact", "First answer \n", true), ("trim", "First answer", true), ("edit", "Changed answer", false)]
    {
        let first = first_body();
        let mut next = next_body(&first, &session(&g, KEY, id, &first));
        assert_eq!(next["messages"][2]["content"], "First answer \n");
        next["messages"][2]["content"] = json!(text);
        let answer = session(&g, KEY, id, &next);
        assert_eq!(answer["choices"][0]["message"]["content"] == "Continued", resume, "{id}");
    }
    assert_eq!(g.records().iter().filter(|r| is_resume(r)).count(), 2);
}

#[test]
fn assistant_text_before_a_tool_call_can_be_trimmed_but_not_rewritten() {
    let mut scenarios = with_lookup();
    scenarios[3]["steps"][0]["text"] = json!("Checking.\n");
    let g = Gateway::start(script(scenarios), &agy_args(), Some(KEY));
    for (id, text, answer) in [
        ("exact", "Checking.\n", "get_weather=sunny;"),
        ("trim", "Checking.", "get_weather=sunny;"),
        ("edit", "Rewritten.", "Fresh tool result"),
    ] {
        let body = lookup_body();
        let mut follow = lookup_result(&body, &session(&g, KEY, id, &body));
        assert_eq!(follow["messages"][1]["content"], "Checking.\n");
        follow["messages"][1]["content"] = json!(text);
        let result = session(&g, KEY, id, &follow);
        assert_eq!(result["choices"][0]["message"]["content"], answer, "{id}");
    }
    assert_eq!(g.records().len(), 4);
}

const AGY_BYTES: usize = 191_985;

#[test]
fn agy_checks_utf8_bytes_after_flattening_before_starting_the_cli() {
    let g = agy_gateway(plain(), &[]);
    let models = g.request("GET", "/v1/models", None, None).json();
    let entries = models["data"].as_array().unwrap();
    let one = g.request("GET", &format!("/v1/models/{AGY_MODEL}"), None, None).json();
    assert_eq!(one["max_input_bytes"], AGY_BYTES);
    assert!(entries.contains(&one));
    assert!(entries
        .iter()
        .filter(|m| m["gateway_provider"] != "Antigravity")
        .all(|m| m.get("max_input_bytes").is_none()));
    let exact = format!("{}?", "é".repeat(AGY_BYTES / 2));
    let mut body = json!({"model":AGY_MODEL,"messages":[user(&exact)]});
    assert_eq!(g.chat(None, &body).status, 200);
    assert_eq!(g.records()[0]["prompt"], exact);
    body["messages"] = json!([user(&format!("{exact}!"))]);
    let over = g.chat(None, &body);
    assert_eq!(over.status, 400);
    assert_eq!(over.json()["error"]["code"], "context_length_exceeded");
    assert!(over.body.contains("191985") && over.body.contains("compact"));
    assert!(over.body.contains("per user message"));
    body["messages"] =
        json!([user(&"x".repeat(AGY_BYTES - 50)), {"role":"assistant","content":"ok"},user("Final question?")]);
    body["stream"] = json!(true);
    assert_eq!(g.chat(None, &body).status, 400);
    let refused = messages(g.addr, None, &body);
    assert_eq!(refused.status, 400);
    assert!(refused.body.contains("prompt is too long") && refused.body.contains("cannot start again"));
    assert_eq!(g.records().len(), 1);
}

#[test]
fn agy_refused_restart_logs_why_without_request_content() {
    let g = agy_gateway(with_lookup(), &[]);
    let first = lookup_body();
    let mut follow = lookup_result(&first, &g.chat(None, &first).json());
    follow["messages"][0]["content"] = json!("private-history-marker");
    follow["messages"][2]["content"] = json!("x".repeat(AGY_BYTES));

    assert_eq!(g.chat(None, &follow).status, 400);
    assert!(g.wait_log("run restart refused: history changed at index 0 (user)"));
    assert!(!g.log().contains("private-history-marker"));
    assert_eq!(g.records().len(), 1);
}

const RECOVER: &str = "The tool calls you were waiting for are done";

fn recover_scenarios(resume: Value, final_step: Value) -> Value {
    json!([
        {"when":RECOVER,"steps":resume},
        {"when":"newcomer","steps":[{"text":"New answer"}]},
        {"when":"forecast","steps":[
            {"tools":[{"name":"get_weather","input":{"city":"Paris","day":1}}]},
            final_step
        ]}
    ])
}

fn recovery_follow(g: &Gateway, key: Option<&str>) -> Value {
    let first = lookup_body();
    let mut follow = lookup_result(&first, &g.chat(key, &first).json());
    follow["messages"][2]["content"] = json!(format!("sunny {}", "x".repeat(AGY_BYTES)));
    follow
}

fn evict_lookups(g: &Gateway) {
    let admin = model_gateway::admin::Client::new(&g.dir.join("state")).unwrap();
    assert_eq!(admin.call(json!({"cmd":"evict"})).unwrap()["evicted"], 1);
}

#[test]
fn agy_recovery_survives_lost_processes_with_wal_and_no_repeated_tool() {
    let mut answers = Vec::new();
    for loss in ["evicted", "capacity", "timeout", "killed", "failed"] {
        let g = agy_gateway(
            recover_scenarios(json!([{"text":"Recovered"}]), json!({"error":"fake CLI failure"})),
            &["--max-runs", "1", "--followup-timeout", if loss == "timeout" { "1" } else { "30" }],
        );
        let follow = recovery_follow(&g, None);
        let first = g.records().pop().unwrap();
        let db = first["db"].as_str().unwrap();
        match loss {
            "failed" => assert_eq!(g.chat(None, &follow).status, 502),
            "evicted" => evict_lookups(&g),
            "capacity" => {
                assert_eq!(g.chat(None, &json!({"model":AGY_MODEL,"messages":[user("newcomer")]})).status, 200)
            }
            "killed" => {
                let pid = first["pid"].as_u64().unwrap().to_string();
                let status = if cfg!(windows) {
                    std::process::Command::new("taskkill")
                        .args(["/F", "/PID", &pid, "/FI", "IMAGENAME eq fake-agy.exe"])
                        .output()
                        .unwrap()
                        .status
                } else {
                    std::process::Command::new("kill").args(["-KILL", &pid]).status().unwrap()
                };
                assert!(status.success());
            }
            "timeout" => {}
            _ => unreachable!(),
        }
        g.assert_no_cli_left();
        let leftovers = Path::new(&format!("{db}-wal")).exists() && Path::new(&format!("{db}-shm")).exists();
        let response = g.chat(None, &follow);
        let recovery = g.records().into_iter().find(is_resume);
        answers.push((
            loss,
            response.status,
            response.json()["choices"][0]["message"]["content"].as_str().unwrap_or_default().to_owned(),
            leftovers,
            recovery.is_some(),
        ));
        if let Some(recovery) = recovery {
            assert_eq!(first["conversation"], recovery["conversation"]);
            assert_eq!(recovery["calls"], json!([]));
            assert!(recovery["prompt"].as_str().unwrap().contains("sunny"));
            assert!(!Path::new(&format!("{db}-wal")).exists());
            assert!(!Path::new(&format!("{db}-shm")).exists());
        }
    }
    assert!(
        answers
            .iter()
            .all(|(_, status, answer, wal, resumed)| *status == 200 && answer == "Recovered" && *wal && *resumed),
        "{answers:?}"
    );
}

#[test]
fn agy_recovery_accepts_reordered_tools_but_rejects_a_changed_schema() {
    let g = agy_gateway(recover_scenarios(json!([{"text":"Recovered"}]), json!({"text":"Unexpected"})), &[]);
    let first = two_tool_lookup_body();
    let mut follow = lookup_result(&first, &g.chat(None, &first).json());
    follow["tools"].as_array_mut().unwrap().reverse();
    // Keep full replay over the limit so only recovery can succeed.
    follow["messages"][2]["content"] = json!(format!("sunny {}", "x".repeat(AGY_BYTES)));
    evict_lookups(&g);
    g.assert_no_cli_left();

    let mut changed = follow.clone();
    changed["tools"][0]["function"]["parameters"]["required"] = json!([]);
    let denied = g.chat(None, &changed);
    assert_eq!(denied.status, 400, "{}", denied.body);
    assert_eq!(denied.json()["error"]["code"], "context_length_exceeded");
    assert!(g.wait_log("Antigravity recovery refused: tools changed"));
    let original = g.records();
    assert_eq!(original.len(), 1);

    let reply = g.chat(None, &follow);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(content(&reply.json()), "Recovered");
    let records = g.records();
    assert_eq!(records.len(), 2);
    let resumed = records.into_iter().find(is_resume).unwrap();
    assert_eq!(resumed["conversation"], original[0]["conversation"]);
    assert!(resumed["prompt"].as_str().unwrap().contains("sunny"));
}

#[test]
fn agy_recovery_cleans_the_idle_conversation_it_displaces_in_the_same_session() {
    let scenarios = recover_scenarios(json!([{"text":"Recovered"}]), json!({"text":"Unexpected"}));
    let g = Gateway::start(script(scenarios), &agy_args(), Some(KEY));
    let send = |body: &Value| session(&g, KEY, "owner", body);
    let first = lookup_body();
    let mut follow = lookup_result(&first, &send(&first));
    follow["messages"][2]["content"] = json!("x".repeat(AGY_BYTES));
    let interrupted = g.records().pop().unwrap();
    evict_lookups(&g);
    g.assert_no_cli_left();
    assert!(g.wait_log("run ended: the operator evicted the run waiting for tool results"));

    let other = json!({"model":AGY_MODEL,"messages":[user("newcomer")]});
    assert_eq!(content(&send(&other)), "New answer");
    let idle = g.records().into_iter().find(|r| r["conversation"] != interrupted["conversation"]).unwrap();
    assert!(Path::new(idle["db"].as_str().unwrap()).exists());

    assert_eq!(content(&send(&follow)), "Recovered");
    let resumed = g.records().into_iter().find(is_resume).unwrap();
    assert_eq!(resumed["conversation"], interrupted["conversation"]);
    assert_superseded_db_removed(&idle);
    assert!(Path::new(interrupted["db"].as_str().unwrap()).exists());
    assert!(!g.log().contains("run restart:"));
}

#[test]
fn agy_recovery_checks_scope_history_ids_and_consumes_a_record_once() {
    use model_gateway::keys::{KeyFile, KeyOptions};
    let dir = unique_dir();
    let path = dir.join("keys.json");
    let mut keys = KeyFile::default();
    let (key, _) = keys.generate("one", KeyOptions::default()).unwrap();
    let (other, _) = keys.generate("two", KeyOptions::default()).unwrap();
    keys.save(&path).unwrap();
    let g = agy_gateway(
        recover_scenarios(json!([{"delay_ms":400},{"text":"Recovered"}]), json!({"text":"Unexpected"})),
        &["--keys", path.to_str().unwrap()],
    );
    let send = |key: &str, id: &str, body: &Value| {
        request_with(
            g.addr,
            "POST",
            "/v1/chat/completions",
            &format!("Authorization: Bearer {key}\r\nmodel-gateway-session: {id}\r\n"),
            Some(&body.to_string()),
        )
    };
    let first = lookup_body();
    let reply = session(&g, key.expose(), "owner", &first);
    let mut follow = lookup_result(&first, &reply);
    follow["messages"][2]["content"] = json!("x".repeat(AGY_BYTES));
    evict_lookups(&g);
    g.assert_no_cli_left();
    let mut changed = follow.clone();
    changed["messages"][0]["content"] = json!("changed");
    let mut unknown = follow.clone();
    unknown["messages"][2]["tool_call_id"] = json!("call_unknown");
    for denied in [
        send(other.expose(), "owner", &follow),
        send(key.expose(), "other", &follow),
        send(key.expose(), "owner", &changed),
        send(key.expose(), "owner", &unknown),
    ] {
        assert_eq!(denied.status, 400, "{}", denied.body);
    }

    assert!(g.wait_log("Antigravity recovery refused: history changed at index 0 (user)"));
    // Stateless follow-ups do not share the session-start lock. Test the record claim itself below.
    assert_eq!(send(key.expose(), "owner", &follow).status, 200);
    assert!(g.wait_log("Antigravity recovery: resumed the interrupted tool exchange"));
    drop(g);
    std::fs::remove_dir_all(dir).unwrap();

    let g = agy_gateway(
        recover_scenarios(json!([{"delay_ms":400},{"text":"Recovered"}]), json!({"text":"Unexpected"})),
        &[],
    );
    let follow = recovery_follow(&g, None);
    evict_lookups(&g);
    g.assert_no_cli_left();
    let (one, two) = std::thread::scope(|scope| {
        let a = scope.spawn(|| g.chat(None, &follow));
        let b = g.chat(None, &follow);
        (a.join().unwrap(), b)
    });
    assert_eq!([one.status, two.status].into_iter().filter(|&s| s == 200).count(), 1);
    assert_eq!(g.records().iter().filter(|r| is_resume(r)).count(), 1);
}

#[test]
fn agy_recovery_replays_at_the_limit_only_if_history_fits() {
    for long in [false, true] {
        let mut scenarios = recover_scenarios(json!([{"error":"fake CLI failure"}]), json!({"text":"Unexpected"}));
        scenarios.as_array_mut().unwrap().insert(1, json!({"when":"sunny","steps":[{"text":"Replayed"}]}));
        let g = agy_gateway(scenarios, &[]);
        let mut follow = recovery_follow(&g, None);
        if !long {
            follow["messages"][2]["content"] = json!("sunny");
        }
        evict_lookups(&g);
        g.assert_no_cli_left();
        for _ in 0..2 {
            let reply = g.chat(None, &follow);
            assert_eq!(reply.status, 502, "{}", reply.body);
            g.assert_no_cli_left();
        }
        let reply = g.chat(None, &follow);
        assert_eq!(g.records().iter().filter(|r| is_resume(r)).count(), 2);
        if long {
            assert_eq!(reply.status, 400, "{}", reply.body);
            assert_eq!(reply.json()["error"]["code"], "context_length_exceeded");
        } else {
            assert_eq!(reply.status, 200, "{}", reply.body);
            assert_eq!(content(&reply.json()), "Replayed");
        }
    }
}

#[test]
fn agy_recovery_throttles_do_not_spend_attempts_or_retry_by_themselves() {
    for error in [
        "No capacity available for model test on the server",
        "5-hour third-party usage limit reached. Switch to Gemini models or wait for your limit to reset. Resets in 4h29m17s.",
    ] {
        let g = agy_gateway(recover_scenarios(json!([{"error":error}]), json!({"text":"Unexpected"})), &[]);
        let follow = recovery_follow(&g, None);
        evict_lookups(&g);
        for n in 1..=3 {
            let reply = g.chat(None, &follow);
            assert_eq!(reply.status, 429, "{}", reply.body);
            assert!(reply.header("retry-after").is_some());
            g.assert_no_cli_left();
            assert_eq!(g.records().iter().filter(|r| is_resume(r)).count(), n);
        }
    }
}

#[test]
fn agy_recovery_disconnects_do_not_spend_attempts() {
    let g = agy_gateway(
        recover_scenarios(json!([{"delay_ms":3000},{"text":"Recovered"}]), json!({"text":"Unexpected"})),
        &[],
    );
    let mut follow = recovery_follow(&g, None);
    evict_lookups(&g);
    follow["stream"] = json!(true);
    for n in 2..=3 {
        let stream = send(g.addr, "POST", "/v1/chat/completions", None, Some(&follow.to_string()), true);
        g.wait_records(n);
        drop(stream);
        g.assert_no_cli_left();
    }
    follow["stream"] = json!(false);
    let reply = g.chat(None, &follow);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(content(&reply.json()), "Recovered");
    assert_eq!(g.records().iter().filter(|r| is_resume(r)).count(), 3);
}

#[test]
fn agy_recovery_expires_and_cleans_files() {
    let scenarios = recover_scenarios(json!([{"text":"Recovered"}]), json!({"text":"Unexpected"}));
    let g = agy_gateway(scenarios, &["--agy-session-idle-timeout", "1"]);
    let follow = recovery_follow(&g, None);
    let record = g.records().pop().unwrap();
    let db = Path::new(record["db"].as_str().unwrap());
    let work = Path::new(record["cwd"].as_str().unwrap());
    evict_lookups(&g);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while db.exists() || work.exists() {
        assert!(std::time::Instant::now() < until, "expired files still exist");
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    assert_eq!(g.chat(None, &follow).status, 400);
    assert_eq!(g.records().len(), 1);
}

#[test]
fn agy_recovery_keeps_parts_and_pictures_and_allows_polling_again() {
    let g = agy_gateway(
        recover_scenarios(
            json!([{"read_input":true},{"tools":[{"name":"gateway_view_picture","input":{"picture":picture_id(PNG)}}]},
                {"tools":[{"name":"get_weather","input":{"city":"Paris","day":1}}]},
                {"tools":[{"name":"get_weather","input":{"city":"Paris","day":1}}]},
                {"echo":true}]),
            json!({"text":"Unexpected"}),
        ),
        &[],
    );
    let mut body = json!({"model":AGY_MODEL,"max_tokens":1024,"messages":[user("forecast")],
        "tools":[{"name":"get_weather","input_schema":{"type":"object"}}]});
    let first = messages(g.addr, None, &body).json();
    let call = first["content"].as_array().unwrap().iter().find(|c| c["type"] == "tool_use").unwrap();
    let result = "xyz".repeat(AGY_BYTES / 3);
    let image = json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":PNG}});
    let results = json!([{"type":"tool_result","tool_use_id":call["id"],
        "content":[{"type":"text","text":result}, image]}]);
    body["messages"]
        .as_array_mut()
        .unwrap()
        .extend([json!({"role":"assistant","content":first["content"]}), json!({"role":"user","content":results})]);
    evict_lookups(&g);
    g.assert_no_cli_left();
    let reply = messages(g.addr, None, &body);
    assert_eq!(reply.status, 200, "{}", reply.body);
    let reply = reply.json();
    let call = reply["content"].as_array().unwrap().iter().find(|c| c["type"] == "tool_use").unwrap();
    body["messages"].as_array_mut().unwrap().extend([
        json!({"role":"assistant","content":reply["content"]}),
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":call["id"],"content":"polled again"}]}),
    ]);
    let done = messages(g.addr, None, &body);
    assert_eq!(done.status, 200, "{}", done.body);
    assert!(done.body.contains("get_weather=polled again;"));
    let resumed = g.records().into_iter().find(is_resume).unwrap();
    assert!(resumed["parts"][0]["text"].as_str().unwrap().contains(&"xyz".repeat(100)));
    assert_eq!(resumed["calls"][0]["images"], 1);
    assert_eq!(resumed["calls"][1]["is_error"], true);
    assert!(resumed["calls"][1]["text"].as_str().unwrap().contains("result is in the message above"));
    assert_eq!(resumed["calls"][2]["is_error"], false);
}

#[test]
fn agy_recovery_forwards_the_unanswered_call_beside_a_duplicate() {
    let call = |day| json!({"name":"get_weather","input":{"city":"Paris","day":day}});
    let both = json!({"tools":[call(1),call(2)],"together":true});
    let g = agy_gateway(
        json!([
            {"when":RECOVER,"steps":[both.clone(),{"echo":true}]},
            {"when":"forecast","steps":[both,{"text":"Unexpected"}]}
        ]),
        &[],
    );
    let first = lookup_body();
    let first_reply = g.chat(None, &first).json();
    let assistant = &first_reply["choices"][0]["message"];
    let calls = assistant["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    let day =
        |c: &Value| serde_json::from_str::<Value>(c["function"]["arguments"].as_str().unwrap()).unwrap()["day"].clone();
    let answered = calls.iter().find(|c| day(c) == 1).unwrap();
    let mut follow = first;
    follow["messages"]
        .as_array_mut()
        .unwrap()
        .extend([assistant.clone(), json!({"role":"tool","tool_call_id":answered["id"],"content":"sunny"})]);
    evict_lookups(&g);
    let reply = g.chat(None, &follow);
    assert_eq!(reply.status, 200, "{}", reply.body);
    let reply = reply.json();
    let assistant = &reply["choices"][0]["message"];
    let calls = assistant["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(day(&calls[0]), 2);
    follow["messages"]
        .as_array_mut()
        .unwrap()
        .extend([assistant.clone(), json!({"role":"tool","tool_call_id":calls[0]["id"],"content":"cloudy"})]);
    let done = g.chat(None, &follow);
    assert_eq!(done.status, 200, "{}", done.body);
    assert!(content(&done.json()).contains("get_weather=cloudy;"));
}

#[test]
fn agy_recovery_does_not_suppress_calls_after_full_replay() {
    let g = agy_gateway(
        json!([
            {"when":RECOVER,"missing":true},
            {"when":"forecast","steps":[{"tools":[{"name":"get_weather","input":{"city":"Paris","day":1}}]}]}
        ]),
        &[],
    );
    let first = lookup_body();
    let follow = lookup_result(&first, &g.chat(None, &first).json());
    evict_lookups(&g);
    let reply = g.chat(None, &follow);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.json()["choices"][0]["message"]["tool_calls"].as_array().unwrap().len(), 1);
    assert_eq!(g.records().iter().filter(|r| is_resume(r)).count(), 1);
    assert_eq!(g.records().len(), 3);
}

#[test]
fn agy_recovery_rechecks_the_prior_database_if_it_loses_a_process_before_user_input() {
    for when in ["before_init", "after_init"] {
        let mut scenarios = recover_scenarios(json!([{"text":"Recovered"}]), json!({"text":"Unexpected"}));
        scenarios[0]["resume_exit_once"] = json!(when);
        let g = agy_gateway(scenarios, &[]);
        let follow = recovery_follow(&g, None);
        evict_lookups(&g);
        let failed = g.chat(None, &follow);
        assert_eq!(failed.status, 502, "{when}: {}", failed.body);
        g.assert_no_cli_left();

        let reply = g.chat(None, &follow);
        assert_eq!(reply.status, 200, "{when}: {}", reply.body);
        assert_eq!(content(&reply.json()), "Recovered");
        let records = g.records();
        assert_eq!(records.iter().filter(|r| is_resume(r)).count(), 2);
        assert!(records.iter().all(|r| r["conversation"] == records[0]["conversation"]));
    }
}

#[test]
fn agy_recovery_accepts_the_users_words_after_results_and_ignores_shm_changes() {
    let g = agy_gateway(recover_scenarios(json!([{"text":"Recovered"}]), json!({"text":"Unexpected"})), &[]);
    let mut follow = recovery_follow(&g, None);
    follow["messages"].as_array_mut().unwrap().push(while_working("Please check tomorrow too."));
    let record = g.records().pop().unwrap();
    evict_lookups(&g);
    g.assert_no_cli_left();
    assert!(g.wait_log("run ended: the operator evicted the run waiting for tool results"));
    std::fs::write(format!("{}-shm", record["db"].as_str().unwrap()), "changed by a reader").unwrap();

    let reply = g.chat(None, &follow);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(content(&reply.json()), "Recovered");
    let resumed = g.records().into_iter().find(is_resume).unwrap();
    let (data, words) = resumed["prompt"].as_str().unwrap().split_once("The user now says:").unwrap();
    assert!(data.contains("sunny") && !data.contains("check tomorrow"));
    assert!(data.contains("Call it again only if the tool needs to run again."));
    assert!(words.contains("Please check tomorrow too.") && !words.contains("system-reminder"));
}

fn while_working(text: &str) -> Value {
    user(&format!("<system-reminder>\nThe user sent this while you were working. Read it before you go on:\n\n{text}\n</system-reminder>"))
}

#[test]
fn agy_recovery_cannot_cross_routes_or_public_and_direct_access() {
    let mut args = agy_args().to_vec();
    args.extend(["--trusted-proxy", "127.0.0.2", "--client-ip-header", "cf-connecting-ip"]);
    let g = Gateway::start(
        script(recover_scenarios(json!([{"text":"Recovered"}]), json!({"text":"Unexpected"}))),
        &args,
        Some(KEY),
    );
    let chat = "/v1/chat/completions";
    let headers = format!("Authorization: Bearer {KEY}\r\n");
    let tunnel = format!("CF-Connecting-IP: 203.0.113.9\r\n{headers}");
    let send = |public, route, body: &Value| {
        let (source, headers) = if public { ("127.0.0.2", &tunnel) } else { ("127.0.0.1", &headers) };
        from(source, g.addr, "POST", route, headers, Some(&body.to_string()))
    };
    for public in [false, true] {
        let first = lookup_body();
        let reply = send(public, chat, &first);
        assert_eq!(reply.status, 200, "{}", reply.body);
        let mut follow = lookup_result(&first, &reply.json());
        follow["messages"][2]["content"] = json!("x".repeat(AGY_BYTES));
        evict_lookups(&g);
        g.assert_no_cli_left();
        let crossed = send(!public, chat, &follow);
        assert_eq!(crossed.status, 400, "{}", crossed.body);
        assert_eq!(crossed.json()["error"]["code"], "context_length_exceeded");

        let call = &follow["messages"][1]["tool_calls"][0];
        let mut tool = weather_tool()["function"].clone();
        tool["type"] = json!("function");
        let alternate = json!({"model":AGY_MODEL,"tools":[tool],"input":[
            first["messages"][0],
            {"type":"function_call","call_id":call["id"],"name":call["function"]["name"],"arguments":call["function"]["arguments"]},
            {"type":"function_call_output","call_id":call["id"],"output":follow["messages"][2]["content"]}
        ]});
        let wrong_route = send(public, "/v1/responses", &alternate);
        assert_eq!(wrong_route.status, 400, "{}", wrong_route.body);
        assert_eq!(wrong_route.json()["error"]["code"], "context_length_exceeded");
        let reply = send(public, chat, &follow);
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert_eq!(content(&reply.json()), "Recovered");
    }
    assert_eq!(g.records().iter().filter(|r| is_resume(r)).count(), 2);
    assert_eq!(g.records().len(), 4);
}

#[test]
fn agy_recovery_preflights_oversized_words_before_displacing_a_waiting_run() {
    let mut scenarios = recover_scenarios(json!([{"text":"Recovered"}]), json!({"text":"Unexpected"}));
    scenarios[1]["steps"] = json!([
        {"tools":[{"name":"get_weather","input":{"city":"Paris","day":1}}]}, {"echo":true}
    ]);
    let g = agy_gateway(scenarios, &["--max-runs", "1"]);
    let follow = recovery_follow(&g, None);
    evict_lookups(&g);
    g.assert_no_cli_left();
    let mut other = lookup_body();
    other["messages"][0] = user("newcomer");
    let other = lookup_result(&other, &g.chat(None, &other).json());
    let mut oversized = follow.clone();
    oversized["messages"].as_array_mut().unwrap().push(while_working(&"x".repeat(AGY_BYTES)));
    let refused = g.chat(None, &oversized);
    assert_eq!(refused.status, 400, "{}", refused.body);
    assert_eq!(refused.json()["error"]["code"], "context_length_exceeded");
    let answer = g.chat(None, &other);
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert_eq!(content(&answer.json()), "get_weather=sunny;");
    assert_eq!(g.records().len(), 2, "the other process took its results and no replacement was launched");
    assert_eq!(content(&g.chat(None, &follow).json()), "Recovered");
}

#[test]
fn agy_recovery_retires_replayable_records_first() {
    let g = agy_gateway(
        recover_scenarios(json!([{"text":"Recovered"}]), json!({"error":"fake CLI failure"})),
        &["--max-runs", "1"],
    );
    let long = recovery_follow(&g, None);
    assert_eq!(g.chat(None, &long).status, 502);
    g.assert_no_cli_left();
    assert!(g.wait_log("run ended: the CLI reported an error"));
    let short = lookup_body();
    assert_eq!(g.chat(None, &short).status, 200);
    evict_lookups(&g);
    g.assert_no_cli_left();
    assert!(g.wait_log("run ended: the operator evicted the run waiting for tool results"));
    let answer = g.chat(None, &long);
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert_eq!(content(&answer.json()), "Recovered");
}

#[test]
fn agy_lost_process_explains_why_history_is_too_long_to_restart() {
    let g = agy_gateway(with_lookup(), &[]);
    let first = lookup_body();
    let mut follow = lookup_result(&first, &g.chat(None, &first).json());
    follow["messages"][2]["content"] = json!("x".repeat(AGY_BYTES));
    let admin = model_gateway::admin::Client::new(&g.dir.join("state")).unwrap();
    assert_eq!(admin.call(json!({"cmd":"evict"})).unwrap()["evicted"], 1);
    g.assert_no_cli_left();
    let first = g.records().pop().unwrap();
    std::fs::remove_file(first["db"].as_str().unwrap()).unwrap();

    let reply = g.chat(None, &follow);
    assert_eq!(reply.status, 400, "{}", reply.body);
    assert_eq!(reply.json()["error"]["code"], "context_length_exceeded");
    assert!(reply.body.contains("no matching Antigravity process") && reply.body.contains("cannot start again"));
    assert!(g.wait_log(
        "Antigravity stopped while waiting for tool results: the operator evicted the run waiting for tool results"
    ));
    assert!(
        g.wait_log("Antigravity replay refused: no matching run for tool results and history exceeds the input limit")
    );
    assert_eq!(g.records().len(), 1);
}

#[test]
fn large_history_can_resume_but_never_replays_a_truncated_fallback() {
    let g = Gateway::start(
        script(json!([
            {"when":"Next question","steps":[{"text":"Continued"}]},
            {"when":"Gone","missing":true,"steps":[{"text":"Unexpected replay"}]},
            {"when":"Say hello","steps":[{"text":"First answer"}]}
        ])),
        &agy_args(),
        Some(KEY),
    );
    let first = json!({"model":AGY_MODEL,"messages":[user(&format!("Say hello{}", "x".repeat(AGY_BYTES-10)))]});
    for (id, question) in [("valid", "Next question"), ("missing", "Gone"), ("over", &"x".repeat(AGY_BYTES + 1))] {
        let mut next = next_body(&first, &session(&g, KEY, id, &first));
        next["messages"][2] = user(question);
        let resp = request_with(
            g.addr,
            "POST",
            "/v1/chat/completions",
            &format!("Authorization: Bearer {KEY}\r\nmodel-gateway-session: {id}\r\n"),
            Some(&next.to_string()),
        );
        if id == "valid" {
            assert_eq!(resp.json()["choices"][0]["message"]["content"], "Continued");
        } else {
            assert_eq!(resp.status, 400, "{id}");
            assert_eq!(resp.json()["error"]["code"], "context_length_exceeded");
            if id == "missing" {
                assert!(resp.body.contains("saved conversation") && resp.body.contains("cannot start again"));
                assert!(g.wait_log("Antigravity restart: saved conversation not found before accepting input"));
            }
        }
    }
    let records = g.records();
    assert_eq!(records.len(), 5);
    assert_eq!(records.iter().filter(|r| is_resume(r)).count(), 2);
}

#[test]
fn matching_session_uses_only_new_input_and_retries_do_not_append_it_again() {
    let g = Gateway::start(script(plain()), &agy_args(), Some(KEY));
    let mut first = first_body();
    first["tools"] = json!([weather_tool()]);
    let reply = session(&g, KEY, "test", &first);
    let initial = g.records().pop().unwrap();
    let second = next_body(&first, &reply);
    let answer = session(&g, KEY, "test", &second);
    assert_eq!(answer["usage"], reply["usage"], "the prior user turn was already counted");
    let records = g.records();
    let resumed = records.iter().find(|r| is_resume(r)).unwrap();
    assert_eq!(resumed["conversation"], initial["conversation"]);
    assert_eq!(resumed["prompt"], "Next question");
    assert_eq!(resumed["agent_md"], initial["agent_md"]);
    assert_eq!(resumed["settings"], initial["settings"]);
    assert_eq!(resumed["tools"], json!(["get_weather", "read_result_part", "gateway_view_picture"]));
    assert_ne!(resumed["mcp_secret"], initial["mcp_secret"]);
    assert_ne!(resumed["mcp_url"], initial["mcp_url"]);
    assert_ne!(resumed["cwd"], initial["cwd"]);
    assert!(args_of(resumed).contains(&"--disable-slash-commands".into()));
    assert!(args_of(resumed).windows(2).any(|w| w == ["--agent", "gateway"]));
    session(&g, KEY, "test", &second);
    let records = g.records();
    assert_eq!(records.iter().filter(|r| is_resume(r)).count(), 1);
    let retry = records.iter().find(|r| r["conversation"] != initial["conversation"]).unwrap();
    let text = retry["prompt"].as_str().unwrap();
    assert!(text.contains("Say hello"));
    assert_eq!(text.matches("Next question").count(), 1);
    let mut edited = second;
    edited["messages"][3] = user("Edited question");
    session(&g, KEY, "test", &edited);
    let records = g.records();
    assert_eq!(records.iter().filter(|r| is_resume(r)).count(), 1);
    let edited = records.iter().find(|r| r["prompt"].as_str().unwrap().contains("Edited question")).unwrap();
    assert!(!edited["prompt"].as_str().unwrap().contains("Next question"));
    g.assert_no_cli_left();
}

#[test]
fn messages_sessions_are_separate_from_chat_and_require_an_explicit_header() {
    let g = Gateway::start(script(plain()), &agy_args(), Some(KEY));
    let first = first_body();
    let chat = session(&g, KEY, "same", &first);
    let mut body = json!({"model": AGY_MODEL, "system":"Be brief.", "output_config":{"effort":"low"},
        "messages":[user("Say hello"),chat["choices"][0]["message"],user("Result only")]});
    let send = |body: &Value| {
        let response = request_with(
            g.addr,
            "POST",
            "/v1/messages",
            &format!("x-api-key: {KEY}\r\nmodel-gateway-session: same\r\n"),
            Some(&body.to_string()),
        );
        assert_eq!(response.status, 200, "{}", response.body);
        response.json()
    };
    let one = send(&body);
    assert!(!g.records().iter().any(is_resume), "the chat thread belongs to another route");
    body["messages"]
        .as_array_mut()
        .unwrap()
        .extend([json!({"role":"assistant","content":one["content"]}), user("Say hello again")]);
    let two = send(&body);
    assert_eq!(two["usage"], one["usage"]);
    let records = g.records();
    let resumed = records.iter().find(|r| is_resume(r)).unwrap();
    assert_eq!(resumed["prompt"], "Say hello again");
    body["messages"]
        .as_array_mut()
        .unwrap()
        .extend([json!({"role":"assistant","content":two["content"]}), user("No header")]);
    assert_eq!(messages(g.addr, Some(KEY), &body).status, 200);
    assert_eq!(g.records().iter().filter(|r| is_resume(r)).count(), 1);
    g.assert_no_cli_left();
}

#[test]
fn edited_history_settings_and_other_session_or_key_start_from_their_own_messages() {
    use model_gateway::keys::{KeyFile, KeyOptions};
    let dir = unique_dir();
    let path = dir.join("keys.json");
    let mut keys = KeyFile::default();
    let (a, _) = keys.generate("a", KeyOptions::default()).unwrap();
    let (b, _) = keys.generate("b", KeyOptions::default()).unwrap();
    keys.save(&path).unwrap();
    let mut args = agy_args().to_vec();
    args.extend(["--agy-model", "gemini-helium", "--keys", path.to_str().unwrap()]);
    let g = Gateway::start(script(plain()), &args, None);
    let send = |key, id, body: &Value| session(&g, key, id, body);
    for case in ["user", "answer", "system", "model", "effort", "tools", "session", "key"] {
        let first = first_body();
        let mut second = next_body(&first, &send(a.expose(), case, &first));
        let mut key = a.expose();
        let mut id = case;
        match case {
            "user" => second["messages"][1] = user("Edited"),
            "answer" => second["messages"][2]["content"] = json!("Changed answer"),
            "system" => second["messages"][0]["content"] = json!("Changed system"),
            "model" => second["model"] = json!("gemini-helium"),
            "effort" => second["reasoning_effort"] = json!("high"),
            "tools" => second["tools"] = json!([weather_tool()]),
            "key" => key = b.expose(),
            "session" => id = "other-session",
            _ => unreachable!(),
        }
        send(key, id, &second);
        assert!(!g.records().iter().any(is_resume), "{case}");
        let reason = match case {
            "user" | "answer" | "system" => "history changed",
            "model" => "model changed",
            "effort" => "settings changed",
            "tools" => "tools changed",
            _ => "",
        };
        if !reason.is_empty() {
            assert!(g.wait_log(&format!("run restart: {reason}")), "{case}: {}", g.log());
        }
        if case == "key" {
            // The other key could not consume a's state either.
            send(a.expose(), id, &second);
            assert_eq!(g.records().iter().filter(|r| is_resume(r)).count(), 1);
        }
    }
    g.assert_no_cli_left();
    drop(g);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn missing_or_externally_changed_conversation_is_neither_resumed_nor_cleaned() {
    for missing in [true, false] {
        let g = Gateway::start(script(plain()), &agy_args(), Some(KEY));
        let first = first_body();
        let second = next_body(&first, &session(&g, KEY, "test", &first));
        let record = g.records().pop().unwrap();
        let db = Path::new(record["db"].as_str().unwrap());
        if missing {
            std::fs::remove_file(db).unwrap()
        } else {
            std::fs::write(db, "operator edit").unwrap()
        }
        session(&g, KEY, "test", &second);
        assert!(g.wait_log("run restart: saved Antigravity conversation cannot resume run="));
        assert!(!g.records().iter().any(is_resume));
        assert!(g.records().iter().any(|r| r["prompt"].as_str().unwrap().contains("Earlier in this conversation")));
        if !missing {
            assert_eq!(std::fs::read_to_string(db).unwrap(), "operator edit");
        }
    }
}

#[test]
fn not_found_before_init_retries_from_full_history_once() {
    let g = Gateway::start(
        script(json!([
            {"when":"Next question","missing":true,"steps":[{"text":"Fresh answer"}]},
            {"when":"Say hello","steps":[{"text":"First answer"}]}
        ])),
        &agy_args(),
        Some(KEY),
    );
    let first = first_body();
    let second = next_body(&first, &session(&g, KEY, "test", &first));
    let reply = session(&g, KEY, "test", &second);
    assert_eq!(reply["choices"][0]["message"]["content"], "Fresh answer");
    let admin = model_gateway::admin::Client::new(&g.dir.join("state")).unwrap();
    let status = admin.call(json!({"cmd":"status"})).unwrap();
    assert_eq!(status["diagnostics"]["restarts"], json!({"saved Antigravity conversation cannot resume":1}));
    let records = g.records();
    assert_eq!(records.len(), 3);
    assert_eq!(records.iter().filter(|r| is_resume(r)).count(), 1);
    assert!(records.iter().any(|r| !is_resume(r) && r["prompt"].as_str().unwrap().contains("First answer")));
}

#[test]
fn expiry_removes_only_verified_gateway_databases() {
    let mut args = agy_args().to_vec();
    args.extend(["--agy-session-idle-timeout", "1"]);
    let g = Gateway::start(script(plain()), &args, Some(KEY));
    let first = first_body();
    session(&g, KEY, "changed", &first);
    let changed = g.records().pop().unwrap();
    let changed = Path::new(changed["db"].as_str().unwrap());
    // Even a valid database carrying our markers is left alone after another writer changes it.
    let mut external: Value = serde_json::from_slice(&std::fs::read(changed).unwrap()).unwrap();
    external["steps"] = json!(999);
    std::fs::write(changed, external.to_string()).unwrap();
    let second = next_body(&first, &session(&g, KEY, "expiry", &first));
    let record = g.records().into_iter().find(|r| Path::new(r["db"].as_str().unwrap()) != changed).unwrap();
    let db = Path::new(record["db"].as_str().unwrap());
    assert!(db.is_file());
    let personal = db.with_file_name("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee.db");
    std::fs::copy(db, &personal).unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while db.exists() {
        assert!(std::time::Instant::now() < until, "owned database never expired");
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    assert!(personal.exists());
    assert_eq!(std::fs::read_to_string(changed).unwrap(), external.to_string());
    session(&g, KEY, "expiry", &second);
    assert!(!g.records().iter().any(is_resume));
}

fn with_lookup() -> Value {
    json!([
        {"when":"Compacted summary","steps":[{"text":"Fresh summary"}]},
        {"when":"sunny","steps":[{"text":"Fresh tool result"}]},
        {"when":"Next question","steps":[{"text":"Next answer"}]},
        {"when":"forecast","steps":[
            {"text":"Checking."},
            {"usage":{"input_tokens":100,"cache_read_tokens":40,"output_tokens":30,"thinking_tokens":20},
             "duplicate":true, "tools":[{"name":"get_weather","input":{"city":"Paris","day":1}}]},
            {"usage":{"input_tokens":320,"cache_read_tokens":260,"output_tokens":80,"thinking_tokens":50},"echo":true}
        ]}
    ])
}

fn lookup_body() -> Value {
    json!({"model":AGY_MODEL, "tools":[weather_tool()], "messages":[user("Long history: forecast")]})
}

fn two_tool_lookup_body() -> Value {
    let mut first = lookup_body();
    let mut other = weather_tool();
    other["function"]["name"] = json!("other_lookup");
    first["tools"].as_array_mut().unwrap().push(other);
    first
}

fn lookup_result(body: &Value, reply: &Value) -> Value {
    let mut body = body.clone();
    let mut assistant = reply["choices"][0]["message"].clone();
    let call = &mut assistant["tool_calls"][0];
    call["function"]["arguments"] = json!("{ \"day\": 1,  \"city\": \"Paris\" }");
    let result = json!({"role":"tool","tool_call_id":call["id"],"content":"sunny"});
    body["messages"].as_array_mut().unwrap().extend([assistant, result]);
    body
}

#[test]
fn effective_effort_matches_across_a_parked_tool_call_and_a_resumed_user_turn() {
    let mut args = agy_args().to_vec();
    args.extend(["--agy-model", "gemini-4-neon-low"]);
    let g = Gateway::start(script(with_lookup()), &args, Some(KEY));
    let send = |body: &Value| {
        let r = request_with(
            g.addr,
            "POST",
            "/v1/chat/completions",
            &format!("Authorization: Bearer {KEY}\r\nmodel-gateway-session: effort\r\n"),
            Some(&body.to_string()),
        );
        assert_eq!(r.status, 200, "{}", r.body);
        assert!(r.head.to_ascii_lowercase().lines().any(|line| line == "x-effort-used: low"), "{}", r.head);
        r.json()
    };
    let mut first = lookup_body();
    first["model"] = json!("gemini-4-neon-low");
    let mut follow = lookup_result(&first, &send(&first));
    follow["reasoning_effort"] = json!("minimal");
    let answer = send(&follow);
    assert_eq!(answer["choices"][0]["message"]["content"], "get_weather=sunny;");
    let mut next = next_body(&follow, &answer);
    next["reasoning_effort"] = json!("low");
    assert_eq!(send(&next)["choices"][0]["message"]["content"], "Next answer");
    let records = g.records();
    assert_eq!(records.len(), 2);
    assert_eq!(records.iter().filter(|r| is_resume(r)).count(), 1);
    for record in &records {
        let args = args_of(record);
        assert!(args.windows(2).any(|w| w == ["--model", "gemini-4-neon-low"]));
        assert!(!args.iter().any(|a| a == "--effort"));
    }
    g.assert_no_cli_left();
}

#[test]
fn compacted_tool_loop_ends_the_waiting_process_and_forwards_only_the_summary() {
    for header in [false, true] {
        let g = Gateway::start(script(with_lookup()), &agy_args(), Some(KEY));
        let send =
            |body: &Value| if header { session(&g, KEY, "summary", body) } else { g.chat(Some(KEY), body).json() };
        let first = lookup_body();
        let mut follow = lookup_result(&first, &send(&first));
        follow["messages"][0] = user("Compacted summary");
        assert_eq!(send(&follow)["choices"][0]["message"]["content"], "Fresh summary");
        let records = g.records();
        assert_eq!(records.len(), 2);
        let fresh = records.iter().find(|r| r["prompt"].as_str().unwrap().contains("Compacted summary")).unwrap();
        assert!(!is_resume(fresh));
        let text = fresh["prompt"].as_str().unwrap();
        assert!(text.contains("sunny") && !text.contains("Long history"));
        g.assert_no_cli_left();
    }
}

#[test]
fn changed_tool_arguments_schema_model_effort_or_system_restart_a_parked_run() {
    let mut args = agy_args().to_vec();
    args.extend(["--agy-model", "gemini-helium", "--max-runs", "1"]);
    let g = Gateway::start(script(with_lookup()), &args, Some(KEY));
    for case in ["arguments", "schema", "model", "effort", "system"] {
        let body = lookup_body();
        let mut follow = lookup_result(&body, &session(&g, KEY, case, &body));
        match case {
            "arguments" => {
                follow["messages"][1]["tool_calls"][0]["function"]["arguments"] = json!(r#"{"city":"Rome","day":1}"#)
            }
            "schema" => follow["tools"][0]["function"]["parameters"]["required"] = json!(["city", "day"]),
            "model" => follow["model"] = json!("gemini-helium"),
            "effort" => follow["reasoning_effort"] = json!("high"),
            "system" => {
                follow["messages"].as_array_mut().unwrap().push(json!({"role":"system","content":"New rules."}))
            }
            _ => unreachable!(),
        }
        let answer = session(&g, KEY, case, &follow);
        assert_eq!(answer["choices"][0]["message"]["content"], "Fresh tool result", "{case}");
    }
    assert_eq!(g.records().len(), 10);
    assert!(!g.records().iter().any(is_resume));
    g.assert_no_cli_left();
}

#[test]
fn reformatted_tool_loop_stays_live_and_usage_is_split_even_across_user_turns() {
    let g = Gateway::start(script(with_lookup()), &agy_args(), Some(KEY));
    let send = |body: &Value| session(&g, KEY, "weather", body);
    let first = two_tool_lookup_body();
    let call = send(&first);
    assert_eq!(call["usage"]["prompt_tokens"], 140);
    assert_eq!(call["usage"]["completion_tokens"], 30);
    assert_eq!(call["usage"]["prompt_tokens_details"]["cached_tokens"], 40);
    let mut follow = lookup_result(&first, &call);
    follow["tools"].as_array_mut().unwrap().reverse();
    follow["messages"][0]["content"] =
        json!([{"type":"text","text":"Long history: "},{"type":"text","text":"forecast"}]);
    let answer = send(&follow);
    assert_eq!(answer["choices"][0]["message"]["content"], "get_weather=sunny;");
    assert_eq!(g.records().len(), 1);
    assert_eq!(answer["usage"]["prompt_tokens"], 580);
    assert_eq!(answer["usage"]["completion_tokens"], 80);
    assert_eq!(answer["usage"]["completion_tokens_details"]["reasoning_tokens"], 50);
    let next = next_body(&follow, &answer);
    let reply = send(&next);
    assert_eq!(reply["usage"]["prompt_tokens"], 720);
    assert_eq!(reply["usage"]["completion_tokens"], 110);
    assert_eq!(reply["usage"]["prompt_tokens_details"]["cached_tokens"], 300);
    assert_eq!(g.records().iter().filter(|r| is_resume(r)).count(), 1);
    g.assert_no_cli_left();
    let admin = model_gateway::admin::Client::new(&g.dir.join("state")).unwrap();
    let reported = admin.call(json!({"cmd":"usage","days":1})).unwrap();
    let total = &reported["usage"]["total"];
    assert_eq!(total["requests"], 3);
    assert_eq!(total["input"], 840);
    assert_eq!(total["cache_read"], 600);
    assert_eq!(total["output"], 220);
}

/// A request that ends with the results of a run that is gone starts a conversation of its own
/// beside the one kept for the session. The newer one must be the one that goes on.
#[test]
fn a_newer_conversation_of_a_session_replaces_the_kept_one() {
    let g = Gateway::start(script(with_lookup()), &agy_args(), Some(KEY));
    session(&g, KEY, "one", &json!({"model":AGY_MODEL,"messages":[user("Compacted summary")]}));
    let old = g.records().pop().unwrap();
    let call = json!({"id":"call_of_a_run_that_is_gone","type":"function",
        "function":{"name":"get_weather","arguments":"{}"}});
    let body = json!({"model":AGY_MODEL,"messages":[user("Weather?"),
        {"role":"assistant","content":null,"tool_calls":[call]},
        {"role":"tool","tool_call_id":"call_of_a_run_that_is_gone","content":"sunny"}]});
    let answer = session(&g, KEY, "one", &body);
    assert_eq!(answer["choices"][0]["message"]["content"], "Fresh tool result");
    let new = g.records().into_iter().find(|r| r["conversation"] != old["conversation"]).unwrap();
    session(&g, KEY, "one", &next_body(&body, &answer));
    let records = g.records();
    let resumed = records.iter().find(|r| is_resume(r)).expect("the newer conversation goes on");
    assert_eq!(resumed["conversation"], new["conversation"]);
    // The older one is cleaned up like any other the gateway gives up.
    assert_superseded_db_removed(&old);
}

fn assert_superseded_db_removed(old: &Value) {
    let db = Path::new(old["db"].as_str().unwrap());
    let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while db.exists() {
        assert!(std::time::Instant::now() < until, "the older conversation was left behind");
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
}

#[test]
fn a_request_over_the_input_limit_does_not_end_a_waiting_run() {
    let mut args = agy_args().to_vec();
    args.extend(["--max-runs", "1"]);
    let long = "x".repeat(AGY_BYTES + 1);
    // From another session, as a new turn of the waiting run's own, and with its results but
    // another history.
    let mut ended = vec![];
    for case in ["other", "turn", "history"] {
        let g = Gateway::start(script(with_lookup()), &args, Some(KEY));
        let first = lookup_body();
        let follow = lookup_result(&first, &session(&g, KEY, "one", &first));
        let (id, body) = match case {
            "other" => ("two", json!({"model":AGY_MODEL,"messages":[user(&long)]})),
            "turn" => ("one", json!({"model":AGY_MODEL,"messages":[user(&long)]})),
            _ => {
                let mut edited = follow.clone();
                edited["messages"][0] = user(&long);
                ("one", edited)
            }
        };
        let refused = request_with(
            g.addr,
            "POST",
            "/v1/chat/completions",
            &format!("Authorization: Bearer {KEY}\r\nmodel-gateway-session: {id}\r\n"),
            Some(&body.to_string()),
        );
        assert_eq!(refused.status, 400, "{case}: {}", refused.body);
        assert_eq!(refused.json()["error"]["code"], "context_length_exceeded");
        if case == "history" {
            assert!(refused.body.contains("cannot start again"), "{}", refused.body);
        }
        let answer = session(&g, KEY, "one", &follow);
        if answer["choices"][0]["message"]["content"] != "get_weather=sunny;" || g.records().len() != 1 {
            ended.push(case);
        }
    }
    assert!(ended.is_empty(), "{ended:?}");
}

fn second_lookup() -> Value {
    json!([{"when":"forecast","steps":[
        {"tools":[{"name":"get_weather","input":{"city":"Paris","day":1}}]},
        {"tools":[{"name":"get_weather","input":{"city":"Paris","day":2}}]},
        {"echo":true}
    ]},{"when":"newcomer","steps":[{"text":"New answer"}]}])
}

fn long_wait(g: &Gateway, key: Option<&str>) -> Value {
    let first = lookup_body();
    let mut follow = lookup_result(&first, &g.chat(key, &first).json());
    follow["messages"][2]["content"] = json!("x".repeat(AGY_BYTES));
    let next = g.chat(key, &follow);
    assert_eq!(next.status, 200, "{}", next.body);
    let next_call = &next.json()["choices"][0]["message"];
    let id = next_call["tool_calls"][0]["id"].as_str().expect("second tool call");
    follow["messages"]
        .as_array_mut()
        .unwrap()
        .extend([next_call.clone(), json!({"role":"tool","tool_call_id":id,"content":"sunny"})]);
    follow
}

#[test]
fn agy_long_wait_is_protected_at_gateway_and_key_limits() {
    use model_gateway::keys::{KeyFile, KeyOptions};
    let mut results = Vec::new();
    for named in [false, true] {
        let dir = unique_dir();
        let path = dir.join("keys.json");
        let mut keys = KeyFile::default();
        let (key, _) = keys.generate("test", KeyOptions { max_runs: Some(1), ..Default::default() }).unwrap();
        keys.save(&path).unwrap();
        let mut args = vec!["--max-runs", if named { "2" } else { "1" }];
        if named {
            args.extend(["--keys", path.to_str().unwrap()]);
        }
        let g = agy_gateway(second_lookup(), &args);
        let key = named.then(|| key.expose());
        let follow = long_wait(&g, key);
        let newcomer = g.chat(key, &json!({"model":AGY_MODEL,"messages":[user("newcomer")]}));
        let continued = g.chat(key, &follow);
        results.push((newcomer.status, newcomer.header("retry-after").map(str::to_owned), continued.status));
        drop(g);
        std::fs::remove_dir_all(dir).unwrap();
    }
    assert_eq!(results, vec![(429, Some("1".into()), 200); 2]);
}

/// A history over the input limit that goes on only in the conversation kept for its session.
fn over_long_history(g: &Gateway) -> Value {
    let first =
        json!({"model":AGY_MODEL,"messages":[user(&format!("Compacted summary{}", "x".repeat(AGY_BYTES - 30)))]});
    next_body(&first, &session(g, KEY, "one", &first))
}

fn send_as_one(g: &Gateway, body: &Value) -> Resp {
    let headers = format!("Authorization: Bearer {KEY}\r\nmodel-gateway-session: one\r\n");
    request_with(g.addr, "POST", "/v1/chat/completions", &headers, Some(&body.to_string()))
}

#[test]
fn an_over_long_history_ends_a_waiting_run_only_for_a_usable_conversation() {
    let mut args = agy_args().to_vec();
    args.extend(["--max-runs", "1"]);
    let mut ended = vec![];
    for case in ["gone", "changed", "usable"] {
        let g = Gateway::start(script(with_lookup()), &args, Some(KEY));
        let next = over_long_history(&g);
        let record = g.records().pop().unwrap();
        let db = Path::new(record["db"].as_str().unwrap());
        let waiting = lookup_body();
        let follow = lookup_result(&waiting, &session(&g, KEY, "two", &waiting));
        match case {
            "gone" => std::fs::remove_file(db).unwrap(),
            "changed" => std::fs::write(db, "operator edit").unwrap(),
            _ => {}
        }
        let reply = send_as_one(&g, &next);
        if case == "usable" {
            assert_eq!(reply.json()["choices"][0]["message"]["content"], "Next answer", "{}", reply.body);
            assert!(g.records().iter().any(is_resume));
            continue;
        }
        assert_eq!(reply.status, 400, "{case}: {}", reply.body);
        assert_eq!(reply.json()["error"]["code"], "context_length_exceeded");
        let answer = session(&g, KEY, "two", &follow);
        if answer["choices"][0]["message"]["content"] != "get_weather=sunny;" || g.records().len() != 2 {
            ended.push(case);
        }
    }
    assert!(ended.is_empty(), "{ended:?}");
}

/// A request that finds no free slot leaves the conversation it would have gone on in.
#[test]
fn a_busy_gateway_gives_the_kept_conversation_back() {
    let mut args = agy_args().to_vec();
    args.extend(["--max-runs", "1"]);
    let mut scenarios = with_lookup();
    scenarios
        .as_array_mut()
        .unwrap()
        .push(json!({"when":"Work a while","steps":[{"wait_for_release":true},{"text":"Done."}]}));
    let g = Gateway::start(script(scenarios), &args, Some(KEY));
    let next = over_long_history(&g);
    std::thread::scope(|scope| {
        let busy = scope.spawn(|| g.chat(Some(KEY), &json!({"model":"haiku","messages":[user("Work a while")]})));
        g.wait_records(2);
        let refused = send_as_one(&g, &next);
        std::fs::write(g.dir.join("release"), "ok").unwrap();
        assert_eq!(refused.status, 429, "{}", refused.body);
        assert_eq!(busy.join().unwrap().status, 200);
    });
    g.assert_no_cli_left();
    let reply = send_as_one(&g, &next);
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.json()["choices"][0]["message"]["content"], "Next answer");
    assert!(g.records().iter().any(is_resume));
}
