//! fake-agy: a stand-in for Google's Antigravity CLI (`agy`), for model-gateway's integration
//! tests only.
//!
//! It behaves like `agy --print= --output-format stream-json --input-format stream-json` as
//! measured on agy 1.5.30: it reads stream-json user messages from standard input, writes NDJSON
//! (`init`, `step_update`, `result`) to standard output, enforces the suffixed-model / `--effort`
//! conflict check, and when `.agents/mcp_config.json` exists in its working directory it talks
//! JSON-RPC to `mcpServers.app` (`server/discover`, `initialize`, `notifications/initialized`,
//! `tools/list`, `tools/call`). As agy 1.6.3 does, it gives the model only the two ends of a
//! tool result over 10,240 bytes, and the first 49,115 bytes of an error. Its model reads
//! the parts of a result that says it comes in parts at once, unless the call has a `keep` name: a
//! `read` step then reads the parts it lists, `[["a", 3], ["a", "all"]]`, in this process or, as the
//! real model remembers the ids, in a later one of the same conversation. Calls of one step go out one
//! by one, or at once with `"together": true`.
//!
//! As recorded with agy 1.6.3: every model step ends with a DONE `agent_response`, one without text
//! too, before the tool steps it asks for; `response` is the texts of all steps of the process,
//! one after the other; and a resumed conversation keeps the system prompt it was begun with
//! (`system` in the record). A script's `no_deltas` and `response_last` are shapes that were not seen.
//! A tool the MCP config does not declare up front, or the settings do not allow, is not called.
//!
//! It keeps the conversation at every tool call, and a write-ahead log and its index beside it until
//! it leaves by itself: a process that is killed in the middle of a turn leaves all three, and
//! `--conversation` goes on from there (as agy 1.6.3 does). With `"count_beside": true` in the
//! script, `beside` says whether another process was in the conversation when this one started.
//!
//! Scripted via `$XDG_DATA_HOME/script.json`, writing a `run-<pid>-<nonce>.json` record for each process.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{json, Value};

const EFFORTS: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];

fn conversation_id() -> String {
    let hex = model_gateway::secret::random_hex(16).unwrap();
    format!("{}-{}-4{}-8{}-{}", &hex[..8], &hex[8..12], &hex[13..16], &hex[17..20], &hex[20..])
}

fn clean(dir: &Path, args: &[String]) -> ExitCode {
    let [_, _, flag, id] = args else { return ExitCode::from(2) };
    if id.len() != 36 || !id.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit()) {
        return ExitCode::from(2);
    }
    let db = dir.join(format!("{id}.db"));
    if !db.is_file() || !std::fs::read_to_string(&db).is_ok_and(|s| s.contains("\"fake_agy\":true")) {
        return ExitCode::from(1);
    }
    match flag.as_str() {
        "--dry-run" => println!("Matched 1 conversation(s) to delete (1 KB on disk):\n ID SIZE\n  {id} 1 KB"),
        "--yes" => {
            std::fs::remove_file(db).unwrap();
            for suffix in ["-wal", "-shm", "-journal"] {
                let _ = std::fs::remove_file(dir.join(format!("{id}.db{suffix}")));
            }
        }
        _ => return ExitCode::from(2),
    }
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args == ["models"] {
        println!("gemini-helium-high\tGemini Helium (High)\ngemini-helium-low\tGemini Helium (Low)\n--invalid\tSkip");
        return ExitCode::SUCCESS;
    }
    let Some(fixtures) = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from) else {
        return ExitCode::from(3);
    };
    let db_dir = fixtures.join(".gemini/antigravity-cli/conversations");
    if args.first().is_some_and(|a| a == "conversations") {
        return clean(&db_dir, &args);
    }
    std::fs::create_dir_all(&db_dir).unwrap();
    let resume = arg_after(&args, "--conversation");
    let conv_id = resume.cloned().unwrap_or_else(conversation_id);
    let db = db_dir.join(format!("{conv_id}.db"));
    let prior: Option<Value> = std::fs::read(&db).ok().and_then(|s| serde_json::from_slice(&s).ok());
    let mut raw_stdin = String::new();
    if std::io::stdin().read_to_string(&mut raw_stdin).is_err() {
        return ExitCode::from(4);
    }
    let mut prompt = String::new();
    let mut stdin_json = Vec::new();
    for line in raw_stdin.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return ExitCode::from(6) };
        if v["event"].as_str() != Some("user") {
            return ExitCode::from(6);
        }
        match &v["message"]["content"] {
            Value::String(s) => prompt.push_str(s),
            Value::Array(arr) => {
                for block in arr {
                    if let Some(t) = block["text"].as_str() {
                        prompt.push_str(t);
                    }
                }
            }
            _ => return ExitCode::from(6),
        }
        stdin_json.push(v);
    }

    let script: Value = std::fs::read_to_string(fixtures.join("script.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    let scenarios = script["scenarios"].as_array().cloned().unwrap_or_default();
    let scenario = scenarios
        .iter()
        .find(|s| s["when"].as_str().is_some_and(|w| prompt.contains(w)))
        .cloned()
        .unwrap_or(json!({"steps": [{"text": "no scenario matched"}]}));

    let mut env: Vec<String> = std::env::vars_os().filter_map(|(k, _)| k.into_string().ok()).collect();
    env.sort();
    let cwd = std::env::current_dir().ok();
    let agent_file = cwd.as_ref().map(|c| c.join(".agents").join("agents").join("gateway.md"));
    let agent_md = agent_file.as_ref().and_then(|p| std::fs::read_to_string(p).ok());
    let settings = arg_after(&args, "--settings")
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let mcp_config = cwd
        .as_ref()
        .and_then(|c| std::fs::read_to_string(c.join(".agents").join("mcp_config.json")).ok())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let cwd_non_agents = cwd
        .as_ref()
        .and_then(|c| std::fs::read_dir(c).ok())
        .map(|d| d.flatten().filter(|e| e.file_name() != ".agents").count())
        .unwrap_or(999);

    // Its own lock on the conversation goes with the process, on every system.
    let alone = (script["count_beside"] == true).then(|| {
        let live = std::fs::File::create(fixtures.join(format!("agy-live-{conv_id}"))).unwrap();
        let alone = live.try_lock().is_ok();
        std::mem::forget(live);
        alone
    });
    let mut record = json!({
        "pid": std::process::id(),
        "beside": alone.map(|alone| !alone),
        "cli": "agy",
        "conversation": conv_id,
        "db": db,
        "args": args,
        "env": env,
        "prompt": prompt,
        "stdin_json": stdin_json,
        "cwd": cwd.as_ref().map(|c| c.to_string_lossy().into_owned()),
        "cwd_non_agents": cwd_non_agents,
        "agent_md": agent_md,
        "settings": settings,
        "mcp_config": mcp_config,
        "calls": [],
        "parts": [],
    });

    if resume.is_some() && (prior.is_none() || scenario["missing"] == true) {
        save(&fixtures, &record);
        println!(
            "{}",
            json!({"event":"result","result":{
                "status":"ERROR", "num_turns":0, "conversation_id":conv_id,
                "error":format!("conversation \"{conv_id}\" not found"),
                "usage":{"input_tokens":0,"output_tokens":0}
            }})
        );
        return ExitCode::from(1);
    }
    let mut steps_so_far = prior.as_ref().and_then(|p| p["steps"].as_u64()).unwrap_or_default();
    let mut usage = prior.as_ref().map(|p| p["usage"].clone()).unwrap_or_else(|| json!({}));
    let mut kept = prior.as_ref().map(|p| p["kept"].clone()).unwrap_or_else(|| json!({}));
    let system = prior.as_ref().map_or_else(|| record["agent_md"].clone(), |p| p["system"].clone());
    record["system"] = system.clone();
    let tools_declared = record["mcp_config"]["mcpServers"]["app"]["tools"].clone();
    let tools_allowed = record["settings"]["permissions"]["allow"] == json!(["mcp(app/*)"]);
    let allowed = |name: &str| tools_allowed && tools_declared[name]["eager"] == true;
    let checkpoint = |steps, usage: &Value, kept: &Value| {
        let value = json!({"fake_agy":true, "id":conv_id, "steps":steps, "usage":usage, "cwd":cwd, "kept":kept,
            "system":system});
        std::fs::write(&db, value.to_string()).unwrap();
    };
    let early_exit = scenario["resume_exit_once"].as_str().filter(|_| {
        resume.is_some()
            && std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(fixtures.join(format!("early-{conv_id}")))
                .is_ok()
    });
    if early_exit.is_none() {
        checkpoint(steps_so_far, &usage, &kept);
    }
    let wal = db_dir.join(format!("{conv_id}.db-wal"));
    let shm = db_dir.join(format!("{conv_id}.db-shm"));
    std::fs::write(&wal, if early_exit.is_some() { "changed before user_input" } else { "fake uncheckpointed pages" })
        .unwrap();
    std::fs::write(&shm, "fake shared-memory index").unwrap();
    // The usage of the steps this process has made.
    let mut spent = usage.clone();
    let mcp = mcp_config.as_ref().and_then(|cfg| {
        let app = &cfg["mcpServers"]["app"];
        Some((app["serverUrl"].as_str()?.to_string(), app["headers"]["Authorization"].as_str()?.to_string()))
    });
    if let Some((url, auth)) = &mcp {
        record["mcp_url"] = json!(url);
        record["mcp_secret"] = json!(auth.strip_prefix("Bearer ").unwrap_or(auth));
        record["handshake"] = json!(handshake(url, auth));
        let listed = rpc(url, auth, json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}}));
        let names: Vec<Value> = listed.1["result"]["tools"]
            .as_array()
            .map(|t| t.iter().map(|t| t["name"].clone()).collect())
            .unwrap_or_default();
        record["tools"] = json!(names);
    }
    save(&fixtures, &record);

    let mut out = std::io::stdout().lock();
    if scenario["ps_warning"].as_bool() == Some(true) {
        let _ = writeln!(
            out,
            "Attempting to perform the InitializeDefaultDrives operation on the 'FileSystem' provider failed."
        );
        let _ = out.flush();
    }
    let mut line = |v: Value| {
        let _ = writeln!(out, "{v}");
        let _ = out.flush();
    };

    // Real agy 1.5.30 rejects a suffixed --model paired with a DIFFERENT --effort.
    if let (Some(model), Some(effort)) = (arg_after(&args, "--model"), arg_after(&args, "--effort")) {
        if let Some((_, suffix)) = model.rsplit_once('-') {
            if EFFORTS.contains(&suffix) && suffix != effort {
                line(json!({
                    "event": "result",
                    "result": {
                        "conversation_id": "",
                        "status": "ERROR",
                        "response": "",
                        "error": format!("model {model} conflicts with --effort {effort}"),
                        "usage": {"input_tokens": 0, "output_tokens": 0, "thinking_tokens": 0, "cache_read_tokens": 0, "total_tokens": 0}
                    }
                }));
                return ExitCode::from(1);
            }
        }
    }

    if early_exit == Some("before_init") {
        return ExitCode::from(1);
    }
    line(json!({
        "event": "init",
        "conversation_id": conv_id,
        "init": {
            "cwd": cwd,
            "model": arg_after(&args, "--model").cloned().unwrap_or_default(),
            "agent": arg_after(&args, "--agent").cloned().unwrap_or_default(),
            "permission_mode": record["settings"]["toolPermission"].as_str().unwrap_or("request-review"),
        }
    }));
    if early_exit == Some("after_init") {
        return ExitCode::from(1);
    }
    line(json!({
        "event": "step_update",
        "step_update": {"conversation_id": conv_id, "step_index": steps_so_far, "state": "DONE", "step_type": "user_input"}
    }));

    let mut answer = String::new();
    let mut last_results: Vec<(String, String)> = Vec::new();
    let mut next_id = 4u64;
    steps_so_far += 1;
    let mut step_index = steps_so_far;
    let steps = scenario["steps"].as_array().cloned().unwrap_or_default();
    // The model step that is going on has ended already, with its text or its usage.
    let mut ended = false;
    for step in steps {
        let calls = step["tools"].is_array() || step["read"].is_array();
        if calls && !ended && !step["usage"].is_object() {
            line(silent_step(&conv_id, &mut step_index));
        }
        ended = step["text"].is_string();
        if step["usage"].is_object() {
            let event = json!({"event": "step_update", "step_update": {
                "conversation_id": conv_id, "step_index": step_index, "state":"DONE",
                "step_type":"agent_response", "usage":step["usage"]
            }});
            for key in ["input_tokens", "output_tokens", "thinking_tokens", "cache_read_tokens"] {
                spent[key] = json!(spent[key].as_u64().unwrap_or_default() + step["usage"][key].as_u64().unwrap_or(0));
            }
            line(event.clone());
            if step["duplicate"] == true {
                line(event);
            }
            step_index += 1;
        }
        if let Some(text) = step["text"].as_str() {
            if scenario["response_last"] == true {
                answer.clear();
            }
            if step["no_deltas"].as_bool() == Some(true) {
                answer.push_str(text);
            } else {
                let mid = text.char_indices().nth(text.chars().count() / 2).map(|(i, _)| i).unwrap_or(0);
                let (a, b) = text.split_at(mid);
                if !a.is_empty() {
                    line(json!({
                        "event": "step_update",
                        "step_update": {
                            "conversation_id": conv_id,
                            "step_index": step_index,
                            "state": "ACTIVE",
                            "step_type": "agent_response",
                            "text_delta": a,
                        }
                    }));
                }
                line(json!({
                    "event": "step_update",
                    "step_update": {
                        "conversation_id": conv_id,
                        "step_index": step_index,
                        "state": "DONE",
                        "step_type": "agent_response",
                        "text_delta": b,
                        "usage": step["done_usage"],
                    }
                }));
                step_index += 1;
                answer.push_str(text);
            }
        } else if step["echo"].as_bool() == Some(true) {
            let text: String = last_results.iter().map(|(n, r)| format!("{n}={r};")).collect();
            line(json!({
                "event": "step_update",
                "step_update": {
                    "conversation_id": conv_id,
                    "step_index": step_index,
                    "state": "DONE",
                    "step_type": "agent_response",
                    "text_delta": text,
                }
            }));
            step_index += 1;
            answer.push_str(&text);
        } else if let Some(calls) = step["tools"].as_array() {
            let Some((url, auth)) = &mcp else { return ExitCode::from(5) };
            last_results.clear();
            // Each call, as `(name, arguments, step index, id)`.
            let mut made = Vec::new();
            for call in calls {
                // A read beside the client's calls: `{"part_of": "a", "part": 2}`.
                let of = &kept[call["part_of"].as_str().unwrap_or_default()];
                made.push(if of.is_object() {
                    let arguments = json!({"result": of["result"], "part": call["part"]});
                    (of["tool"].as_str().unwrap_or_default().to_string(), arguments, step_index, next_id)
                } else {
                    let arguments = if call.get("arguments").is_some() { &call["arguments"] } else { &call["input"] };
                    (call["name"].as_str().unwrap_or("").to_string(), arguments.clone(), step_index, next_id)
                });
                step_index += 1;
                next_id += 1;
            }
            let event = |(name, arguments, index, _): &(String, Value, u64, u64), output: Option<&str>| {
                let tool_name = format!("mcp_app_{name}");
                let mut info = json!({"name": tool_name, "parameters": arguments});
                if let Some(output) = output {
                    info["output"] = json!(output);
                }
                json!({"event": "step_update", "step_update": {"conversation_id": conv_id, "step_index": index,
                    "state": if output.is_some() { "DONE" } else { "ACTIVE" }, "step_type": "tool",
                    "tool_name": tool_name, "tool_info": info}})
            };
            let ask = |(name, arguments, index, id): &(String, Value, u64, u64)| {
                let req = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
                    "_meta": {
                        "antigravity.google/conversation_id": conv_id,
                        "progressToken": format!("{conv_id}:{index}"),
                    },
                    "name": name, "arguments": arguments}});
                call_tool((url, auth), allowed(name), req)
            };
            checkpoint(step_index, &spent, &kept);
            let mut replies = Vec::new();
            if step["together"] == true {
                made.iter().for_each(|call| line(event(call, None)));
                std::thread::scope(|scope| {
                    let asked: Vec<_> = made.iter().map(|call| scope.spawn(|| ask(call))).collect();
                    replies.extend(asked.into_iter().map(|reply| reply.join().unwrap()));
                });
            }
            for (n, call) in made.iter().enumerate() {
                if step["together"] != true {
                    line(event(call, None));
                    replies.push(ask(call));
                }
                let (status, reply) = &replies[n];
                let given = shown(reply);
                line(event(call, Some(&given)));
                let is_error = reply["result"]["isError"] == true;
                let images = reply["result"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|part| part["type"] == "image")
                    .count();
                push(
                    &mut record["calls"],
                    json!({"name": call.0, "status": status, "text": given, "is_error": is_error, "given": given, "images": images}),
                );
                save(&fixtures, &record);
            }
            // The model reads on in a step of its own, when it has the results of all its calls.
            let first = record["calls"].as_array().map_or(0, Vec::len) - made.len();
            for (n, call) in calls.iter().enumerate() {
                let given = shown(&replies[n].1);
                let mut text = given.clone();
                if let Some(parts) = asks_for_parts(&given) {
                    text = body(&given).to_string();
                    if let Some(key) = call["keep"].as_str() {
                        kept[key] = parts;
                    } else {
                        line(silent_step(&conv_id, &mut step_index));
                        for part in 2..=parts["count"].as_u64().unwrap_or_default() {
                            let (_, more) = read_part(
                                (url, auth, allowed(parts["tool"].as_str().unwrap_or_default())),
                                &conv_id,
                                &mut next_id,
                                &mut step_index,
                                (&parts, part),
                                &mut line,
                            );
                            text.push_str(body(&more));
                            push(&mut record["parts"], json!({"tool": parts["tool"], "text": more}));
                        }
                    }
                }
                record["calls"][first + n]["text"] = json!(text);
                save(&fixtures, &record);
                let name = &made[n].0;
                let failed = replies[n].1["result"]["isError"] == true;
                last_results.push((if failed { format!("{name}!") } else { name.clone() }, text));
            }
        } else if let Some(ms) = step["delay_ms"].as_u64() {
            std::thread::sleep(Duration::from_millis(ms));
        } else if step["read_input"] == true {
            let Some((url, auth)) = &mcp else { return ExitCode::from(5) };
            if let Some(parts) = prompt.lines().find_map(asks_for_parts) {
                line(silent_step(&conv_id, &mut step_index));
                let (_, text) = read_part(
                    (url, auth, allowed(parts["tool"].as_str().unwrap_or_default())),
                    &conv_id,
                    &mut next_id,
                    &mut step_index,
                    (&parts, 2),
                    &mut line,
                );
                push(&mut record["parts"], json!({"tool":parts["tool"],"text":text}));
                save(&fixtures, &record);
            }
        } else if let Some(reads) = step["read"].as_array() {
            let Some((url, auth)) = &mcp else { return ExitCode::from(5) };
            last_results.clear();
            for _ in 0..step["times"].as_u64().unwrap_or(1) {
                for read in reads {
                    let key = read[0].as_str().unwrap_or_default();
                    let unknown = json!({"tool": "read_result_part", "result": "unknown", "count": 1});
                    let parts = if kept[key].is_object() { kept[key].clone() } else { unknown };
                    let numbers = match read[1].as_u64() {
                        Some(number) => number..=number,
                        None => 2..=parts["count"].as_u64().unwrap_or_default(),
                    };
                    for part in numbers {
                        let (is_error, text) = read_part(
                            (url, auth, allowed(parts["tool"].as_str().unwrap_or_default())),
                            &conv_id,
                            &mut next_id,
                            &mut step_index,
                            (&parts, part),
                            &mut line,
                        );
                        push(&mut record["parts"], json!({"tool": parts["tool"], "text": text}));
                        save(&fixtures, &record);
                        last_results.push(if is_error {
                            (format!("{key}{part}!"), text)
                        } else {
                            (format!("{key}{part}"), body(&text).to_string())
                        });
                        std::thread::sleep(Duration::from_millis(step["pause_ms"].as_u64().unwrap_or_default()));
                    }
                }
            }
        } else if let Some(words) = step["error"].as_str() {
            line(json!({
                "event": "result",
                "result": {
                    "conversation_id": conv_id,
                    "status": "ERROR",
                    "response": "",
                    "error": words,
                    "usage": {"input_tokens": 0, "output_tokens": 0, "thinking_tokens": 0, "cache_read_tokens": 0, "total_tokens": 0}
                }
            }));
            return ExitCode::from(1);
        } else if let Some(code) = step["exit"].as_u64() {
            return ExitCode::from(u8::try_from(code).unwrap_or(1));
        }
    }

    for (key, amount) in
        [("input_tokens", 420), ("output_tokens", 110), ("thinking_tokens", 70), ("cache_read_tokens", 300)]
    {
        let increment = scenario["usage"][key].as_u64().unwrap_or(amount);
        usage[key] = json!(usage[key].as_u64().unwrap_or_default() + increment);
    }
    checkpoint(step_index, &usage, &kept);
    std::fs::remove_file(&wal).unwrap();
    std::fs::remove_file(&shm).unwrap();
    line(json!({
        "event": "result",
        "result": {
            "conversation_id": conv_id,
            "status": "SUCCESS",
            "response": answer,
            "num_turns": if resume.is_some() {2} else {1},
            "usage": usage
        }
    }));
    ExitCode::SUCCESS
}

/// What the model sees of a tool's result.
fn shown(reply: &Value) -> String {
    const WHOLE: usize = 10_240;
    const END: usize = 4_948;
    const ERROR: usize = 49_115;
    let text = reply["result"]["content"][0]["text"].as_str().unwrap_or("");
    let is_error = reply["result"]["isError"] == true;
    if text.len() <= if is_error { ERROR } else { WHOLE } {
        return text.to_string();
    }
    if is_error {
        let head = text.floor_char_boundary(ERROR);
        return format!("{}<truncated {} bytes>", &text[..head], text.len() - head);
    }
    let (head, tail) = (text.floor_char_boundary(END), text.ceil_char_boundary(text.len() - END));
    format!(
        "The tool's output was truncated due to being too long. You can find the full output in a file at \
         file:///fake.\nHere is a preview with the middle of the output truncated:\n{}\n<truncated {} of {} \
         bytes from the middle of the output>\n{}",
        &text[..head],
        tail - head,
        text.len(),
        &text[tail..]
    )
}

/// How to read the other parts of a result given in parts, as its first line says.
fn asks_for_parts(text: &str) -> Option<Value> {
    let note = text.strip_prefix("[Part 1 of ")?.lines().next()?;
    let count: u64 = note.split(' ').next()?.parse().ok()?;
    let (tool, rest) = note.split_once(" with the tool ")?.1.split_once(" (result \"")?;
    let id = rest.split('"').next()?;
    Some(json!({"tool": tool, "result": id, "count": count}))
}

/// A part without the line above it.
fn body(part: &str) -> &str {
    part.split_once('\n').map(|(_, body)| body).unwrap_or_default()
}

fn push(list: &mut Value, item: Value) {
    if let Some(list) = list.as_array_mut() {
        list.push(item);
    }
}

/// One read as a tool step of its own: whether it failed, and what the model sees.
fn read_part(
    (url, auth, allowed): (&str, &str, bool),
    conv_id: &str,
    next_id: &mut u64,
    step_index: &mut u64,
    (parts, part): (&Value, u64),
    line: &mut impl FnMut(Value),
) -> (bool, String) {
    let arguments = json!({"result": parts["result"], "part": part});
    let name = format!("mcp_app_{}", parts["tool"].as_str().unwrap_or_default());
    let step = |state: &str, info: Value| {
        json!({"event": "step_update", "step_update": {"conversation_id": conv_id, "step_index": *step_index,
            "state": state, "step_type": "tool", "tool_name": name, "tool_info": info}})
    };
    line(step("ACTIVE", json!({"name": name, "parameters": arguments})));
    let req = json!({"jsonrpc": "2.0", "id": *next_id, "method": "tools/call",
        "params": {"name": parts["tool"], "arguments": arguments}});
    let reply = call_tool((url, auth), allowed, req).1;
    let text = shown(&reply);
    line(step("DONE", json!({"name": name, "parameters": arguments, "output": text})));
    *next_id += 1;
    *step_index += 1;
    (reply["result"]["isError"] == true, text)
}

/// The end of a model step that gave no text.
fn silent_step(conv_id: &str, step_index: &mut u64) -> Value {
    *step_index += 1;
    json!({"event": "step_update", "step_update": {"conversation_id": conv_id, "step_index": *step_index - 1,
        "state": "DONE", "step_type": "agent_response"}})
}

fn call_tool((url, auth): (&str, &str), allowed: bool, req: Value) -> (u16, Value) {
    if allowed {
        return rpc(url, auth, req);
    }
    (0, json!({"result": {"isError": true, "content": [{"type": "text", "text": "agy: tool not available"}]}}))
}

fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a String> {
    args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1))
}

fn save(dir: &Path, record: &Value) {
    // The OS can reuse a PID between short CLI runs. Keep both records, and keep updating
    // the same one while a process is still running.
    static STEM: OnceLock<String> = OnceLock::new();
    let stem =
        STEM.get_or_init(|| format!("run-{}-{}", std::process::id(), model_gateway::secret::random_hex(8).unwrap()));
    let path = dir.join(format!("{stem}.json"));
    let tmp = dir.join(format!("{stem}.tmp"));
    if std::fs::write(&tmp, record.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn handshake(url: &str, auth: &str) -> Vec<u16> {
    let discover = json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {}});
    let init = json!({"jsonrpc": "2.0", "id": 2, "method": "initialize", "params": {
        "protocolVersion": "2025-11-25", "capabilities": {},
        "clientInfo": {"name": "antigravity-client", "version": "v1.0.0"}}});
    let notif = json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}});
    vec![rpc(url, auth, discover).0, rpc(url, auth, init).0, rpc(url, auth, notif).0]
}

fn rpc(url: &str, auth: &str, body: Value) -> (u16, Value) {
    let (status, body) = http(url, auth, body.to_string());
    (status, serde_json::from_str(&body).unwrap_or(Value::Null))
}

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
