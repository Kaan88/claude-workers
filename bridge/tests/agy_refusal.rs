use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    fn spawn(program: &Path, env: &[(&str, String)]) -> Self {
        let mut cmd = Command::new(program);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn workers-bridge");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{req}").expect("write request");
        self.stdin.flush().expect("flush");
        loop {
            let mut line = String::new();
            let n = self.stdout.read_line(&mut line).expect("read response");
            assert!(n > 0, "bridge exited before answering {method}");
            let trimmed = line.trim();
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                if v.get("id").and_then(Value::as_u64) == Some(id) {
                    return v;
                }
            }
        }
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> (String, bool) {
        let res = self.rpc(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        let result = &res["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let is_error = result["isError"].as_bool().unwrap_or(false);
        (text, is_error)
    }

    fn run_job(&mut self, arguments: Value) -> String {
        let (text, is_err) = self.call_tool("run", arguments);
        assert!(!is_err, "run failed: {text}");
        text.strip_prefix("started ")
            .and_then(|s| s.split([' ', ',']).next())
            .expect("job id in start reply")
            .to_string()
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn rust_bridge_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_workers-bridge"))
}

fn find_node() -> PathBuf {
    let probe = Command::new("node")
        .args(["-e", "process.stdout.write(process.execPath)"])
        .output()
        .expect("node must be on PATH");
    assert!(probe.status.success());
    PathBuf::from(String::from_utf8(probe.stdout).expect("utf8"))
}

fn file_url(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

const FAKE_AGY_SCRIPT: &str = r#"
import { randomUUID } from "node:crypto";
import { appendFileSync } from "node:fs";
import { basename, join } from "node:path";
import { createInterface } from "node:readline";

const isAgy = /^agy(?:\.exe)?$/i.test(basename(process.execPath));
if (isAgy) {
  const args = process.argv.slice(1);
  if (["models", "usage"].includes(basename(args[0] || ""))) args[0] = basename(args[0]);
  await main(args);
  await new Promise(resolve => process.stdout.write("", resolve));
  process.exit(process.exitCode || 0);
}

async function main(args) {
  const out = (frame) => process.stdout.write(JSON.stringify(frame) + "\n");
  const log = (event) => appendFileSync(join(process.env.FAKE_DIR, "agy.log"), JSON.stringify(event) + "\n");
  log({ args });
  if (args[0] === "usage") {
    return out({
      command: {
        data: {
          groups: [
            { name: "Gemini Models", buckets: [{ id: "gemini-weekly", window: "weekly", remaining_fraction: 0.9, reset_time: "2099-12-20T00:00:00Z" }] },
          ],
        },
      },
    });
  }
  const option = flag => args.includes(flag) ? args[args.indexOf(flag) + 1] : undefined;
  const session = option("--conversation") || randomUUID();
  const emit = (event, data) => out({
    event,
    [event]: { ...(event === "init" ? {} : { conversation_id: session }), ...data },
    ...(event === "init" ? { conversation_id: session } : {}),
  });
  let turn = 0;
  let repeatDeny = false;
  let denyName = "git push";
  let slowFirst = false;
  let staleDeny = false;

  emit("init", { cwd: process.cwd(), model: option("--model"), permission_mode: option("--mode") || "request-review" });

  for await (const line of createInterface({ input: process.stdin })) {
    const frame = JSON.parse(line);
    const text = frame.message?.content || "";
    log({ frame, session });
    turn++;
    if (text.includes("FAKE:slow-deny-once")) {
      slowFirst = true;
    }
    if (text.includes("FAKE:repeat-deny")) {
      repeatDeny = true;
    }
    if (text.includes("FAKE:ro-deny")) {
      denyName = "Bash";
    }
    if (text.includes("FAKE:real-error")) {
      emit("result", { status: "ERROR", response: "", error: { message: "model backend failed" } });
      continue;
    }
    if (slowFirst && turn === 1) {
      emit("step_update", {
        step_index: turn,
        step_type: "tool",
        state: "ACTIVE",
        tool_name: "run_command",
        tool_info: { name: "run_command", parameters: { CommandLine: "git push origin main" } },
      });
      await new Promise(resolve => setTimeout(resolve, 600));
      emit("result", {
        status: "SUCCESS",
        response: "",
        denied_actions: [{ action: "command", display_name: "git push" }],
        usage: { total_tokens: 100, thinking_tokens: 10 },
      });
      continue;
    }
    if (text.includes("FAKE:deny-once") && turn === 1) {
      emit("result", {
        status: "SUCCESS",
        response: "",
        denied_actions: [{ action: "command", display_name: "git push" }],
        usage: { total_tokens: 100, thinking_tokens: 10 },
      });
      continue;
    }
    if (text.includes("FAKE:ro-deny") && turn === 1) {
      emit("result", {
        status: "SUCCESS",
        response: "",
        denied_actions: [{ action: "command", display_name: denyName }],
        usage: { total_tokens: 100, thinking_tokens: 10 },
      });
      continue;
    }
    if (text.includes("FAKE:stale-deny")) {
      staleDeny = true;
    }
    if (staleDeny && turn === 1) {
      emit("result", {
        status: "SUCCESS",
        response: "",
        denied_actions: [{ action: "command", display_name: "Bash" }],
        usage: { total_tokens: 100, thinking_tokens: 10 },
      });
      continue;
    }
    if (staleDeny) {
      // Real Antigravity lists the conversation's earlier refusals on every later result.
      emit("result", {
        status: "SUCCESS",
        response: "FULL REPORT",
        denied_actions: [{ action: "command", display_name: "Bash" }],
        usage: { total_tokens: turn * 100, thinking_tokens: turn * 10 },
      });
      continue;
    }
    if (repeatDeny) {
      emit("result", {
        status: "SUCCESS",
        response: "",
        denied_actions: [{ action: "command", display_name: "git push" }],
        usage: { total_tokens: turn * 100, thinking_tokens: turn * 10 },
      });
      continue;
    }
    const answer = text.startsWith("The bridge refused")
      ? "Continued without refused command"
      : text.includes("STEER_NOTE")
        ? "Handled steering message"
        : "OK";
    emit("step_update", { step_index: turn, step_type: "agent_response", state: "DONE", text_delta: answer });
    emit("result", {
      status: "SUCCESS",
      response: answer,
      usage: { total_tokens: turn * 100, thinking_tokens: turn * 10 },
    });
  }
}
"#;

fn setup_agy_bridge(tmp: &Path) -> (McpClient, PathBuf, PathBuf) {
    let state_dir = tmp.join("state");
    let fake_dir = tmp.join("fake");
    let bin_dir = tmp.join("bin");
    create_private_state(&state_dir);
    fs::create_dir_all(&fake_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();

    let node = find_node();
    let fake_agy_exe = bin_dir.join(if cfg!(windows) { "agy.exe" } else { "agy" });
    if fs::hard_link(&node, &fake_agy_exe).is_err() {
        fs::copy(&node, &fake_agy_exe).unwrap();
    }
    let script_path = fake_dir.join("fake-agy-refusal.mjs");
    fs::write(&script_path, FAKE_AGY_SCRIPT).unwrap();

    let workers_file = tmp.join("workers.json");
    fs::write(
        &workers_file,
        serde_json::to_string_pretty(&json!({
            "default": "agy",
            "workers": {
                "agy": { "runs": "antigravity", "model": "gemini-4-neon" }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let env = vec![
        (
            "WORKERS_STATE_DIR",
            state_dir.to_string_lossy().into_owned(),
        ),
        ("WORKERS_HOME", tmp.to_string_lossy().into_owned()),
        ("WORKERS_FILE", workers_file.to_string_lossy().into_owned()),
        (
            "WORKERS_CLAUDE_FILE",
            tmp.join("no-legacy.json").to_string_lossy().into_owned(),
        ),
        ("WORKERS_ALLOW_ANY", "0".into()),
        ("WORKERS_CLAUDE", "0".into()),
        ("WORKERS_CODEX", "0".into()),
        ("AGY_EXE", fake_agy_exe.to_string_lossy().into_owned()),
        ("FAKE_AGY_NODE", fake_agy_exe.to_string_lossy().into_owned()),
        ("FAKE_DIR", fake_dir.to_string_lossy().into_owned()),
        (
            "NODE_OPTIONS",
            format!("--import {}", file_url(&script_path)),
        ),
        (
            "OPENCODE_EXE",
            tmp.join("no-opencode.exe").to_string_lossy().into_owned(),
        ),
        ("WORKERS_NO_MAIN", String::new()),
        ("WORKERS_INSIDE_WORKER", String::new()),
    ];

    let mut client = McpClient::spawn(&rust_bridge_bin(), &env);
    client.rpc(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "agy-refusal-test", "version": "1.0" }
        }),
    );
    (client, state_dir, fake_dir)
}

fn read_agy_log(fake_dir: &Path) -> Vec<Value> {
    let raw = fs::read_to_string(fake_dir.join("agy.log")).unwrap_or_default();
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid log json"))
        .collect()
}

fn read_job_state(state_dir: &Path, job_id: &str) -> Value {
    let raw = fs::read_to_string(state_dir.join(format!("{job_id}.json"))).unwrap();
    serde_json::from_str(&raw).unwrap()
}

#[test]
fn agy_edit_job_resumes_after_refusal_and_stops_after_four() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut client, state_dir, fake_dir) = setup_agy_bridge(tmp.path());

    // 1. Edit job with one refusal resumes with edit-mode text, succeeds, and lists refused command.
    let job_once = client.run_job(json!({
        "prompt": "FAKE:deny-once",
        "worker": "agy",
        "allow_edits": true
    }));
    let (reply_once, err_once) = client.call_tool("result", json!({ "job": job_once }));
    assert!(
        !err_once,
        "expected success after one refusal: {reply_once}"
    );
    assert!(
        reply_once.starts_with("Continued without refused command"),
        "unexpected reply: {reply_once}"
    );
    assert!(
        reply_once.contains("Refused commands: git push"),
        "expected refused commands line: {reply_once}"
    );
    let st_once = read_job_state(&state_dir, &job_once);
    assert_eq!(st_once["status"], "done");
    assert_eq!(st_once["ok"], true);

    let log_after_once = read_agy_log(&fake_dir);
    assert!(
        log_after_once.iter().any(|row| {
            row["args"]
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v == "auto"))
        }),
        "expected --mode auto in edit job"
    );
    let edit_resumes: Vec<&str> = log_after_once
        .iter()
        .filter_map(|row| row["frame"]["message"]["content"].as_str())
        .filter(|c| {
            c.starts_with(
                "The bridge refused \"git push\": these commands are not allowed in worker jobs.",
            )
        })
        .collect();
    assert_eq!(edit_resumes.len(), 1, "expected 1 edit-mode resume");

    // 2. Edit job with four refusals resumes 3 times, stops, and marks the job failed.
    let job_four = client.run_job(json!({
        "prompt": "FAKE:repeat-deny",
        "worker": "agy",
        "allow_edits": true
    }));
    let (reply_four, err_four) = client.call_tool("result", json!({ "job": job_four }));
    assert!(err_four, "expected failure after 4 refusals: {reply_four}");
    assert!(
        reply_four.contains("Antigravity stopped on refused commands."),
        "expected stopped message: {reply_four}"
    );
    assert!(
        reply_four.contains("Refused commands: git push"),
        "expected refused commands line on failure: {reply_four}"
    );
    let st_four = read_job_state(&state_dir, &job_four);
    assert_eq!(st_four["status"], "failed");
    assert_eq!(st_four["ok"], false);

    let log_after_four = read_agy_log(&fake_dir);
    let all_edit_resumes: Vec<&str> = log_after_four
        .iter()
        .filter_map(|row| row["frame"]["message"]["content"].as_str())
        .filter(|c| {
            c.starts_with(
                "The bridge refused \"git push\": these commands are not allowed in worker jobs.",
            )
        })
        .collect();
    assert_eq!(
        all_edit_resumes.len(),
        4,
        "expected 1 resume from first job + 3 resumes from second job"
    );

    // 3. Read-only job keeps the read-only text and still lists refused commands.
    let job_ro = client.run_job(json!({
        "prompt": "FAKE:ro-deny",
        "worker": "agy"
    }));
    let (reply_ro, err_ro) = client.call_tool("result", json!({ "job": job_ro }));
    assert!(!err_ro, "expected read-only success: {reply_ro}");
    assert!(
        reply_ro.contains("Refused commands: Bash"),
        "expected refused commands line in read-only reply: {reply_ro}"
    );
    let log_after_ro = read_agy_log(&fake_dir);
    assert!(
        log_after_ro.iter().any(|row| {
            row["frame"]["message"]["content"]
                .as_str()
                .is_some_and(|c| {
                    c.starts_with("The bridge refused \"Bash\": this is a READ-ONLY job;")
                })
        }),
        "expected read-only continuation text"
    );

    // 3b. Antigravity repeats an answered refusal on the final report: the report is the reply.
    let job_stale = client.run_job(json!({
        "prompt": "FAKE:stale-deny",
        "worker": "agy"
    }));
    let (reply_stale, err_stale) = client.call_tool("result", json!({ "job": job_stale }));
    assert!(
        !err_stale,
        "expected the report after a repeated refusal: {reply_stale}"
    );
    assert!(
        reply_stale.contains("FULL REPORT"),
        "expected the report: {reply_stale}"
    );
    assert!(
        reply_stale.contains("Refused commands: Bash"),
        "expected refused commands line: {reply_stale}"
    );
    let log_stale = read_agy_log(&fake_dir);
    let stale_session = log_stale
        .iter()
        .find(|row| {
            row["frame"]["message"]["content"]
                .as_str()
                .is_some_and(|c| c.contains("FAKE:stale-deny"))
        })
        .map(|row| row["session"].clone())
        .expect("stale job in the fake's log");
    let stale_turns: Vec<&str> = log_stale
        .iter()
        .filter(|row| row["session"] == stale_session)
        .filter_map(|row| row["frame"]["message"]["content"].as_str())
        .collect();
    assert_eq!(
        stale_turns.len(),
        2,
        "expected one continuation only: {stale_turns:?}"
    );

    // 4. Genuine non-SUCCESS status without denied_actions still fails without resuming.
    let job_err = client.run_job(json!({
        "prompt": "FAKE:real-error",
        "worker": "agy",
        "allow_edits": true
    }));
    let (reply_err, err_flag) = client.call_tool("result", json!({ "job": job_err }));
    assert!(err_flag, "expected real error to fail: {reply_err}");
    assert!(
        reply_err.contains("model backend failed"),
        "expected error message: {reply_err}"
    );
    assert!(
        !reply_err.contains("Refused commands:"),
        "did not expect refused commands line on non-refusal error: {reply_err}"
    );

    // 5. Pending steering message during an edit-mode refusal resume is delivered cleanly.
    let job_steer = client.run_job(json!({
        "prompt": "FAKE:slow-deny-once",
        "worker": "agy",
        "allow_edits": true
    }));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (peek, _) = client.call_tool("result", json!({ "job": job_steer, "wait_seconds": 0 }));
        if peek.contains("run_command") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for tool call: {peek}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    let (msg_reply, msg_err) =
        client.call_tool("message", json!({ "job": job_steer, "text": "STEER_NOTE" }));
    assert!(!msg_err, "message failed: {msg_reply}");
    let (reply_steer, err_steer) = client.call_tool("result", json!({ "job": job_steer }));
    assert!(!err_steer, "steered job failed: {reply_steer}");
    assert!(
        reply_steer.contains("Handled steering message"),
        "reply: {reply_steer}"
    );
    assert!(
        reply_steer.contains("Continued without refused command"),
        "reply: {reply_steer}"
    );
    assert!(
        reply_steer.contains("Refused commands: git push"),
        "reply: {reply_steer}"
    );
    assert!(
        reply_steer.contains("messages: 1 delivered, 0 pending"),
        "reply: {reply_steer}"
    );
}

fn create_private_state(path: &std::path::Path) {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(path).unwrap();
}
