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
        Self::start(Command::new(program), env)
    }

    fn start(mut cmd: Command, env: &[(&str, String)]) -> Self {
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

#[test]
fn opencode_mcp_filters_discovery_and_dispatch_and_reloads_host_names() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let file = dir.join("workers.json");
    let raw = json!({"default":"native","workers":{
        "native":{"runs":"opencode","agent":"native"},
        "review":{"runs":"codex","model":"gpt"},
        "cc-fast":{"runs":"claude","model":"haiku"}
    }})
    .to_string();
    fs::write(&file, &raw).unwrap();
    let mut cmd = Command::new(rust_bridge_bin());
    cmd.env_clear()
        .current_dir(dir)
        .args(["--opencode-mcp", "cc-fast"]);
    for key in ["SystemRoot", "WINDIR", "COMSPEC"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    for key in [
        "HOME",
        "USERPROFILE",
        "WORKERS_HOME",
        "WORKERS_STATE_DIR",
        "OPENCODE_CONFIG_DIR",
        "PATH",
        "TEMP",
        "TMP",
        "TMPDIR",
    ] {
        cmd.env(key, dir);
    }
    cmd.env("WORKERS_STATE_DIR", dir.join("private-state"));
    cmd.env("WORKERS_ALLOW_ANY", "1").env("OPENCODE_EXE", &file);
    let mut client = McpClient::start(cmd, &[]);
    let schema = |client: &mut McpClient| {
        let reply = client.rpc("tools/list", json!({}));
        let run = reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "run")
            .unwrap();
        run["inputSchema"]["properties"]["worker"].clone()
    };
    let worker = schema(&mut client);
    assert_eq!(
        worker["enum"],
        json!(["oc-native", "codex-review", "cc-fast"])
    );
    assert!(worker["description"]
        .as_str()
        .unwrap()
        .contains("default cc-fast"));
    for name in ["native", "review"] {
        let (text, err) = client.call_tool("run", json!({"worker":name,"prompt":"test"}));
        assert!(err && text.contains("unknown worker"), "{text}");
    }
    let host = dir.join("opencode.jsonc");
    fs::write(&host, r#"{"agents":{"native":{}}}"#).unwrap();
    assert_eq!(schema(&mut client), worker);
    // A change is seen by the file's time, in milliseconds.
    std::thread::sleep(std::time::Duration::from_millis(30));
    fs::write(&host, "// clash\n{\"agents\":{\"codex-review\":{}}}").unwrap();
    assert_eq!(schema(&mut client)["enum"], json!([]));
    fs::remove_file(host).unwrap();
    assert_eq!(schema(&mut client), worker);
    let (list, err) = client.call_tool("list", json!({}));
    assert!(!err && list.contains("codex-review"), "{list}");
    assert!(!list.contains("Sessions still busy"), "{list}");
    assert_eq!(fs::read_to_string(file).unwrap(), raw);
    assert!(!dir.join("job-service").exists());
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
  const session = randomUUID();
  const emit = (event, data) => out({
    event,
    [event]: { ...(event === "init" ? {} : { conversation_id: session }), ...data },
    ...(event === "init" ? { conversation_id: session } : {}),
  });
  emit("init", { cwd: process.cwd() });
  for await (const line of createInterface({ input: process.stdin })) {
    const frame = JSON.parse(line);
    const text = frame.message?.content || "";
    if (text.includes("HOLD")) {
      await new Promise(resolve => setTimeout(resolve, 1500));
    }
    emit("result", { status: "SUCCESS", response: "OK", usage: { total_tokens: 10, thinking_tokens: 0 } });
  }
}
"#;

fn read_job_state(state_dir: &Path, job_id: &str) -> Value {
    let raw = fs::read_to_string(state_dir.join(format!("{job_id}.json"))).unwrap();
    serde_json::from_str(&raw).unwrap()
}

#[test]
fn saves_known_default_efforts_and_displays_them_in_list() {
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("state");
    let fake_dir = tmp.path().join("fake");
    let bin_dir = tmp.path().join("bin");
    let codex_home = tmp.path().join("codex-home");
    create_private_state(&state_dir);
    fs::create_dir_all(&fake_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&codex_home).unwrap();

    fs::write(
        codex_home.join("models_cache.json"),
        serde_json::to_string_pretty(&json!({
            "models": [
                { "slug": "gpt-6.3-astra", "default_reasoning_level": "medium", "context_window": 272000 },
                { "slug": "gpt-6.2-sol", "default_reasoning_level": "low", "context_window": 500000 }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(codex_home.join("config.toml"), "model = \"gpt-6.2-sol\"\n").unwrap();

    let node = find_node();
    let fake_agy_exe = bin_dir.join(if cfg!(windows) { "agy.exe" } else { "agy" });
    if fs::hard_link(&node, &fake_agy_exe).is_err() {
        fs::copy(&node, &fake_agy_exe).unwrap();
    }
    let script_path = fake_dir.join("fake-agy-effort.mjs");
    fs::write(&script_path, FAKE_AGY_SCRIPT).unwrap();

    // Non-existent executables for codex/claude are fine: state is saved synchronously when queued
    // before the runner spawns, and we inspect both live `list` (queued/running) and state JSON.
    let workers_file = tmp.path().join("workers.json");
    fs::write(
        &workers_file,
        serde_json::to_string_pretty(&json!({
            "default": "agy-neon",
            "workers": {
                "agy-neon": { "runs": "antigravity", "model": "gemini-4-neon" },
                "agy-other": { "runs": "antigravity", "model": "gemini-4-hydrogen" },
                "agy-suffix": { "runs": "antigravity", "model": "gemini-4-neon-low" },
                "cx-named": { "runs": "codex", "model": "gpt-6.3-astra" },
                "cx-def": { "runs": "codex" },
                "cx-explicit": { "runs": "codex", "model": "gpt-6.3-astra", "effort": "high" },
                "cc": { "runs": "claude", "model": "sonnet" }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // Concurrency = 1 so the first holding job keeps subsequent jobs queued while we inspect `list`.
    let env = vec![
        (
            "WORKERS_STATE_DIR",
            state_dir.to_string_lossy().into_owned(),
        ),
        ("WORKERS_HOME", tmp.path().to_string_lossy().into_owned()),
        ("WORKERS_FILE", workers_file.to_string_lossy().into_owned()),
        (
            "WORKERS_CLAUDE_FILE",
            tmp.path()
                .join("no-legacy.json")
                .to_string_lossy()
                .into_owned(),
        ),
        ("CODEX_HOME", codex_home.to_string_lossy().into_owned()),
        ("WORKERS_ALLOW_ANY", "0".into()),
        ("WORKERS_MAX_CONCURRENT", "1".into()),
        ("WORKERS_CLAUDE", "1".into()),
        ("WORKERS_CODEX", "1".into()),
        (
            "CLAUDE_EXE",
            tmp.path()
                .join("no-claude.exe")
                .to_string_lossy()
                .into_owned(),
        ),
        (
            "CODEX_EXE",
            tmp.path()
                .join("no-codex.exe")
                .to_string_lossy()
                .into_owned(),
        ),
        ("AGY_EXE", fake_agy_exe.to_string_lossy().into_owned()),
        ("FAKE_AGY_NODE", fake_agy_exe.to_string_lossy().into_owned()),
        ("FAKE_DIR", fake_dir.to_string_lossy().into_owned()),
        (
            "NODE_OPTIONS",
            format!("--import {}", file_url(&script_path)),
        ),
        (
            "OPENCODE_EXE",
            tmp.path()
                .join("no-opencode.exe")
                .to_string_lossy()
                .into_owned(),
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
            "clientInfo": { "name": "default-effort-test", "version": "1.0" }
        }),
    );

    let j_agy_neon = client.run_job(json!({ "worker": "agy-neon", "prompt": "HOLD" }));
    let j_agy_other = client.run_job(json!({ "worker": "agy-other", "prompt": "quick" }));
    let j_agy_suffix = client.run_job(json!({ "worker": "agy-suffix", "prompt": "quick" }));
    let j_cx_named = client.run_job(json!({ "worker": "cx-named", "prompt": "quick" }));
    let j_cx_def = client.run_job(json!({ "worker": "cx-def", "prompt": "quick" }));
    let j_cx_explicit = client.run_job(json!({ "worker": "cx-explicit", "prompt": "quick" }));
    let j_cc = client.run_job(json!({ "worker": "cc", "prompt": "quick" }));

    // Check `list` shows "(default)" only for jobs using inferred defaults.
    let (list_text, list_err) = client.call_tool("list", json!({}));
    assert!(!list_err, "list failed: {list_text}");
    assert!(
        list_text.contains("antigravity/gemini-4-neon high (default)"),
        "expected default effort for agy-neon in list:\n{list_text}"
    );
    assert!(
        list_text.contains("antigravity/gemini-4-hydrogen medium (default)"),
        "expected default effort for agy-other in list:\n{list_text}"
    );
    assert!(
        list_text.contains("antigravity/gemini-4-neon-low low ·"),
        "expected non-default suffix effort for agy-suffix in list:\n{list_text}"
    );
    assert!(
        list_text.contains("codex/gpt-6.3-astra medium (default)"),
        "expected default effort for cx-named in list:\n{list_text}"
    );
    assert!(
        list_text.contains("codex/default low (default)"),
        "expected default effort for cx-def in list:\n{list_text}"
    );
    assert!(
        list_text.contains("codex/gpt-6.3-astra high ·"),
        "expected explicit effort without (default) for cx-explicit in list:\n{list_text}"
    );
    assert!(
        list_text.contains("claude-code/sonnet ·"),
        "expected no effort for claude-code/sonnet in list:\n{list_text}"
    );

    // Check state JSON fields for every job.
    let s_agy_neon = read_job_state(&state_dir, &j_agy_neon);
    assert_eq!(s_agy_neon["effort"], "high");
    assert_eq!(s_agy_neon["effortDefault"], true);

    let s_agy_other = read_job_state(&state_dir, &j_agy_other);
    assert_eq!(s_agy_other["effort"], "medium");
    assert_eq!(s_agy_other["effortDefault"], true);

    let s_agy_suffix = read_job_state(&state_dir, &j_agy_suffix);
    assert_eq!(s_agy_suffix["effort"], "low");
    assert!(s_agy_suffix.get("effortDefault").is_none());

    let s_cx_named = read_job_state(&state_dir, &j_cx_named);
    assert_eq!(s_cx_named["effort"], "medium");
    assert_eq!(s_cx_named["effortDefault"], true);

    let s_cx_def = read_job_state(&state_dir, &j_cx_def);
    assert_eq!(s_cx_def["effort"], "low");
    assert_eq!(s_cx_def["effortDefault"], true);

    let s_cx_explicit = read_job_state(&state_dir, &j_cx_explicit);
    assert_eq!(s_cx_explicit["effort"], "high");
    assert!(s_cx_explicit.get("effortDefault").is_none());

    let s_cc = read_job_state(&state_dir, &j_cc);
    assert!(s_cc.get("effort").is_none());
    assert!(s_cc.get("effortDefault").is_none());

    // Cancel queued dummy jobs and wait for agy-neon to finish cleanly so we can verify CLI args
    // did not receive an injected `--effort` flag.
    for j in [
        &j_agy_other,
        &j_agy_suffix,
        &j_cx_named,
        &j_cx_def,
        &j_cx_explicit,
        &j_cc,
    ] {
        let _ = client.call_tool("cancel", json!({ "job": j }));
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (res, is_err) = client.call_tool("result", json!({ "job": j_agy_neon }));
        if !is_err && res.starts_with("OK") {
            break;
        }
        assert!(Instant::now() < deadline, "agy-neon did not finish: {res}");
        thread::sleep(Duration::from_millis(50));
    }
    let agy_log = fs::read_to_string(fake_dir.join("agy.log")).unwrap_or_default();
    let run_call = agy_log
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| {
            v["args"]
                .as_array()
                .is_some_and(|a| a.iter().any(|x| x == "--print="))
        })
        .expect("agy run invocation in log");
    let args = run_call["args"].as_array().unwrap();
    assert!(
        !args.iter().any(|a| a == "--effort"),
        "default effort must not inject --effort into CLI args: {args:?}"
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
