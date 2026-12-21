//! The real gateway with fake-agy standing in for Google's Antigravity CLI (`agy`):
//! model routing, argument building, effort/suffix conflict handling, streaming and non-streaming
//! answers, errors, MCP tool routing, image refusal, and safety lockdown.

mod support;

use std::path::Path;

use serde_json::{json, Value};
use support::*;

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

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
fn agy_errors_and_exits_and_image_refusal() {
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

    // Image input refused with 400 before starting agy.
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
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(r.json()["error"]["code"], "unsupported_content");
    assert_eq!(gateway.wait_records(2).len(), 2, "image request did not start agy");
    gateway.assert_no_cli_left();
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

    let records = gateway.wait_records(1);
    assert_eq!(records.len(), 1, "one parked agy process handled both turns");
    let r = &records[0];
    assert_eq!(r["settings"]["toolPermission"], "request-review");
    assert_eq!(r["settings"]["permissions"]["allow"], json!(["mcp(app/*)"]));
    assert_eq!(r["mcp_config"]["mcpServers"]["app"]["tools"]["get_weather"]["eager"], true);
    assert_eq!(r["tools"], json!(["get_weather"]));
    assert_eq!(r["handshake"], json!([200, 200, 202]));
    assert_eq!(r["calls"][0]["name"], "get_weather");
    assert_eq!(r["calls"][0]["text"], "Sunny 22C");
    gateway.assert_no_cli_left();
}
