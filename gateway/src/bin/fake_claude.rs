//! fake-claude: a stand-in for the Claude Code CLI, for model-gateway's integration tests only.
//!
//! It behaves like `claude -p --output-format stream-json --include-partial-messages` as seen on
//! CLI 2.1.325: it reads the prompt from standard input, writes stream-json lines, and when it
//! is given an MCP config it talks JSON-RPC to that HTTP server the way the CLI does
//! (`server/discover`, `initialize`, `notifications/initialized`, a GET, `tools/list`, then one
//! `tools/call` at a time with `_meta."claudecode/toolUseId"`).
//!
//! What it does is scripted. The script is `$CLAUDE_CONFIG_DIR/script.json` (the gateway passes
//! `CLAUDE_CONFIG_DIR` on, as the real CLI needs it to find its login):
//!
//! ```json
//! {"scenarios": [{"when": "text in the prompt", "steps": [
//!     {"text": "Hello"},
//!     {"tools": [{"name": "search_mail", "input": {"query": "x"}}]},
//!     {"echo": true},            // writes "name=result;" for each result of the last tools step
//!                                // ("name!=result;" when the gateway marked it an error)
//!     {"sleep_ms": 100}, {"hang_ms": 30000}, {"error": "message"}, {"exit": 3},
//!     {"max_tokens": true},      // a turn cut at the token limit, then (as the CLI does) a
//!                                // resumed turn whose text the gateway must never pass on
//!     {"thinking": true},        // a thinking block as CLI 2.1.330 shows it (empty text and
//!                                // a signature)
//!     {"thinking": ["First ", "look."]},
//!                                // one with its text, as with `--thinking-display summarized`
//!                                // (CLI 2.1.358); with "open": true it does not end
//!     {"redacted_thinking": true}, // a block the service encrypted
//!     {"stop_reason": "refusal"}, // the stop reason of the last turn [default: end_turn]
//!     {"refuse": {"request_id": "req_a"}}, // ends the message now; optional stopped_tools
//!     {"message_start": "claude-sonnet-5-6"}, // starts another message in the same run
//!                                // scenario-level safety_notices are written before result
//!                                // a tools step's parked_notice is sent after tool_use
//!     {"no_answer": "invalid_request", "says": "Prompt is too long"},
//!                                // the service gave no answer: a message of the CLI's own
//!                                // making that names the failure, then an error result
//!     {"big_text": 20000000},    // that many bytes of text, in pieces of 64 KiB
//!     {"slow_exit": true}        // after the whole answer it writes a file turn-over and stays
//!                                // for 20 s, its output open, unless it is ended
//! ]}]}
//!
//! Every run begins with a `message_start` carrying input usage, as the CLI's first API call
//! does. A scripted tool name longer than the CLI takes is called by the name the gateway listed
//! for it (its alias).
//! ```
//!
//! With `--input-format stream-json` it reads the lines as the CLI does, matches the scenario on
//! the text blocks of the user messages, and records the lines as it got them (`stdin_json`).
//!
//! A line that comes in the middle of a turn is handled as CLI 2.1.355 does: with a `uuid` its
//! `command_lifecycle` is told (`queued` when it is read, `started` when the model gets it), and
//! the model gets it after the results of the tools step that is going on, as a user message of
//! its own: `words` in the record, with the number of results before it. A model of Opus 4.7's
//! time or older (`"model"` in the script, else Opus 5.6) finds it inside the last result
//! instead. `{"words": true}` is a step that writes what the user said that way. A line that begins
//! with `/`, or any in a scenario with `"late_words": true`, reaches the model only after the
//! turn's `result`, in a turn of its own. With `"no_ack": true` nothing is told of the lines.
//!
//! Each run writes what it saw (arguments, environment names, the token variables' values, prompt,
//! MCP secret, results) to
//! `$CLAUDE_CONFIG_DIR/run-*.json` for the tests to check. With
//! `"count_beside": true` in the script, `beside` is how many other fake-claudes were there when it
//! started: each holds a lock on a file of its own (`live-*`), which goes with its process, on
//! every system. Only then: Windows does not rename a directory that has an open file in it.
//!
//! It takes `--thinking-display` as CLI 2.1.358 does: a value it does not have is refused, before
//! `--version` is looked at. With `"no_thinking_display": true` in the script it does not know the
//! option, as CLI 2.1.70. `"count_option_checks": true` adds a line to the file `option-checks`
//! for each time the gateway asks.
//!
//! Without `-p` it plays the interactive CLI, as far as the gateway reads it: it draws nothing and
//! writes the transcript of one turn, `"terminal": {"prompt": "...", "thinking": "...", "text":
//! "..."}` in the script. The gateway gives such a run a `CLAUDE_CONFIG_DIR` of its own, so the
//! script (and the record) is then beside the program, a copy of the test's own.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use serde_json::{json, Value};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(config_dir) = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from) else {
        return ExitCode::from(3);
    };
    let beside_program = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_owned));
    let dir = [Some(config_dir.clone()), beside_program]
        .into_iter()
        .flatten()
        .find(|dir| dir.join("script.json").exists())
        .unwrap_or(config_dir.clone());
    let read_script = || -> Value {
        let text = std::fs::read_to_string(dir.join("script.json")).unwrap_or_default();
        serde_json::from_str(&text).unwrap_or_default()
    };
    let script = read_script();
    if let Some(code) = refused_option(&args, &script, &dir) {
        return code;
    }
    if !args.iter().any(|a| a == "-p") && script["terminal"].is_object() {
        return terminal(&args, &script["terminal"], &config_dir, &dir);
    }
    let mut prompt = String::new();
    if std::fs::read_to_string(dir.join("script.json")).is_ok_and(|s| s.contains("\"persistent-test\"")) {
        let pid = std::process::id();
        let mut turns = vec![];
        for line_in in std::io::stdin().lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&line_in) else { return ExitCode::FAILURE };
            turns.push(v);
            std::fs::write(
                dir.join(format!("run-{pid}.json")),
                json!({"pid":pid,"inputs":turns,"args":args}).to_string(),
            )
            .unwrap();
            println!("{}", json!({"type":"result","is_error":false,"result":format!("{pid}:{}",turns.len())}));
        }
        return ExitCode::SUCCESS;
    }
    let catalog = script["catalog"].clone();
    if catalog == true || catalog == "empty" {
        let mut model = String::new();
        let mut held: Option<Value> = None;
        for line in std::io::stdin().lines().map_while(Result::ok) {
            let v: Value = serde_json::from_str(&line).unwrap();
            let answer = |subtype: &str, reply: Value| json!({"type":"control_response","response":{"request_id":v["request_id"],"subtype":subtype,"response":reply}});
            let reply = match v["request"]["subtype"].as_str() {
                Some("initialize") if catalog == "empty" => json!({"models":[]}),
                Some("initialize") => {
                    json!({"models":[{"value":"sonnet","resolvedModel":"claude-sonnet-test","maxOutputTokens":64000},{"value":"haiku","resolvedModel":"claude-haiku-test"}]})
                }
                Some("set_model") => {
                    model = v["request"]["model"].as_str().unwrap().to_owned();
                    // `"catalog_mute_once": [names]`: the first question about each gets no answer.
                    let mute = script["catalog_mute_once"].as_array().is_some_and(|m| m.contains(&json!(model)));
                    let asked = dir.join(format!("asked-{model}"));
                    if mute && !asked.exists() {
                        std::fs::write(asked, "").unwrap();
                        continue;
                    }
                    // `"catalog_refuse": [names]`: these cannot be selected.
                    if script["catalog_refuse"].as_array().is_some_and(|m| m.contains(&json!(model))) {
                        println!("{}", answer("error", Value::Null));
                        continue;
                    }
                    json!({})
                }
                _ => {
                    let usage = json!({"model":"claude-sonnet-test","maxTokens":if model.ends_with("[1m]"){1000000}else{200000}});
                    // `"catalog_late_once": name`: its first window comes only just before the next one.
                    let asked = dir.join(format!("late-{model}"));
                    if script["catalog_late_once"] == model.as_str() && !asked.exists() {
                        std::fs::write(asked, "").unwrap();
                        held = Some(answer("success", usage));
                        continue;
                    }
                    if let Some(late) = held.take() {
                        println!("{late}");
                    }
                    usage
                }
            };
            println!("{}", answer("success", reply));
        }
        return ExitCode::SUCCESS;
    }
    // A session leaves stdin open between turns. Its first message is one JSON line.
    let stream_json = arg_after(&args, "--input-format").is_some_and(|f| f == "stream-json");
    let mut later = None;
    let read = if stream_json {
        std::io::stdin().read_line(&mut prompt)
    } else {
        std::io::stdin().read_to_string(&mut prompt)
    };
    if read.is_err() {
        return ExitCode::from(4);
    }
    let mut stdin_json = Vec::new();
    if stream_json {
        let raw = std::mem::take(&mut prompt);
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(v) = serde_json::from_str::<Value>(line) else { return ExitCode::from(6) };
            for block in v["message"]["content"].as_array().into_iter().flatten() {
                if let Some(t) = block["text"].as_str() {
                    prompt.push_str(t);
                }
            }
            stdin_json.push(v);
        }
    }
    let script = read_script();
    let scenarios = script["scenarios"].as_array().cloned().unwrap_or_default();
    let scenario = scenarios
        .iter()
        .find(|s| s["when"].as_str().is_some_and(|w| prompt.contains(w)))
        .cloned()
        .unwrap_or(json!({"steps": [{"text": "no scenario matched"}]}));
    if stream_json {
        later = Some(read_on(scenario["no_ack"] == true));
    }

    let mut env: Vec<String> = std::env::vars_os().filter_map(|(k, _)| k.into_string().ok()).collect();
    env.sort();
    let cwd = std::env::current_dir().ok();
    let cwd_entries = cwd.as_ref().and_then(|c| std::fs::read_dir(c).ok()).map(|d| d.count()).unwrap_or(999);
    let mut record = json!({
        "pid": std::process::id(),
        "beside": (script["count_beside"] == true).then(|| beside(&dir)),
        "args": args,
        "env": env,
        "mcp_tool_timeout": std::env::var("MCP_TOOL_TIMEOUT").ok(),
        "mcp_idle_timeout": std::env::var("CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT").ok(),
        "mcp_output_tokens": std::env::var("MAX_MCP_OUTPUT_TOKENS").ok(),
        "mcp_auto_background": std::env::var("CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS").ok(),
        "disable_auto_compact": std::env::var("DISABLE_AUTO_COMPACT").ok(),
        "prompt": prompt,
        "stdin_json": stdin_json,
        "system": arg_after(&args, "--system-prompt-file").and_then(|p| std::fs::read_to_string(p).ok()),
        "max_output_tokens": std::env::var("CLAUDE_CODE_MAX_OUTPUT_TOKENS").ok(),
        "max_thinking_tokens": std::env::var("MAX_THINKING_TOKENS").ok(),
        "cwd_entries": cwd_entries,
        "calls": [],
    });

    let mcp = arg_after(&args, "--mcp-config").and_then(|path| {
        let config: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
        let app = &config["mcpServers"]["app"];
        Some((app["url"].as_str()?.to_string(), app["headers"]["Authorization"].as_str()?.to_string()))
    });
    if let Some((url, auth)) = &mcp {
        record["mcp_url"] = json!(url);
        record["mcp_secret"] = json!(auth.strip_prefix("Bearer ").unwrap_or(auth));
        record["handshake"] = json!(handshake(url, auth));
        let listed = rpc(url, auth, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
        let names: Vec<Value> = listed.1["result"]["tools"]
            .as_array()
            .map(|t| t.iter().map(|t| t["name"].clone()).collect())
            .unwrap_or_default();
        record["tools"] = json!(names);
    }
    save(&dir, &record);

    let mut line = say;
    let model = script["model"].as_str().unwrap_or("claude-opus-5-6").to_string();
    // As seen: Haiku 4.5, Sonnet 4.6 and Opus 4.7 do, Opus 4.8 does not.
    let folds =
        ["claude-3", "claude-haiku-4", "claude-sonnet-4", "claude-opus-4"].iter().any(|old| model.starts_with(old))
            && !model.starts_with("claude-opus-4-8");
    let late = scenario["late_words"] == true;
    let mut waiting: Vec<Value> = Vec::new();
    line(json!({"type": "system", "subtype": "init", "tools": [], "model": model}));
    line(event(json!({"type": "message_start", "message": {"id": "msg_fake", "type": "message", "role": "assistant",
        "content": [], "usage": {"input_tokens": 20, "cache_creation_input_tokens": 3,
        "cache_read_input_tokens": 3400, "output_tokens": 1, "service_tier": "standard",
        "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 3}}}})));
    let listed: Vec<String> = record["tools"]
        .as_array()
        .map(|t| t.iter().filter_map(|n| n.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    // The name the CLI knows a scripted tool by: the gateway's alias for a long one.
    let cli_name = |name: &str| -> String {
        if name.len() <= 63 {
            return name.to_string();
        }
        listed.iter().find(|l| l.len() <= 63 && name.starts_with(&l[..54])).cloned().unwrap_or(name.to_string())
    };
    // The index of the next content block in the message that is going on.
    let mut block = 0usize;
    let mut answer = String::new();
    let mut last_results: Vec<(String, String)> = Vec::new();
    let mut next_id = 2u64;
    let mut final_reason = "end_turn".to_string();
    let mut ended = false;
    let steps = scenario["steps"].as_array().cloned().unwrap_or_default();
    for step in steps {
        if let Some(text) = step["text"].as_str() {
            text_block(&mut line, &mut block, text);
            answer.push_str(text);
        } else if step["echo"].as_bool() == Some(true) {
            let text: String = last_results.iter().map(|(n, r)| format!("{n}={r};")).collect();
            text_block(&mut line, &mut block, &text);
            answer.push_str(&text);
        } else if step["words"] == true {
            let said: String = heard(&record).iter().map(|w| format!("heard {w};")).collect();
            text_block(&mut line, &mut block, &said);
            answer.push_str(&said);
        } else if let Some(calls) = step["tools"].as_array() {
            let Some((url, auth)) = &mcp else { return ExitCode::from(5) };
            let pid = std::process::id();
            let ids: Vec<String> = (0..calls.len()).map(|i| format!("toolu_fake{pid}x{next_id}x{i}")).collect();
            // The calls belong to the message that has the text and the thinking before them.
            if block == 0 {
                line(event(json!({"type": "message_start"})));
            }
            for (i, call) in calls.iter().enumerate() {
                let name = format!("mcp__app__{}", cli_name(call["name"].as_str().unwrap_or("")));
                let input = call["input"].to_string();
                let (a, b) = input.split_at(input.len() / 2);
                line(event(json!({"type": "content_block_start", "index": block,
                    "content_block": {"type": "tool_use", "id": ids[i], "name": name, "input": {}}})));
                for part in ["", a, b] {
                    line(event(json!({"type": "content_block_delta", "index": block,
                        "delta": {"type": "input_json_delta", "partial_json": part}})));
                }
                line(event(json!({"type": "content_block_stop", "index": block})));
                block += 1;
            }
            line(event(json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
                "usage": {"input_tokens": 10, "cache_read_input_tokens": 100, "output_tokens": 7}})));
            line(event(json!({"type": "message_stop"})));
            if step["parked_notice"].is_object() {
                line(step["parked_notice"].clone());
            }
            block = 0;
            // One call at a time, as the CLI does.
            last_results.clear();
            for (i, call) in calls.iter().enumerate() {
                let name = cli_name(call["name"].as_str().unwrap_or(""));
                let request = json!({"jsonrpc": "2.0", "id": next_id, "method": "tools/call", "params": {
                    "name": name, "arguments": call["input"],
                    "_meta": {"claudecode/toolUseId": ids[i], "progressToken": next_id}}});
                next_id += 1;
                let (status, reply) = rpc(url, auth, request);
                let text = reply["result"]["content"][0]["text"].as_str().unwrap_or("").to_string();
                let is_error = reply["result"]["isError"].as_bool().unwrap_or(false);
                let kinds: Vec<Value> = reply["result"]["content"]
                    .as_array()
                    .map(|c| c.iter().map(|b| b["type"].clone()).collect())
                    .unwrap_or_default();
                if let Some(list) = record["calls"].as_array_mut() {
                    list.push(json!({"name": name, "id": ids[i], "status": status, "text": text,
                        "is_error": is_error, "content_types": kinds}));
                }
                save(&dir, &record);
                // An error result echoes as `name!=text;`.
                last_results.push((if is_error { format!("{name}!") } else { name }, text));
            }
            for v in later.iter().flat_map(std::sync::mpsc::Receiver::try_iter) {
                record["stdin_json"].as_array_mut().unwrap().push(v.clone());
                if late || text_of(&v).trim_start().starts_with('/') {
                    waiting.push(v);
                    continue;
                }
                lifecycle(&v, "started");
                let text = text_of(&v);
                if folds {
                    let (_, result) = last_results.last_mut().unwrap();
                    result.push_str(&text);
                    record["calls"].as_array_mut().unwrap().last_mut().unwrap()["text"] = json!(result);
                } else {
                    hear(&mut record, &v, text);
                }
            }
            save(&dir, &record);
        } else if step["wait_for_release"] == true {
            // Tests hold a generation open until the competing request has returned.
            let since = std::time::Instant::now();
            while !dir.join("release").exists() {
                if since.elapsed() >= Duration::from_secs(60) {
                    return ExitCode::FAILURE;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        } else if let Some(ms) = step["sleep_ms"].as_u64().or(step["hang_ms"].as_u64()) {
            std::thread::sleep(Duration::from_millis(ms));
        } else if let Some(message) = step["error"].as_str() {
            line(json!({"type": "result", "subtype": "error", "is_error": true, "result": message}));
            return ExitCode::from(1);
        } else if step["max_tokens"].as_bool() == Some(true) {
            line(event(json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"},
                "usage": {"input_tokens": 5, "output_tokens": 12}})));
            line(event(json!({"type": "message_stop"})));
            line(json!({"type": "user", "message": {"role": "user", "content": [{"type": "text",
                "text": "Output token limit hit. Resume directly."}]}}));
            text_block(&mut line, &mut 0, "AFTER-LIMIT");
            line(event(json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"},
                "usage": {"input_tokens": 5, "output_tokens": 12}})));
            line(json!({"type": "result", "subtype": "success", "is_error": true, "result": "API Error"}));
            return ExitCode::from(1);
        } else if let Some(kind) = step["no_answer"].as_str() {
            // As CLI 2.1.333 writes it (seen for a conversation the model cannot take).
            let says = step["says"].as_str().unwrap_or("API Error");
            if let Some(at) = step["resets_at"].as_u64() {
                line(json!({"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":at}}));
            }
            line(json!({"type": "assistant", "message": {"id": "50c6dc92-1b70", "model": "<synthetic>",
                "role": "assistant", "type": "message", "stop_reason": "stop_sequence", "stop_sequence": "",
                "content": [{"type": "text", "text": says}]},
                "parent_tool_use_id": null, "error": kind, "is_api_error_message": true}));
            line(json!({"type": "result", "subtype": "success", "is_error": true, "result": says,
                "terminal_reason": "blocking_limit"}));
            return ExitCode::from(1);
        } else if let Some(model) = step["message_start"].as_str() {
            line(event(json!({"type":"message_start","message":{"model":model}})));
            block = 0;
            ended = false;
        } else if let Some(refused) = step["refuse"].as_object() {
            let stopped_tools = refused.get("stopped_tools") == Some(&Value::Bool(true));
            let make_call = |id: &str| {
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                    "name":"search_mail","arguments":{},"_meta":{"claudecode/toolUseId":id}
                }})
            };
            let held = if stopped_tools {
                let Some((url, auth)) = mcp.clone() else { return ExitCode::FAILURE };
                for (i, id) in ["toolu_complete", "toolu_partial"].into_iter().enumerate() {
                    line(event(json!({"type":"content_block_start","index":block+i,"content_block":{
                        "type":"tool_use","name":"mcp__app__search_mail","id":id,"input":{}
                    }})));
                    line(event(json!({"type":"content_block_delta","index":block+i,"delta":{
                        "type":"input_json_delta","partial_json":if i == 0 { "{}" } else { "{" }
                    }})));
                    if i == 0 {
                        line(event(json!({"type":"content_block_stop","index":block})));
                    }
                }
                // Exercise an MCP callback in flight as well as one made after the refusal.
                let request = make_call("toolu_complete");
                Some(std::thread::spawn(move || rpc(&url, &auth, request).1))
            } else {
                None
            };
            if let Some(id) = refused.get("request_id") {
                line(json!({"type":"assistant","request_id":id,"parent_tool_use_id":null,
                    "message":{"stop_reason":null,"content":[]}}));
            }
            line(event(json!({"type":"message_delta","delta":{
                "stop_reason":"refusal","stop_details":{"category":refused.get("category")}
            }})));
            line(event(json!({"type":"message_stop"})));
            ended = true;
            if let (Some(held), Some((url, auth))) = (held, &mcp) {
                let late = rpc(url, auth, make_call("toolu_partial")).1;
                let early = held.join().unwrap();
                record["stopped_calls"] = json!([early["result"], late["result"]]);
                save(&dir, &record);
            }
        } else if let Some(reason) = step["stop_reason"].as_str() {
            final_reason = reason.to_string();
        } else if let Some(pieces) = step["thinking"].as_array() {
            line(event(json!({"type": "content_block_start", "index": block,
                "content_block": {"type": "thinking", "thinking": "", "signature": ""}})));
            for piece in pieces {
                line(event(json!({"type": "content_block_delta", "index": block,
                    "delta": {"type": "thinking_delta", "thinking": piece}})));
            }
            if step["open"] != true {
                line(event(json!({"type": "content_block_delta", "index": block,
                    "delta": {"type": "signature_delta", "signature": "FAKE-SIGNATURE"}})));
                line(event(json!({"type": "content_block_stop", "index": block})));
            }
            block += 1;
        } else if step["redacted_thinking"] == true {
            line(event(json!({"type": "content_block_start", "index": block,
                "content_block": {"type": "redacted_thinking", "data": "FAKE-ENCRYPTED"}})));
            line(event(json!({"type": "content_block_stop", "index": block})));
            block += 1;
        } else if step["thinking"].as_bool() == Some(true) {
            line(event(json!({"type": "content_block_start", "index": block,
                "content_block": {"type": "thinking", "thinking": "", "signature": ""}})));
            line(event(json!({"type": "content_block_delta", "index": block,
                "delta": {"type": "thinking_delta", "thinking": "", "estimated_tokens": 50}})));
            line(event(json!({"type": "content_block_delta", "index": block,
                "delta": {"type": "signature_delta", "signature": "FAKE-SIGNATURE"}})));
            line(event(json!({"type": "content_block_stop", "index": block})));
            block += 1;
        } else if let Some(bytes) = step["big_text"].as_u64() {
            let piece = "x".repeat(64 * 1024);
            let mut left = bytes as usize;
            line(event(json!({"type": "content_block_start", "index": block,
                "content_block": {"type": "text", "text": ""}})));
            while left > 0 {
                let n = left.min(piece.len());
                line(event(json!({"type": "content_block_delta", "index": block,
                    "delta": {"type": "text_delta", "text": &piece[..n]}})));
                left -= n;
            }
            line(event(json!({"type": "content_block_stop", "index": block})));
            block += 1;
        } else if step["spawn_child"].as_bool() == Some(true) {
            // A process the CLI starts and leaves behind, as a shell tool might: it stays in the
            // CLI's process group and keeps the CLI's output open. Recorded so that a test can
            // see that it went with the run.
            let child = std::process::Command::new("sleep").arg("300").stdin(std::process::Stdio::null()).spawn();
            if let Ok(child) = child {
                record["child_pid"] = json!(child.id());
                save(&dir, &record);
            }
        } else if let Some(code) = step["exit"].as_u64() {
            return ExitCode::from(u8::try_from(code).unwrap_or(1));
        }
    }
    // A turn's end as CLI 2.1.333 writes it: the thinking's tokens, and the split of the cache
    // writes under the turn's one API call.
    if !ended {
        line(event(json!({"type": "message_delta", "delta": {"stop_reason": final_reason},
        "usage": {"input_tokens": 20, "cache_creation_input_tokens": 3, "output_tokens": 9,
            "output_tokens_details": {"thinking_tokens": 4},
            "iterations": [{"input_tokens": 20, "output_tokens": 9, "cache_creation_input_tokens": 3,
                "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 3},
                "type": "message"}]}})));
    }
    for notice in scenario["safety_notices"].as_array().into_iter().flatten() {
        line(notice.clone());
    }
    line(json!({"type": "result", "subtype": "success", "is_error": false, "result": answer}));
    if scenario["steps"].as_array().is_some_and(|steps| steps.iter().any(|s| s["slow_exit"] == true)) {
        std::fs::write(dir.join("turn-over"), "").unwrap();
        std::thread::sleep(Duration::from_secs(20));
    }
    for v in waiting {
        lifecycle(&v, "started");
        let text = text_of(&v);
        line(event(json!({"type": "message_start", "message": {"usage": {"input_tokens": 50, "output_tokens": 1}}})));
        text_block(&mut line, &mut 0, &format!("later {text}"));
        hear(&mut record, &v, text);
        save(&dir, &record);
        line(event(json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
            "usage": {"input_tokens": 50, "output_tokens": 6}})));
        line(json!({"type": "result", "subtype": "success", "is_error": false, "result": ""}));
    }
    if let Some(later) = later {
        for v in later {
            record["stdin_json"].as_array_mut().unwrap().push(v);
            save(&dir, &record);
            line(json!({"type":"result","is_error":false,"result":"next turn"}));
        }
    }
    ExitCode::SUCCESS
}

fn say(v: Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

/// The lines that come after the first one, for as long as the input is open.
fn read_on(silent: bool) -> std::sync::mpsc::Receiver<Value> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for next in std::io::stdin().lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&next) else { std::process::exit(6) };
            // First to where the model finds it: what is told here lets its results go.
            let told = v.clone();
            if tx.send(v).is_err() {
                return;
            }
            if !silent {
                lifecycle(&told, "queued");
            }
        }
    });
    rx
}

fn lifecycle(line: &Value, state: &str) {
    if let Some(id) = line["uuid"].as_str() {
        say(json!({"type": "command_lifecycle", "command_uuid": id, "state": state}));
    }
}

fn text_of(line: &Value) -> String {
    line["message"]["content"].as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect()
}

fn hear(record: &mut Value, line: &Value, text: String) {
    let kinds: Vec<&Value> = line["message"]["content"].as_array().into_iter().flatten().map(|b| &b["type"]).collect();
    let after = record["calls"].as_array().map_or(0, Vec::len);
    let words = json!({"text": text, "after": after, "content_types": kinds});
    match record["words"].as_array_mut() {
        Some(list) => list.push(words),
        None => record["words"] = json!([words]),
    }
}

fn heard(record: &Value) -> Vec<String> {
    record["words"].as_array().into_iter().flatten().filter_map(|w| w["text"].as_str().map(str::to_owned)).collect()
}

/// See the top: takes this process's own lock, for as long as it lives, and counts the others'.
fn beside(dir: &Path) -> usize {
    let id = getrandom::u64().expect("a file name");
    let own = std::fs::File::create(dir.join(format!("live-{id}"))).unwrap();
    own.lock().unwrap();
    std::mem::forget(own);
    let files = std::fs::read_dir(dir).unwrap().flatten();
    files
        .filter(|f| f.file_name().to_str().is_some_and(|n| n.starts_with("live-") && n != format!("live-{id}")))
        .filter(|f| std::fs::File::open(f.path()).is_ok_and(|f| f.try_lock().is_err()))
        .count()
}

fn event(e: Value) -> Value {
    json!({"type": "stream_event", "parent_tool_use_id": null, "event": e})
}

/// Answers for `--thinking-display`: see the top.
fn refused_option(args: &[String], script: &Value, dir: &Path) -> Option<ExitCode> {
    let value = arg_after(args, "--thinking-display")?;
    let version = args.iter().any(|a| a == "--version");
    if version && script["count_option_checks"] == true {
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("option-checks")).unwrap();
        file.write_all(b"asked\n").unwrap();
    }
    if script["no_thinking_display"] == true {
        if version {
            println!("2.1.70 (Claude Code)");
            return Some(ExitCode::SUCCESS);
        }
        eprintln!("error: unknown option '--thinking-display'");
        return Some(ExitCode::FAILURE);
    }
    if matches!(value.as_str(), "summarized" | "omitted" | "highlights") {
        return None;
    }
    eprintln!(
        "error: option '--thinking-display <display>' argument '{value}' is invalid. Allowed choices are \
         summarized, omitted, highlights."
    );
    Some(ExitCode::FAILURE)
}

/// One turn of the interactive CLI, as its transcript has it: see the top.
fn terminal(args: &[String], turn: &Value, config_dir: &Path, dir: &Path) -> ExitCode {
    let Some(sid) = arg_after(args, "--session-id") else { return ExitCode::from(7) };
    save(dir, &json!({"pid": std::process::id(), "args": args}));
    let project = config_dir.join("projects").join("fake");
    std::fs::create_dir_all(&project).unwrap();
    let mut content = vec![];
    if !turn["thinking"].is_null() {
        content.push(json!({"type": "thinking", "thinking": turn["thinking"], "signature": "FAKE-SIGNATURE"}));
    }
    content.push(json!({"type": "text", "text": turn["text"]}));
    let lines = [
        json!({"type": "user", "message": {"role": "user", "content": turn["prompt"]}}),
        json!({"type": "assistant", "message": {"id": "msg_fake", "model": "claude-opus-5-6", "role": "assistant",
            "content": content, "stop_reason": "end_turn", "usage": {"input_tokens": 20, "output_tokens": 9}}}),
        json!({"type": "system", "subtype": "turn_duration"}),
    ];
    let mut text = String::new();
    for mut line in lines {
        line["sessionId"] = json!(sid);
        line["entrypoint"] = json!("cli");
        text.push_str(&format!("{line}\n"));
    }
    std::fs::write(project.join(format!("{sid}.jsonl")), text).unwrap();
    // It stays open until the gateway ends it.
    std::thread::sleep(Duration::from_secs(30));
    ExitCode::SUCCESS
}

/// One text block, and the index of the one after it.
fn text_block(line: &mut impl FnMut(Value), block: &mut usize, text: &str) {
    let index = *block;
    *block += 1;
    line(event(json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}})));
    let mid = text.char_indices().nth(text.chars().count() / 2).map(|(i, _)| i).unwrap_or(0);
    for part in [&text[..mid], &text[mid..]] {
        if !part.is_empty() {
            line(event(
                json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": part}}),
            ));
        }
    }
    line(event(json!({"type": "content_block_stop", "index": index})));
}

fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a String> {
    args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1))
}

fn save(dir: &Path, record: &Value) {
    // A replacement can get the PID of the previous invocation on Windows.
    static ID: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| getrandom::u64().expect("run record id"));
    let path = dir.join(format!("run-claude-{}.json", *ID));
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, record.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// The CLI's start-up exchange; returns the statuses seen.
fn handshake(url: &str, auth: &str) -> Vec<u16> {
    let mut statuses = Vec::new();
    let discover =
        json!({"jsonrpc": "2.0", "id": "server-discover-probe-1", "method": "server/discover", "params": {}});
    statuses.push(rpc(url, auth, discover).0);
    let init = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "fake-claude", "version": "0"}}});
    statuses.push(rpc(url, auth, init).0);
    statuses.push(rpc(url, auth, json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).0);
    statuses.push(http(url, "GET", auth, None).0);
    statuses
}

fn rpc(url: &str, auth: &str, body: Value) -> (u16, Value) {
    let (status, body) = http(url, "POST", auth, Some(body.to_string()));
    (status, serde_json::from_str(&body).unwrap_or(Value::Null))
}

/// A minimal HTTP/1.1 exchange over a fresh connection.
fn http(url: &str, method: &str, auth: &str, body: Option<String>) -> (u16, String) {
    let Some(rest) = url.strip_prefix("http://") else { return (0, String::new()) };
    let (host, path) = rest.split_once('/').map(|(h, p)| (h, format!("/{p}"))).unwrap_or((rest, "/".into()));
    let Ok(mut stream) = TcpStream::connect(host) else { return (0, String::new()) };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(600)));
    let body = body.unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
