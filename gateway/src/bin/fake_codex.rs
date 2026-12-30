//! fake-codex: a stand-in for OpenAI's Codex CLI, for model-gateway's integration tests only.
//!
//! It behaves like `codex exec - --json` as seen on codex-cli 0.170.0: it reads the prompt from
//! standard input, writes one JSON object per line (`thread.started`, `turn.started`, whole
//! `agent_message` items, `mcp_tool_call` items, `turn.completed` with the turn's usage), and
//! when it is given an MCP server (`-c mcp_servers.app.url=...`) it talks JSON-RPC to it the
//! way Codex does: `initialize`, `notifications/initialized`, `tools/list`, then `tools/call`
//! with `_meta.callId`, the bearer token read from the variable named in
//! `bearer_token_env_var`. A tool call is in its output only as an item that shares no id with
//! the MCP request.
//!
//! As `codex app-server` it is the same model behind JSON-RPC, as seen on codex-cli 0.179.0:
//! `initialize`, `thread/start` or `thread/resume`, `turn/start` with the prompt, then the turn's
//! notifications, and it stays until its standard input ends. `turn/steer` is answered at once,
//! and the model gets its message after the results of the tools step that is going on: `words`
//! in the record, with the number of results before it. `{"words": true}` is a step that writes
//! what the user said that way; `"no_steer": true` in a scenario refuses it, `"no_ack": true` never
//! answers it.
//!
//! What it does is scripted, as fake-claude is. The test harness points `XDG_DATA_HOME` at
//! `script.json` and the test records so a private `CODEX_HOME` can be used for Images runs:
//!
//! ```json
//! {"scenarios": [{"when": "text in the prompt", "steps": [
//!     {"text": "Hello"},         // one whole message
//!     {"tools": [{"name": "search_mail", "input": {"query": "x"}}]},
//!                                // one call after the other, each when the one before is answered
//!     {"tools": [...], "together": true},   // all at once, as a model does from one script
//!     {"tools": [...], "no_call_id": true}, // without `_meta.callId`
//!     {"tools": [{"name": "t", "arguments": [1, 2]}]},  // arguments that are no object
//!     {"echo": true},            // writes "name=result;" for each result of the last tools step
//!                                // ("name!=result;" when the gateway marked it an error)
//!     {"image": "png"},          // a generated image: a file in the thread's folder under
//!                                // $CODEX_HOME/generated_images ("png", "jpeg", or "text" for
//!                                // a file that is no image, or "fixture" to copy generated-fixture.png
//!                                // from XDG_DATA_HOME); {"image": "png", "bytes": n} pads it
//!     {"notice": "words"},       // an item of type error, which is no failure
//!     {"dropped": "words"},      // a top-level error line, which is none either
//!     {"sleep_ms": 100}, {"hang_ms": 30000},
//!     {"item": {...}},           // an item.completed with the supplied item
//!     {"rollout": [rows]},       // rollout JSONL records (after_turn writes them after stdout turn.completed)
//!     {"slow_exit": true},       // after turn.completed it writes a file turn-over and stays
//!     {"error": "message"},      // turn.failed (also accepts an error object), then exit code 1
//!     {"exit": 3}
//! ]}]}
//! ```
//!
//! Each run writes what it saw (arguments, environment names, prompt, system prompt file, the
//! model catalog file, the image files it was given, the MCP secret, the results) to
//! `$XDG_DATA_HOME/run-codex-*.json` for the tests to check.
//!
//! `debug models` prints a model catalog as codex-cli 0.173.0 does: `$CODEX_HOME/catalog.json`
//! as it is when there is one, else a catalog whose models have a `multi_agent_version` and an
//! `apply_patch_tool_type`. With `$CODEX_HOME/catalog-exit` it exits with the code written there
//! instead, and while there is a `$CODEX_HOME/catalog-hold` it waits. Each time it adds a line
//! to `$CODEX_HOME/catalogs.log`.
//!
//! While there is a `no-exec-yield` beside `script.json` it is a Codex that does not know
//! `features.code_mode.default_exec_yield_time_ms`: given it, it ends at once with exit code 1,
//! for a catalog as for a run, and adds a line to `refused.log`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

/// A 1x1 PNG and the head of a JPEG: what the generated "images" begin with.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49,
    0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0xc9, 0xfe, 0x92, 0xef,
    0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];
const JPEG: &[u8] = &[0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00];

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(home) = std::env::var_os("CODEX_HOME").map(PathBuf::from) else {
        return ExitCode::from(3);
    };
    if args.len() >= 2 && args[..2] == ["debug", "models"] {
        return if refuses_yield(&home, &args) { ExitCode::from(1) } else { catalog(&home) };
    }
    let fixtures = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.join("script.json").is_file())
        .unwrap_or_else(|| home.clone());
    if refuses_yield(&fixtures, &args) {
        return ExitCode::from(1);
    }
    let script: Value = std::fs::read_to_string(fixtures.join("script.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    let scenarios = script["scenarios"].as_array().map_or(&[][..], Vec::as_slice);
    // `exec -`: the prompt is standard input.
    let app = args.first().is_some_and(|a| a == "app-server").then(|| App::open(scenarios));
    let mut resume = arg_after(&args, "resume").cloned();
    if let Some(app) = &app {
        resume.clone_from(&app.resume);
    } else if args.first().map(String::as_str) != Some("exec")
        || (args.get(1).map(String::as_str) != Some("-") && resume.is_none())
    {
        return ExitCode::from(7);
    }
    let mut prompt = app.as_ref().map(|app| app.prompt.clone()).unwrap_or_default();
    if app.is_none() && std::io::stdin().read_to_string(&mut prompt).is_err() {
        return ExitCode::from(4);
    }
    let scenario =
        scenario_for(scenarios, &prompt).cloned().unwrap_or(json!({"steps": [{"text": "no scenario matched"}]}));

    let mut env: Vec<String> = std::env::vars_os().filter_map(|(k, _)| k.into_string().ok()).collect();
    env.sort();
    let cwd = std::env::current_dir().ok();
    let work = match &app {
        Some(app) => app.start["cwd"].as_str().map(PathBuf::from),
        None => arg_after(&args, "-C").map(PathBuf::from),
    };
    let work_entries = work.as_ref().and_then(|c| std::fs::read_dir(c).ok()).map(|d| d.count()).unwrap_or(999);
    // Each `-i <file>` (or `localImage`): how long the file is and how it begins.
    let files: Vec<&String> = match &app {
        Some(app) => app.images.iter().collect(),
        None => args.windows(2).filter(|w| w[0] == "-i").map(|w| &w[1]).collect(),
    };
    let images: Vec<Value> = files
        .into_iter()
        .map(|path| {
            let bytes = std::fs::read(path).unwrap_or_default();
            let head: String = bytes.iter().take(8).map(|b| format!("{b:02x}")).collect();
            json!({"path": path, "bytes": bytes.len(), "head": head})
        })
        .collect();
    let thread = resume.clone().unwrap_or_else(new_thread);
    let mut record = json!({
        "record_id": *RECORD_ID,
        "pid": std::process::id(),
        "cli": "codex",
        "args": args,
        "env": env,
        "prompt": prompt,
        "system": config(&args, "model_instructions_file").and_then(|p| std::fs::read_to_string(p).ok()),
        "catalog": config(&args, "model_catalog_json")
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|text| serde_json::from_str::<Value>(&text).ok()),
        "images": images,
        "app_server": app.is_some(),
        "resumed": resume.is_some(),
        "model": match &app {
            Some(app) => app.start["model"].clone(),
            None => json!(arg_after(&args, "-m")),
        },
        "sandbox": app.as_ref().map(|app| json!([app.start["sandbox"], app.start["approvalPolicy"]])),
        "cwd_is_work": cwd.is_some() && cwd == work,
        "work_entries": work_entries,
        "thread": thread,
        "codex_home": home,
        "calls": [],
    });

    let mcp = config(&args, "mcp_servers.app.url").map(|url| {
        let variable = config(&args, "mcp_servers.app.bearer_token_env_var").unwrap_or_default();
        let secret = std::env::var(&variable).unwrap_or_default();
        (url, variable, secret)
    });
    if let Some((url, variable, secret)) = &mcp {
        let auth = format!("Bearer {secret}");
        record["mcp_url"] = json!(url);
        record["mcp_secret_variable"] = json!(variable);
        record["mcp_secret"] = json!(secret);
        record["tool_timeout_sec"] = json!(config_raw(&args, "mcp_servers.app.tool_timeout_sec"));
        record["exec_yield_ms"] = json!(config_raw(&args, EXEC_YIELD));
        record["handshake"] = json!(handshake(url, &auth));
        let listed = rpc(url, &auth, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
        let names: Vec<Value> = listed.1["result"]["tools"]
            .as_array()
            .map(|t| t.iter().map(|t| t["name"].clone()).collect())
            .unwrap_or_default();
        record["tools"] = json!(names);
    }
    save(&fixtures, &record);

    let steered: Mutex<Vec<Value>> = Mutex::default();
    let steered = std::sync::Arc::new(steered);
    let over = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let input = app.as_ref().map(|_| read_steers(steered.clone(), over.clone(), scenario.clone()));
    let line = |v: Value| match &app {
        Some(_) => app_form(&thread, &v).into_iter().for_each(say),
        None => say(v),
    };
    // The app-server says that a turn failed and stays; `exec` leaves.
    let leave = |input: Option<std::thread::JoinHandle<()>>, code: u8| {
        over.store(true, std::sync::atomic::Ordering::SeqCst);
        match input {
            Some(input) => {
                let _ = input.join();
                ExitCode::SUCCESS
            }
            None => ExitCode::from(code),
        }
    };
    line(json!({"type": "thread.started", "thread_id": thread}));
    line(json!({"type": "turn.started"}));
    let mut late_rollout = None;
    let mut item = 0u64;
    let mut message = |text: &str| {
        line(json!({"type": "item.completed", "item": {"id": format!("item_{item}"), "type": "agent_message",
            "text": text}}));
        item += 1;
    };
    let mut last_results: Vec<(String, String)> = Vec::new();
    let mut next_id = 2u64;
    let mut generated = 0u32;
    let steps = scenario["steps"].as_array().cloned().unwrap_or_default();
    for step in steps {
        if let Some(text) = step["text"].as_str() {
            message(text);
        } else if step["echo"].as_bool() == Some(true) {
            let text: String = last_results.iter().map(|(n, r)| format!("{n}={r};")).collect();
            message(&text);
        } else if step["words"] == true {
            let said: String = record["words"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|w| format!("heard {};", w["text"].as_str().unwrap_or_default()))
                .collect();
            message(&said);
        } else if let Some(calls) = step["tools"].as_array() {
            let Some((url, _, secret)) = &mcp else { return ExitCode::from(5) };
            let auth = format!("Bearer {secret}");
            let pid = std::process::id();
            let requests: Vec<(String, String, Value)> = calls
                .iter()
                .map(|call| {
                    let name = call["name"].as_str().unwrap_or("").to_string();
                    // `arguments` gives them as they are, whatever they are; `input` is an object.
                    let arguments = if call.get("arguments").is_some() { &call["arguments"] } else { &call["input"] };
                    let call_id = format!("exec-fake{pid}x{next_id}");
                    let mut meta = json!({"threadId": thread, "progressToken": next_id,
                        "x-codex-turn-metadata": {"turn_id": "t"}});
                    if step["no_call_id"].as_bool() != Some(true) {
                        meta["callId"] = json!(call_id);
                    }
                    let request = json!({"jsonrpc": "2.0", "id": next_id, "method": "tools/call",
                        "params": {"_meta": meta, "name": name, "arguments": arguments}});
                    next_id += 1;
                    (name, call_id, request)
                })
                .collect();
            let one = |(name, call_id, request): &(String, String, Value)| {
                // The stream's own item for the call: an id of the stream's, not the request's.
                let shown = json!({"id": format!("item_c{}", request["id"]), "type": "mcp_tool_call", "server": "app",
                    "tool": name, "arguments": request["params"]["arguments"], "result": null, "error": null});
                let mut started = shown.clone();
                started["status"] = json!("in_progress");
                line(json!({"type": "item.started", "item": started}));
                let (status, reply) = rpc(url, &auth, request.clone());
                let text = reply["result"]["content"][0]["text"].as_str().unwrap_or("").to_string();
                let is_error = reply["result"]["isError"].as_bool().unwrap_or(false);
                let kinds: Vec<Value> = reply["result"]["content"]
                    .as_array()
                    .map(|c| c.iter().map(|b| b["type"].clone()).collect())
                    .unwrap_or_default();
                let mut done = shown;
                done["status"] = json!(if is_error { "failed" } else { "completed" });
                done["result"] = reply["result"].clone();
                line(json!({"type": "item.completed", "item": done}));
                json!({"name": name, "id": call_id, "status": status, "text": text, "is_error": is_error,
                    "content_types": kinds})
            };
            let answers: Vec<Value> = if step["together"].as_bool() == Some(true) {
                std::thread::scope(|scope| {
                    let running: Vec<_> = requests.iter().map(|r| scope.spawn(|| one(r))).collect();
                    running.into_iter().map(|t| t.join().unwrap_or(Value::Null)).collect()
                })
            } else {
                requests.iter().map(one).collect()
            };
            last_results.clear();
            for answer in answers {
                let name = answer["name"].as_str().unwrap_or("").to_string();
                let text = answer["text"].as_str().unwrap_or("").to_string();
                // An error result echoes as `name!=text;`.
                last_results.push((if answer["is_error"] == true { format!("{name}!") } else { name }, text));
                if let Some(list) = record["calls"].as_array_mut() {
                    list.push(answer);
                }
            }
            let after = record["calls"].as_array().map_or(0, Vec::len);
            for input in std::mem::take(&mut *steered.lock().unwrap()) {
                let parts = || input.as_array().into_iter().flatten();
                let text: String = parts().filter_map(|p| p["text"].as_str()).collect();
                let kinds: Vec<&Value> = parts().map(|p| &p["type"]).collect();
                let words = json!({"text": text, "after": after, "content_types": kinds});
                match record["words"].as_array_mut() {
                    Some(list) => list.push(words),
                    None => record["words"] = json!([words]),
                }
            }
            save(&fixtures, &record);
        } else if let Some(kind) = step["image"].as_str() {
            // Where Codex puts what its model generates: a folder of the thread, nothing in
            // the output.
            let dir = home.join("generated_images").join(&thread);
            let _ = std::fs::create_dir_all(&dir);
            let mut bytes = match kind {
                "jpeg" => JPEG.to_vec(),
                "text" => b"this is no image".to_vec(),
                "fixture" => std::fs::read(fixtures.join("generated-fixture.png")).unwrap_or_default(),
                _ => PNG.to_vec(),
            };
            if let Some(n) = step["bytes"].as_u64() {
                bytes.resize(n as usize, 0);
            }
            generated += 1;
            let _ = std::fs::write(dir.join(format!("exec-{generated:02}.{kind}")), bytes);
            record["generated_dir"] = json!(dir.to_string_lossy());
            save(&fixtures, &record);
        } else if let Some(rows) = step["rollout"].as_array() {
            if !args.iter().any(|arg| arg == "--ephemeral") {
                if step["after_turn"].as_bool() == Some(true) {
                    late_rollout = Some(rows.clone());
                } else {
                    record["rollout"] = json!(write_rollout(&home, &thread, rows));
                    save(&fixtures, &record);
                }
            }
        } else if let Some(words) = step["notice"].as_str() {
            line(json!({"type": "item.completed", "item": {"id": "item_n", "type": "error", "message": words}}));
        } else if step["item"].is_object() {
            line(json!({"type": "item.completed", "item": step["item"]}));
        } else if let Some(words) = step["dropped"].as_str() {
            line(json!({"type": "error", "message": words}));
        } else if step["wait_for_release"] == true {
            let since = std::time::Instant::now();
            while !fixtures.join("release").exists() {
                if since.elapsed() >= Duration::from_secs(20) {
                    return ExitCode::FAILURE;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        } else if let Some(ms) = step["sleep_ms"].as_u64().or(step["hang_ms"].as_u64()) {
            std::thread::sleep(Duration::from_millis(ms));
        } else if let Some(words) = step["error"].as_str() {
            line(json!({"type": "error", "message": words}));
            line(json!({"type": "turn.failed", "error": {"message": words}}));
            return leave(input, 1);
        } else if step["error"].is_object() {
            line(json!({"type": "turn.failed", "error": step["error"]}));
            return leave(input, 1);
        } else if let Some(code) = step["exit"].as_u64() {
            return ExitCode::from(u8::try_from(code).unwrap_or(1));
        }
    }
    // The whole turn's usage, the cached tokens counted inside the input as Codex does.
    // The totals are the thread's, over all its turns.
    let count = home.join(format!("fake-turns-{thread}"));
    let before = std::fs::read_to_string(&count).ok().and_then(|n| n.parse().ok());
    let turns: u64 = 1 + before.unwrap_or(u64::from(resume.is_some()));
    let _ = std::fs::write(&count, turns.to_string());
    if args.iter().any(|a| a == "model_auto_compact_token_limit=10000000") {
        write_rollout(&home, &thread, &[json!({"type":"event_msg","payload":{"type":"task_complete"}})]);
    }
    line(json!({"type": "turn.completed", "usage": {"input_tokens": 3420*turns, "cached_input_tokens": 3400*turns,
        "cache_write_input_tokens": 0, "output_tokens": 9*turns, "reasoning_output_tokens": 4*turns}}));
    if let Some(rows) = late_rollout {
        std::thread::sleep(Duration::from_millis(100));
        record["rollout"] = json!(write_rollout(&home, &thread, &rows));
        save(&fixtures, &record);
    }
    if scenario["steps"].as_array().is_some_and(|steps| steps.iter().any(|s| s["slow_exit"] == true)) {
        std::fs::write(fixtures.join("turn-over"), "").unwrap();
        std::thread::sleep(Duration::from_secs(20));
    }
    leave(input, 0)
}

const TURN: &str = "0fa4e000-turn";

fn new_thread() -> String {
    format!("0fa4e000-{:08x}", std::process::id())
}

fn say(v: Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

fn scenario_for<'a>(scenarios: &'a [Value], prompt: &str) -> Option<&'a Value> {
    scenarios.iter().find(|s| s["when"].as_str().is_some_and(|w| prompt.contains(w)))
}

/// What `codex app-server` was asked for before its turn began.
struct App {
    start: Value,
    resume: Option<String>,
    prompt: String,
    images: Vec<String>,
}

impl App {
    /// The requests up to `turn/start`, answered in turn.
    fn open(scenarios: &[Value]) -> App {
        let mut app = App { start: Value::Null, resume: None, prompt: String::new(), images: Vec::new() };
        let mut text = String::new();
        while std::io::stdin().read_line(&mut text).is_ok_and(|n| n > 0) {
            let Ok(v) = serde_json::from_str::<Value>(&text) else { std::process::exit(6) };
            text.clear();
            let (id, params) = (&v["id"], &v["params"]);
            match v["method"].as_str() {
                Some("initialize") => say(json!({"id": id, "result": {"userAgent": "fake"}})),
                Some("initialized") => {}
                Some(method @ ("thread/start" | "thread/resume")) => {
                    app.start = params.clone();
                    app.resume = params["threadId"].as_str().filter(|_| method == "thread/resume").map(str::to_owned);
                    let thread = app.resume.clone().unwrap_or_else(new_thread);
                    say(json!({"id": id, "result": {"thread": {"id": thread}}}));
                }
                Some("turn/start") => {
                    for part in params["input"].as_array().into_iter().flatten() {
                        app.prompt.push_str(part["text"].as_str().unwrap_or_default());
                        app.images.extend(part["path"].as_str().map(str::to_owned));
                    }
                    if let Some(error) = scenario_for(scenarios, &app.prompt).and_then(|s| s.get("turn_start_error")) {
                        say(json!({"id": id, "error": error}));
                        continue;
                    }
                    say(json!({"id": id, "result": {"turn": {"id": TURN}}}));
                    return app;
                }
                _ => std::process::exit(6),
            }
        }
        std::process::exit(0)
    }
}

/// Takes `turn/steer` while the turn goes on, until the input ends.
fn read_steers(
    steered: std::sync::Arc<Mutex<Vec<Value>>>,
    over: std::sync::Arc<std::sync::atomic::AtomicBool>,
    scenario: Value,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        for text in std::io::stdin().lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&text) else { std::process::exit(6) };
            if scenario["no_ack"] == true {
                continue;
            }
            let refuse = scenario["no_steer"] == true;
            let over = over.load(std::sync::atomic::Ordering::SeqCst);
            if v["method"] == "turn/steer" && v["params"]["expectedTurnId"] == TURN && !over && !refuse {
                steered.lock().unwrap().push(v["params"]["input"].clone());
                say(json!({"id": v["id"], "result": {"turnId": TURN}}));
            } else {
                say(json!({"id": v["id"], "error": {"code": -32600, "message": "no active turn to steer"}}));
            }
        }
    })
}

/// A line of `codex exec --json` as the notifications the app-server sends for the same.
fn app_form(thread: &str, v: &Value) -> Vec<Value> {
    let tell = |method: &str, more: Value| {
        let mut params = json!({"threadId": thread, "turnId": TURN});
        params.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        json!({"method": method, "params": params})
    };
    let item = &v["item"];
    match (v["type"].as_str().unwrap_or_default(), item["type"].as_str().unwrap_or_default()) {
        ("turn.started", _) => vec![tell("turn/started", json!({"turn": {"id": TURN, "status": "inProgress"}}))],
        ("item.completed", "agent_message") => {
            let text = item["text"].as_str().unwrap_or_default();
            let half = text.floor_char_boundary(text.len() / 2);
            vec![
                tell("item/agentMessage/delta", json!({"itemId": item["id"], "delta": &text[..half]})),
                tell("item/agentMessage/delta", json!({"itemId": item["id"], "delta": &text[half..]})),
                tell("item/completed", json!({"item": {"type": "agentMessage", "id": item["id"], "text": text}})),
            ]
        }
        ("item.completed", "reasoning") => {
            vec![tell(
                "item/completed",
                json!({"item":{"type":"reasoning","id":item["id"],
                "summary":[item["text"]],"content":item["content"]}}),
            )]
        }
        ("item.started" | "item.completed", "mcp_tool_call") => {
            let method = if v["type"] == "item.started" { "item/started" } else { "item/completed" };
            let shown =
                json!({"type": "mcpToolCall", "id": item["id"], "tool": item["tool"], "result": item["result"]});
            vec![tell(method, json!({"item": shown}))]
        }
        ("error", _) => vec![tell("error", json!({"error": {"message": v["message"]}, "willRetry": true}))],
        ("turn.completed", _) => {
            let used = &v["usage"];
            let total = json!({"inputTokens": used["input_tokens"], "cachedInputTokens": used["cached_input_tokens"],
                "cacheWriteInputTokens": used["cache_write_input_tokens"], "outputTokens": used["output_tokens"],
                "reasoningOutputTokens": used["reasoning_output_tokens"]});
            vec![
                tell("thread/tokenUsage/updated", json!({"tokenUsage": {"total": total}})),
                tell("turn/completed", json!({"turn": {"id": TURN, "status": "completed", "error": null}})),
            ]
        }
        ("turn.failed", _) => {
            let info = match v["error"]["code"].as_str() {
                Some("context_length_exceeded") => json!("contextWindowExceeded"),
                Some("usage_limit_reached" | "insufficient_quota") => json!("usageLimitExceeded"),
                _ => Value::Null,
            };
            let error =
                json!({"message": v["error"]["message"], "codexErrorInfo": info, "resets_at":v["error"]["resets_at"]});
            vec![tell("turn/completed", json!({"turn": {"id": TURN, "status": "failed", "error": error}}))]
        }
        _ => Vec::new(),
    }
}

fn write_rollout(home: &Path, thread: &str, records: &[Value]) -> PathBuf {
    let directory = home.join("sessions/2026/12/05");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join(format!("rollout-2026-12-05T13-37-00-{thread}.jsonl"));
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&path).unwrap();
    for record in records {
        let mut record = record.clone();
        if record["type"] == "token_usage_record" && record["payload"]["thread_id"] == "$thread" {
            record["payload"]["thread_id"] = json!(thread);
        }
        writeln!(file, "{record}").unwrap();
    }
    path
}

const EXEC_YIELD: &str = "features.code_mode.default_exec_yield_time_ms";

/// A Codex that does not know the setting ends at once when it is given it, whatever it was
/// asked to do: "unknown configuration field" (seen with codex-cli 0.179.0 and a made-up
/// setting). Each time it adds a line to `refused.log`.
fn refuses_yield(dir: &Path, args: &[String]) -> bool {
    let refuses = dir.join("no-exec-yield").exists() && config_raw(args, EXEC_YIELD).is_some();
    if refuses {
        let mut log = std::fs::read_to_string(dir.join("refused.log")).unwrap_or_default();
        log.push_str(&format!("{}\n", args[0]));
        let _ = std::fs::write(dir.join("refused.log"), log);
    }
    refuses
}

/// `codex debug models`.
fn catalog(home: &Path) -> ExitCode {
    let mut log = std::fs::read_to_string(home.join("catalogs.log")).unwrap_or_default();
    log.push_str("debug models\n");
    let _ = std::fs::write(home.join("catalogs.log"), log);
    let since = std::time::Instant::now();
    while home.join("catalog-hold").exists() && since.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(10));
    }
    if let Ok(code) = std::fs::read_to_string(home.join("catalog-exit")) {
        return ExitCode::from(code.trim().parse::<u8>().unwrap_or(1));
    }
    let text = std::fs::read_to_string(home.join("catalog.json")).unwrap_or_else(|_| {
        if let Some(catalog) = std::fs::read_to_string(home.join("script.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|script| script.get("codex_catalog").cloned())
        {
            return catalog.to_string();
        }
        json!({"models": [
            {"slug": "gpt-6.2-sol", "context_window": 500000, "effective_context_window_percent":95, "multi_agent_version": "v2",
                "default_reasoning_level":"low","supported_reasoning_levels":[{"effort":"high"},{"effort":"low"},{"effort":"medium"}],
                "apply_patch_tool_type": "freeform"},
            {"slug": "gpt-6-luna", "context_window": 272000, "multi_agent_version": "v2",
                "apply_patch_tool_type": "freeform"},
        ]})
        .to_string()
    });
    let mut out = std::io::stdout();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
    ExitCode::SUCCESS
}

fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a String> {
    args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1))
}

/// The value of `-c <key>=<value>` as it was written.
fn config_raw(args: &[String], key: &str) -> Option<String> {
    args.windows(2)
        .filter(|w| w[0] == "-c")
        .find_map(|w| w[1].strip_prefix(key).and_then(|rest| rest.strip_prefix('=')).map(str::to_owned))
}

/// The value of `-c <key>="<value>"`, read as the TOML string it is.
fn config(args: &[String], key: &str) -> Option<String> {
    let raw = config_raw(args, key)?;
    let inner = raw.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            'u' => {
                let hex: String = chars.by_ref().take(4).collect();
                out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
            }
            other => out.push(other),
        }
    }
    Some(out)
}

// A resumed CLI may get the PID of the previous invocation on Windows.
static RECORD_ID: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| getrandom::u64().expect("run record id"));

fn save(dir: &Path, record: &Value) {
    let path = dir.join(format!("run-codex-{}.json", *RECORD_ID));
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, record.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Codex's start-up exchange; returns the statuses seen.
fn handshake(url: &str, auth: &str) -> Vec<u16> {
    let init = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {"elicitation": {}},
        "clientInfo": {"name": "codex-mcp-client", "title": "Codex", "version": "0.170.0"}}});
    vec![rpc(url, auth, init).0, rpc(url, auth, json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).0]
}

fn rpc(url: &str, auth: &str, body: Value) -> (u16, Value) {
    let (status, body) = http(url, auth, body.to_string());
    (status, serde_json::from_str(&body).unwrap_or(Value::Null))
}

/// A minimal HTTP/1.1 POST over a fresh connection.
fn http(url: &str, auth: &str, body: String) -> (u16, String) {
    let Some(rest) = url.strip_prefix("http://") else { return (0, String::new()) };
    let (host, path) = rest.split_once('/').map(|(h, p)| (h, format!("/{p}"))).unwrap_or((rest, "/".into()));
    let Ok(mut stream) = TcpStream::connect(host) else { return (0, String::new()) };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(600)));
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\n\
         Accept: text/event-stream, application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    if stream.write_all(request.as_bytes()).is_err() {
        return (0, String::new());
    }
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let Some((head, body)) = text.split_once("\r\n\r\n") else { return (0, String::new()) };
    let status = head.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let body =
        if head.to_ascii_lowercase().contains("transfer-encoding: chunked") { dechunk(body) } else { body.to_string() };
    (status, body)
}

fn dechunk(mut body: &str) -> String {
    let mut out = String::new();
    while let Some((size, rest)) = body.split_once("\r\n") {
        let Ok(n) = usize::from_str_radix(size.trim(), 16) else { break };
        if n == 0 || rest.len() < n {
            break;
        }
        out.push_str(&rest[..n]);
        body = rest[n..].strip_prefix("\r\n").unwrap_or(&rest[n..]);
    }
    out
}
