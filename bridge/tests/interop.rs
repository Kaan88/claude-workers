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
    fn spawn(program: &Path, args: &[&str], env: &[(&str, String)]) -> Self {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn MCP bridge");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn rpc_raw(&mut self, method: &str, params: Value) -> String {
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
            let trimmed = line.trim().to_string();
            if let Ok(v) = serde_json::from_str::<Value>(&trimmed) {
                if v.get("id").and_then(Value::as_u64) == Some(id) {
                    return trimmed;
                }
            }
        }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let raw = self.rpc_raw(method, params);
        serde_json::from_str(&raw).expect("valid json")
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
}

impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn rust_bridge_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_workers-bridge"))
}

fn find_node() -> PathBuf {
    let probe = Command::new("node")
        .args(["-e", "process.stdout.write(process.execPath)"])
        .output()
        .expect("node must be on PATH for interop tests");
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

/// The Rust bridge has its own version (5.x) while server.mjs stays at 4.x as the reference;
/// everything else in a response must still be byte-identical.
fn without_server_version(raw: String) -> String {
    let marker = "\"name\":\"claude-workers\",\"version\":\"";
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw.as_str();
    while let Some(at) = rest.find(marker) {
        let start = at + marker.len();
        out.push_str(&rest[..start]);
        let end = rest[start..].find('"').map_or(rest.len(), |e| start + e);
        out.push_str("<version>");
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

#[test]
fn initialize_and_tools_list_are_byte_identical_to_node() {
    let dir = tempfile::tempdir().unwrap();
    let root = repo_root();
    let node = find_node();
    let server_mjs = root.join("server.mjs");

    let state_node = dir.path().join("state-node");
    let state_rust = dir.path().join("state-rust");
    fs::create_dir_all(&state_node).unwrap();
    fs::create_dir_all(&state_rust).unwrap();

    let workers_file = dir.path().join("workers.json");
    fs::write(
        &workers_file,
        r#"{
  "default": "agy-pro",
  "workers": {
    "agy-pro": { "runs": "antigravity", "model": "gemini-4-hydrogen", "effort": "high", "description": "Fast coder." },
    "cx": { "runs": "codex", "model": "gpt-6.2-sol", "effort": "medium", "readOnly": true, "description": "Codex reviewer." },
    "cc": { "runs": "claude", "model": "sonnet", "description": "Claude worker." },
    "oc": { "runs": "opencode", "agent": "deepseek-flash", "effort": "high", "description": "OpenCode worker." }
  }
}"#,
    )
    .unwrap();

    // Shared quota readings far in the future so both bridges render identical quota strings.
    let quota_json = r#"{
  "antigravity/gemini": {
    "readAt": 1700000000000,
    "groupName": "Gemini",
    "windows": [{ "name": "weekly", "remaining": 0.836, "resetsAt": 4102444800, "rejected": false, "resetLabel": "Dec 20" }]
  },
  "codex/pro": {
    "readAt": 1700000000000,
    "windows": [{ "name": "5-hour", "remaining": 0.72, "resetsAt": 4102444800, "rejected": false, "resetLabel": "18:00" }]
  }
}"#;
    fs::write(state_node.join("quota.json"), quota_json).unwrap();
    fs::write(state_rust.join("quota.json"), quota_json).unwrap();

    let base_env = |state_dir: &Path, tasks: &str| -> Vec<(&str, String)> {
        vec![
            (
                "WORKERS_STATE_DIR",
                state_dir.to_string_lossy().into_owned(),
            ),
            ("WORKERS_HOME", dir.path().to_string_lossy().into_owned()),
            ("WORKERS_FILE", workers_file.to_string_lossy().into_owned()),
            (
                "WORKERS_CLAUDE_FILE",
                dir.path()
                    .join("no-legacy.json")
                    .to_string_lossy()
                    .into_owned(),
            ),
            ("WORKERS_ALLOW_ANY", "0".into()),
            ("WORKERS_TASKS", tasks.into()),
            ("WORKERS_CLAUDE", "0".into()),
            ("WORKERS_CODEX", "0".into()),
            ("CODEX_EXE", String::new()),
            ("AGY_EXE", String::new()),
            (
                "OPENCODE_EXE",
                dir.path()
                    .join("no-opencode.exe")
                    .to_string_lossy()
                    .into_owned(),
            ),
            ("WORKERS_MAX_CONCURRENT", "5".into()),
            ("WORKERS_LOCAL_CONCURRENT", "6".into()),
            ("WORKERS_MIN_FREE_MB", "2048".into()),
            ("WORKERS_NO_MAIN", String::new()),
            ("WORKERS_INSIDE_WORKER", String::new()),
        ]
    };

    // 1. Standard MCP (2025-06-18)
    let mut node_srv = McpClient::spawn(
        &node,
        &[server_mjs.to_str().unwrap()],
        &base_env(&state_node, ""),
    );
    let mut rust_srv = McpClient::spawn(&rust_bridge_bin(), &[], &base_env(&state_rust, ""));

    let init_params = json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": { "name": "interop-test", "version": "1.0" }
    });
    assert_eq!(
        without_server_version(rust_srv.rpc_raw("initialize", init_params.clone())),
        without_server_version(node_srv.rpc_raw("initialize", init_params)),
        "initialize response must be byte-identical to Node"
    );
    assert_eq!(
        rust_srv.rpc_raw("tools/list", json!({})),
        node_srv.rpc_raw("tools/list", json!({})),
        "tools/list response must be byte-identical to Node"
    );
    assert_eq!(
        rust_srv.rpc_raw("ping", json!({})),
        node_srv.rpc_raw("ping", json!({})),
        "ping response must be byte-identical to Node"
    );
    drop(node_srv);
    drop(rust_srv);

    // 2. Tasks protocol (WORKERS_TASKS=1, 2026-07-28)
    let mut node_srv = McpClient::spawn(
        &node,
        &[server_mjs.to_str().unwrap()],
        &base_env(&state_node, "1"),
    );
    let mut rust_srv = McpClient::spawn(&rust_bridge_bin(), &[], &base_env(&state_rust, "1"));

    let modern_meta = json!({
        "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {
                "extensions": { "io.modelcontextprotocol/tasks": {} }
            },
            "io.modelcontextprotocol/clientInfo": { "name": "interop-test" }
        }
    });
    assert_eq!(
        without_server_version(rust_srv.rpc_raw("server/discover", modern_meta.clone())),
        without_server_version(node_srv.rpc_raw("server/discover", modern_meta.clone())),
        "server/discover response must be byte-identical to Node"
    );
    assert_eq!(
        rust_srv.rpc_raw("tools/list", modern_meta.clone()),
        node_srv.rpc_raw("tools/list", modern_meta),
        "2026-07-28 tools/list response must be byte-identical to Node"
    );
}

#[test]
fn node_runs_job_and_rust_lists_reads_result_and_cancels_on_same_state_dir() {
    let dir = tempfile::tempdir().unwrap();
    let root = repo_root();
    let node = find_node();
    let server_mjs = root.join("server.mjs");
    let fake_agy_mjs = root.join("test").join("fake-agy.mjs");

    let state_dir = dir.path().join("shared-state");
    let fake_dir = dir.path().join("fake-dir");
    let bin_dir = dir.path().join("bin");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&fake_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();

    // Hard-link or copy node.exe as agy.exe so fake-agy.mjs activates on child spawn.
    let fake_agy_exe = bin_dir.join(if cfg!(windows) { "agy.exe" } else { "agy" });
    if fs::hard_link(&node, &fake_agy_exe).is_err() {
        fs::copy(&node, &fake_agy_exe).unwrap();
    }

    let workers_file = dir.path().join("workers.json");
    fs::write(
        &workers_file,
        r#"{
  "default": "agy-test",
  "workers": {
    "agy-test": { "runs": "antigravity", "model": "gemini-4-hydrogen", "effort": "medium" }
  }
}"#,
    )
    .unwrap();

    let node_options = format!("--import {}", file_url(&fake_agy_mjs));
    let shared_env = vec![
        (
            "WORKERS_STATE_DIR",
            state_dir.to_string_lossy().into_owned(),
        ),
        ("WORKERS_HOME", dir.path().to_string_lossy().into_owned()),
        ("WORKERS_FILE", workers_file.to_string_lossy().into_owned()),
        (
            "WORKERS_CLAUDE_FILE",
            dir.path()
                .join("no-legacy.json")
                .to_string_lossy()
                .into_owned(),
        ),
        ("WORKERS_ALLOW_ANY", "0".into()),
        ("WORKERS_CLAUDE", "0".into()),
        ("WORKERS_CODEX", "0".into()),
        ("AGY_EXE", fake_agy_exe.to_string_lossy().into_owned()),
        ("FAKE_AGY_NODE", fake_agy_exe.to_string_lossy().into_owned()),
        ("FAKE_DIR", fake_dir.to_string_lossy().into_owned()),
        ("NODE_OPTIONS", node_options),
        (
            "OPENCODE_EXE",
            dir.path()
                .join("no-opencode.exe")
                .to_string_lossy()
                .into_owned(),
        ),
        ("WORKERS_NO_MAIN", String::new()),
        ("WORKERS_INSIDE_WORKER", String::new()),
    ];

    let mut node_srv = McpClient::spawn(&node, &[server_mjs.to_str().unwrap()], &shared_env);
    let mut rust_srv = McpClient::spawn(&rust_bridge_bin(), &[], &shared_env);

    // 1. Node starts a quick fake-agy job; Rust reads its result on the shared state dir.
    let (start_text, is_err) = node_srv.call_tool("run", json!({ "prompt": "FAKE:quick" }));
    assert!(!is_err, "Node run failed: {start_text}");
    let job_id = start_text
        .strip_prefix("started ")
        .and_then(|s| s.split([' ', ',']).next())
        .expect("job id in start reply")
        .to_string();

    let (result_text, res_err) =
        rust_srv.call_tool("result", json!({ "job": job_id, "wait_seconds": 15 }));
    assert!(!res_err, "Rust result failed: {result_text}");
    assert!(
        result_text.starts_with("PONG"),
        "expected PONG from Rust result, got: {result_text}"
    );

    // 2. Node starts a 3s fake-agy job (`FAKE:steer`); Rust sees it in `list` and cancels it via `.cancel`.
    let (slow_text, slow_err) = node_srv.call_tool("run", json!({ "prompt": "FAKE:steer" }));
    assert!(!slow_err, "Node slow run failed: {slow_text}");
    let slow_id = slow_text
        .strip_prefix("started ")
        .and_then(|s| s.split([' ', ',']).next())
        .expect("slow job id")
        .to_string();

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_running = false;
    while Instant::now() < deadline {
        let (list_text, list_err) = rust_srv.call_tool("list", json!({}));
        assert!(!list_err);
        if list_text.contains(&format!(
            "{slow_id} running · antigravity/gemini-4-hydrogen medium"
        )) {
            saw_running = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        saw_running,
        "Rust list did not see Node's running job {slow_id}"
    );

    let (cancel_text, cancel_err) = rust_srv.call_tool("cancel", json!({ "job": slow_id }));
    assert!(!cancel_err, "Rust cancel failed: {cancel_text}");
    assert!(
        cancel_text.contains(&format!("{slow_id} cancelled by its own server")),
        "unexpected cancel text: {cancel_text}"
    );

    // 3. Reverse direction: Rust runs a fake-agy job; Node sees it in `list` and gets its `result`.
    let (rust_start, rust_err) = rust_srv.call_tool(
        "run",
        json!({ "prompt": "FAKE:steer FAKE:answer from-rust", "label": "Card fixes" }),
    );
    assert!(!rust_err, "Rust run failed: {rust_start}");
    let rust_job_id = rust_start
        .strip_prefix("started ")
        .and_then(|s| s.split([' ', ',']).next())
        .expect("rust job id")
        .to_string();
    assert!(
        rust_job_id.ends_with("-card-fixes"),
        "expected label slug on {rust_job_id}"
    );
    let short_id = rust_job_id.strip_suffix("-card-fixes").unwrap().to_string();

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut node_saw_running = false;
    while Instant::now() < deadline {
        let (list_text, list_err) = node_srv.call_tool("list", json!({}));
        assert!(!list_err);
        if list_text.contains(&format!(
            "{rust_job_id} running · antigravity/gemini-4-hydrogen medium"
        )) {
            node_saw_running = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        node_saw_running,
        "Node list did not see Rust's running job {rust_job_id}"
    );

    // Node fetches result using the short id (without the label slug).
    let (node_res, node_res_err) =
        node_srv.call_tool("result", json!({ "job": short_id, "wait_seconds": 15 }));
    assert!(!node_res_err, "Node result failed: {node_res}");
    assert!(
        node_res.starts_with("from-rust"),
        "expected from-rust reply via Node result, got: {node_res}"
    );

    // 4. Reverse cancel: Rust runs a slow job; Node cancels it via `.cancel` file.
    let (rust_slow, rust_slow_err) = rust_srv.call_tool("run", json!({ "prompt": "FAKE:steer" }));
    assert!(!rust_slow_err, "Rust slow run failed: {rust_slow}");
    let rust_slow_id = rust_slow
        .strip_prefix("started ")
        .and_then(|s| s.split([' ', ',']).next())
        .expect("rust slow job id")
        .to_string();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let (list_text, _) = node_srv.call_tool("list", json!({}));
        if list_text.contains(&format!("{rust_slow_id} running")) {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let (node_cancel, node_cancel_err) =
        node_srv.call_tool("cancel", json!({ "job": rust_slow_id }));
    assert!(!node_cancel_err, "Node cancel failed: {node_cancel}");
    assert!(
        node_cancel.contains(&format!("{rust_slow_id} cancelled by its own server")),
        "unexpected Node cancel text: {node_cancel}"
    );
}

#[test]
fn rust_agy_tasks_queue_and_memory_admission() {
    let dir = tempfile::tempdir().unwrap();
    let root = repo_root();
    let node = find_node();
    let fake_agy_mjs = root.join("test").join("fake-agy.mjs");

    let state_dir = dir.path().join("tasks-state");
    let fake_dir = dir.path().join("fake-dir");
    let bin_dir = dir.path().join("bin");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&fake_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();

    let fake_agy_exe = bin_dir.join(if cfg!(windows) { "agy.exe" } else { "agy" });
    if fs::hard_link(&node, &fake_agy_exe).is_err() {
        fs::copy(&node, &fake_agy_exe).unwrap();
    }

    let workers_file = dir.path().join("workers.json");
    fs::write(
        &workers_file,
        r#"{
  "default": "agy-test",
  "workers": {
    "agy-test": { "runs": "antigravity", "model": "gemini-4-hydrogen", "effort": "medium" }
  }
}"#,
    )
    .unwrap();

    let env = vec![
        (
            "WORKERS_STATE_DIR",
            state_dir.to_string_lossy().into_owned(),
        ),
        ("WORKERS_HOME", dir.path().to_string_lossy().into_owned()),
        ("WORKERS_FILE", workers_file.to_string_lossy().into_owned()),
        (
            "WORKERS_CLAUDE_FILE",
            dir.path()
                .join("no-legacy.json")
                .to_string_lossy()
                .into_owned(),
        ),
        ("WORKERS_ALLOW_ANY", "0".into()),
        ("WORKERS_TASKS", "1".into()),
        ("WORKERS_MAX_CONCURRENT", "1".into()),
        ("WORKERS_MIN_FREE_MB", "4096".into()),
        ("TEST_FREE_MB", "512".into()),
        ("WORKERS_CLAUDE", "0".into()),
        ("WORKERS_CODEX", "0".into()),
        ("AGY_EXE", fake_agy_exe.to_string_lossy().into_owned()),
        ("FAKE_AGY_NODE", fake_agy_exe.to_string_lossy().into_owned()),
        ("FAKE_DIR", fake_dir.to_string_lossy().into_owned()),
        (
            "NODE_OPTIONS",
            format!("--import {}", file_url(&fake_agy_mjs)),
        ),
        (
            "OPENCODE_EXE",
            dir.path()
                .join("no-opencode.exe")
                .to_string_lossy()
                .into_owned(),
        ),
        ("WORKERS_NO_MAIN", String::new()),
        ("WORKERS_INSIDE_WORKER", String::new()),
    ];

    let mut rust_srv = McpClient::spawn(&rust_bridge_bin(), &[], &env);
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {
            "extensions": { "io.modelcontextprotocol/tasks": {} }
        },
        "io.modelcontextprotocol/clientInfo": { "name": "tasks-test" }
    });

    // First job starts despite TEST_FREE_MB=512 < WORKERS_MIN_FREE_MB=4096 (single-job exception)
    // and returns a 2026-07-28 MCP task.
    let started = rust_srv.rpc(
        "tools/call",
        json!({
            "name": "run",
            "arguments": { "prompt": "FAKE:answer task-ok" },
            "_meta": meta,
        }),
    );
    assert_eq!(started["result"]["resultType"], "task");
    let task_id = started["result"]["taskId"].as_str().unwrap().to_string();

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut completed_text = String::new();
    while Instant::now() < deadline {
        let got = rust_srv.rpc("tasks/get", json!({ "taskId": task_id, "_meta": meta }));
        if got["result"]["status"] == "completed" {
            completed_text = got["result"]["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .to_string();
            assert_eq!(got["result"]["result"]["isError"], false);
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        completed_text.starts_with("task-ok"),
        "expected task-ok from tasks/get, got: {completed_text}"
    );
}

#[test]
fn rust_runs_codex_job_seen_steered_and_collected_from_node_bridge() {
    let dir = tempfile::tempdir().unwrap();
    let root = repo_root();
    let node = find_node();
    let server_mjs = root.join("server.mjs");
    let fake_opencode_mjs = root.join("test").join("fake-opencode.mjs");

    let state_dir = dir.path().join("codex-interop-state");
    let fake_dir = dir.path().join("fake-dir");
    let bin_dir = dir.path().join("bin");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&fake_dir).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();

    let fake_codex_exe = bin_dir.join(if cfg!(windows) { "codex.exe" } else { "codex" });
    if fs::hard_link(&node, &fake_codex_exe).is_err() {
        fs::copy(&node, &fake_codex_exe).unwrap();
    }

    let workers_file = dir.path().join("workers.json");
    fs::write(
        &workers_file,
        r#"{
  "default": "cx",
  "workers": {
    "cx": { "runs": "codex", "model": "gpt-test", "effort": "high" }
  }
}"#,
    )
    .unwrap();

    let shared_env = vec![
        (
            "WORKERS_STATE_DIR",
            state_dir.to_string_lossy().into_owned(),
        ),
        ("WORKERS_HOME", dir.path().to_string_lossy().into_owned()),
        ("WORKERS_FILE", workers_file.to_string_lossy().into_owned()),
        (
            "WORKERS_CLAUDE_FILE",
            dir.path()
                .join("no-legacy.json")
                .to_string_lossy()
                .into_owned(),
        ),
        ("WORKERS_ALLOW_ANY", "0".into()),
        ("WORKERS_CLAUDE", "0".into()),
        ("WORKERS_CODEX", "1".into()),
        ("CODEX_EXE", fake_codex_exe.to_string_lossy().into_owned()),
        ("AGY_EXE", String::new()),
        ("FAKE_DIR", fake_dir.to_string_lossy().into_owned()),
        (
            "NODE_OPTIONS",
            format!("--import {}", file_url(&fake_opencode_mjs)),
        ),
        (
            "OPENCODE_EXE",
            dir.path()
                .join("no-opencode.exe")
                .to_string_lossy()
                .into_owned(),
        ),
        ("WORKERS_NO_MAIN", String::new()),
        ("WORKERS_INSIDE_WORKER", String::new()),
    ];

    let mut rust_srv = McpClient::spawn(&rust_bridge_bin(), &[], &shared_env);
    let mut node_srv = McpClient::spawn(&node, &[server_mjs.to_str().unwrap()], &shared_env);

    // Rust starts a live Codex job; Node sees it in `list`, steers it via `.message` relay, and reads its `result`.
    let (start_text, start_err) =
        rust_srv.call_tool("run", json!({ "worker": "cx", "prompt": "FAKE:steer" }));
    assert!(!start_err, "Rust Codex run failed: {start_text}");
    let job_id = start_text
        .strip_prefix("started ")
        .and_then(|s| s.split([' ', ',']).next())
        .expect("job id")
        .to_string();

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_running = false;
    while Instant::now() < deadline {
        let (list_text, list_err) = node_srv.call_tool("list", json!({}));
        assert!(!list_err);
        if list_text.contains(&format!("{job_id} running · codex/gpt-test high"))
            && list_text.contains("last tool shell")
        {
            saw_running = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        saw_running,
        "Node list did not see Rust's running Codex job {job_id}"
    );

    let (msg_text, msg_err) = node_srv.call_tool(
        "message",
        json!({ "job": job_id, "text": "FROM NODE BRIDGE" }),
    );
    assert!(!msg_err, "Node message relay failed: {msg_text}");
    assert_eq!(msg_text, "accepted for turn");

    let (res_text, res_err) =
        node_srv.call_tool("result", json!({ "job": job_id, "wait_seconds": 15 }));
    assert!(!res_err, "Node result failed: {res_text}");
    assert!(
        res_text.starts_with("FROM NODE BRIDGE\n"),
        "expected steered Codex reply, got: {res_text}"
    );
    assert!(
        res_text.contains("messages: 1 delivered, 0 pending"),
        "expected delivered message receipt, got: {res_text}"
    );
}

#[test]
fn mixed_node_and_rust_share_one_opencode_service() {
    let dir = tempfile::tempdir().unwrap();
    let root = repo_root();
    let node = find_node();
    let server_mjs = root.join("server.mjs");
    let fake_opencode_mjs = root.join("test").join("fake-opencode.mjs");

    let oc_exe = dir.path().join(if cfg!(windows) {
        "opencode.exe"
    } else {
        "opencode"
    });
    if fs::hard_link(&node, &oc_exe).is_err() {
        fs::copy(&node, &oc_exe).expect("copy node as fake opencode");
    }

    let state_dir = dir.path().join("state");
    let home_dir = dir.path().join("home");
    let src_cfg = dir.path().join("src-cfg");
    let fake_dir = dir.path().join("fake");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&src_cfg).unwrap();
    fs::create_dir_all(&fake_dir).unwrap();

    let shared_env: Vec<(&str, String)> = vec![
        (
            "WORKERS_STATE_DIR",
            state_dir.to_string_lossy().into_owned(),
        ),
        ("WORKERS_HOME", home_dir.to_string_lossy().into_owned()),
        (
            "OPENCODE_CONFIG_DIR",
            src_cfg.to_string_lossy().into_owned(),
        ),
        ("OPENCODE_EXE", oc_exe.to_string_lossy().into_owned()),
        ("FAKE_DIR", fake_dir.to_string_lossy().into_owned()),
        ("WORKERS_ALLOW_ANY", "1".into()),
        (
            "NODE_OPTIONS",
            format!("--import {}", file_url(&fake_opencode_mjs)),
        ),
        ("WORKERS_NO_MAIN", String::new()),
        ("WORKERS_INSIDE_WORKER", String::new()),
    ];

    let mut rust_srv = McpClient::spawn(&rust_bridge_bin(), &[], &shared_env);
    let mut node_srv = McpClient::spawn(&node, &[server_mjs.to_str().unwrap()], &shared_env);

    // 1. Rust runs an OpenCode job, launching the shared OpenCode service.
    let (r_start, r_err) = rust_srv.call_tool("run", json!({ "prompt": "FAKE:quick" }));
    assert!(!r_err, "Rust OpenCode run failed: {r_start}");
    let r_id = r_start
        .strip_prefix("started ")
        .and_then(|s| s.split([' ', ',']).next())
        .expect("rust job id")
        .to_string();
    let (r_res, r_res_err) =
        rust_srv.call_tool("result", json!({ "job": r_id, "wait_seconds": 20 }));
    assert!(!r_res_err, "Rust OpenCode result failed: {r_res}");
    assert!(r_res.starts_with("PONG"), "unexpected Rust reply: {r_res}");

    // 2. Node runs an OpenCode job through the exact same shared OpenCode service.
    let (n_start, n_err) = node_srv.call_tool("run", json!({ "prompt": "FAKE:quick" }));
    assert!(!n_err, "Node OpenCode run failed: {n_start}");
    let n_id = n_start
        .strip_prefix("started ")
        .and_then(|s| s.split([' ', ',']).next())
        .expect("node job id")
        .to_string();
    let (n_res, n_res_err) =
        node_srv.call_tool("result", json!({ "job": n_id, "wait_seconds": 20 }));
    assert!(!n_res_err, "Node OpenCode result failed: {n_res}");
    assert!(n_res.starts_with("PONG"), "unexpected Node reply: {n_res}");

    // Both bridges must have shared ONE service instance.
    let services_log = fs::read_to_string(fake_dir.join("services.log")).unwrap_or_default();
    let service_lines: Vec<&str> = services_log
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    assert_eq!(
        service_lines.len(),
        1,
        "expected exactly one shared OpenCode service, got: {services_log}"
    );

    // 3. Rust starts a steering OpenCode job; Node steers it via cross-bridge relay.
    let (s_start, s_err) = rust_srv.call_tool("run", json!({ "prompt": "FAKE:steer:2500" }));
    assert!(!s_err, "Rust steer run failed: {s_start}");
    let s_id = s_start
        .strip_prefix("started ")
        .and_then(|s| s.split([' ', ',']).next())
        .expect("steer job id")
        .to_string();

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut has_session = false;
    while Instant::now() < deadline {
        if let Ok(raw) = fs::read_to_string(state_dir.join(format!("{s_id}.json"))) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if v["status"] == "running" && v["session"].as_str().is_some_and(|s| !s.is_empty())
                {
                    has_session = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(80));
    }
    assert!(
        has_session,
        "Rust OpenCode steer job never recorded session"
    );

    let (msg_text, msg_err) = node_srv.call_tool(
        "message",
        json!({ "job": s_id, "text": "FROM NODE TO RUST OC" }),
    );
    assert!(!msg_err, "Node -> Rust OpenCode steer failed: {msg_text}");
    assert_eq!(msg_text, "admitted");

    let (steer_res, steer_err) =
        rust_srv.call_tool("result", json!({ "job": s_id, "wait_seconds": 20 }));
    assert!(!steer_err, "Rust steer result failed: {steer_res}");
    assert!(
        steer_res.starts_with("FROM NODE TO RUST OC"),
        "expected steered reply, got: {steer_res}"
    );
    assert!(
        steer_res.contains("messages: 1 delivered, 0 pending"),
        "expected delivered receipt, got: {steer_res}"
    );

    // 4. `workers-bridge auth status` shares the same service.
    let mut auth_cmd = Command::new(rust_bridge_bin());
    auth_cmd.args(["auth", "status"]);
    for (k, v) in &shared_env {
        auth_cmd.env(k, v);
    }
    let auth_out = auth_cmd.output().expect("run workers-bridge auth status");
    assert!(
        auth_out.status.success(),
        "auth status failed: {}",
        String::from_utf8_lossy(&auth_out.stderr)
    );
    let auth_json: Value =
        serde_json::from_slice(&auth_out.stdout).expect("valid auth status JSON");
    assert!(
        auth_json["providers"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|p| p["id"] == "fake")),
        "expected fake provider in auth status: {auth_json}"
    );

    // 5. Shut down the fake OpenCode service cleanly.
    drop(rust_srv);
    drop(node_srv);
    let reg = home_dir
        .join("job-service")
        .join("state")
        .join("opencode")
        .join("service.json");
    if let Ok(raw) = fs::read_to_string(&reg) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(pid) = v["pid"].as_u64() {
                #[cfg(windows)]
                {
                    let _ = Command::new("taskkill")
                        .args(["/PID", &pid.to_string(), "/T", "/F"])
                        .output();
                }
                #[cfg(not(windows))]
                {
                    let _ = Command::new("kill").args(["-9", &pid.to_string()]).output();
                }
            }
        }
    }
}

fn write_node_shim(dir: &Path, name: &str, node: &Path, script: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let p = dir.join(format!("{name}.cmd"));
        fs::write(
            &p,
            format!(
                "@echo off\r\n\"{}\" \"{}\" %*\r\n",
                node.display(),
                script.display()
            ),
        )
        .unwrap();
        p
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        fs::write(
            &p,
            format!(
                "#!/bin/sh\nexec \"{}\" \"{}\" \"$@\"\n",
                node.display(),
                script.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p
    }
}

#[test]
fn claude_and_agy_enforce_cancel_on_closed_pipes_and_blocked_stdin() {
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("state");
    let home_dir = tmp.path().join("home");
    let work_dir = tmp.path().join("work");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&home_dir).unwrap();
    fs::create_dir_all(&work_dir).unwrap();

    let node = find_node();

    // Fake Claude CLI: immediately closes stdout & stderr while staying alive for 30s.
    let claude_js = tmp.path().join("fake-claude-closed-pipes.mjs");
    fs::write(
        &claude_js,
        r#"
import { closeSync } from "node:fs";
try { closeSync(1); } catch {}
try { closeSync(2); } catch {}
setTimeout(() => {}, 30000);
"#,
    )
    .unwrap();
    let claude_shim = write_node_shim(tmp.path(), "fake-claude", &node, &claude_js);

    // Fake Agy CLI: never reads stdin (will block large writes) and stays alive for 30s.
    let agy_js = tmp.path().join("fake-agy-blocked-stdin.mjs");
    fs::write(
        &agy_js,
        r#"
process.stdin.pause();
setTimeout(() => {}, 30000);
"#,
    )
    .unwrap();
    let agy_shim = write_node_shim(tmp.path(), "fake-agy", &node, &agy_js);

    let workers_file = home_dir.join("workers.json");
    fs::write(
        &workers_file,
        serde_json::to_string_pretty(&json!({
            "default": "cl",
            "workers": {
                "cl": { "runs": "claude", "model": "sonnet" },
                "ag": { "runs": "antigravity", "model": "gemini-3-flash" }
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
        ("WORKERS_HOME", home_dir.to_string_lossy().into_owned()),
        ("WORKERS_FILE", workers_file.to_string_lossy().into_owned()),
        ("CLAUDE_EXE", claude_shim.to_string_lossy().into_owned()),
        ("AGY_EXE", agy_shim.to_string_lossy().into_owned()),
        ("WORKERS_MIN_FREE_MEMORY_MB", "0".into()),
        ("WORKERS_INSIDE_WORKER", String::new()),
    ];

    let mut srv = McpClient::spawn(&rust_bridge_bin(), &[], &env);
    srv.rpc("initialize", json!({}));

    // 1. Claude child closes stdout & stderr while staying alive -> cancel must still work promptly.
    let (start_text, start_err) = srv.call_tool(
        "run",
        json!({
            "worker": "cl",
            "prompt": "hello",
            "directory": work_dir.to_string_lossy()
        }),
    );
    assert!(!start_err, "claude run failed: {start_text}");
    let cl_id = start_text
        .strip_prefix("started ")
        .and_then(|s| s.split([' ', ',']).next())
        .expect("claude job id")
        .to_string();

    thread::sleep(Duration::from_millis(500));
    let t0 = Instant::now();
    let (cancel_text, cancel_err) = srv.call_tool("cancel", json!({ "job": cl_id }));
    assert!(!cancel_err, "claude cancel failed: {cancel_text}");
    assert!(
        t0.elapsed() < Duration::from_secs(6),
        "claude cancel stalled on closed pipes: {:?}",
        t0.elapsed()
    );
    let saved: Value =
        serde_json::from_str(&fs::read_to_string(state_dir.join(format!("{cl_id}.json"))).unwrap())
            .unwrap();
    assert_eq!(saved["status"], "cancelled");

    // 2. Agy child never reads stdin while receiving a 256KB prompt -> cancel must work promptly.
    let big_prompt = "X".repeat(256 * 1024);
    let (ag_start, ag_err) = srv.call_tool(
        "run",
        json!({
            "worker": "ag",
            "prompt": big_prompt,
            "directory": work_dir.to_string_lossy()
        }),
    );
    assert!(!ag_err, "agy run failed: {ag_start}");
    let ag_id = ag_start
        .strip_prefix("started ")
        .and_then(|s| s.split([' ', ',']).next())
        .expect("agy job id")
        .to_string();

    thread::sleep(Duration::from_millis(400));
    let t1 = Instant::now();
    let (ag_cancel, ag_cancel_err) = srv.call_tool("cancel", json!({ "job": ag_id }));
    assert!(!ag_cancel_err, "agy cancel failed: {ag_cancel}");
    assert!(
        t1.elapsed() < Duration::from_secs(6),
        "agy cancel stalled on blocked stdin: {:?}",
        t1.elapsed()
    );
    let ag_saved: Value =
        serde_json::from_str(&fs::read_to_string(state_dir.join(format!("{ag_id}.json"))).unwrap())
            .unwrap();
    assert_eq!(ag_saved["status"], "cancelled");
}

#[test]
fn opencode_cancel_during_reconnect_backoff_interrupts_and_never_resumes() {
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("state");
    let home_dir = tmp.path().join("home");
    let work_dir = tmp.path().join("work");
    let log_file = tmp.path().join("oc-calls.log");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&home_dir).unwrap();
    fs::create_dir_all(&work_dir).unwrap();

    let node = find_node();
    let oc_js = tmp.path().join("fake-oc-reconnect.mjs");
    fs::write(
        &oc_js,
        format!(
            r#"
import {{ appendFileSync }} from "node:fs";
const log = {};
const args = process.argv.slice(2);
appendFileSync(log, JSON.stringify(args) + "\n");
if (args[0] === "run") {{
  process.stdout.write(JSON.stringify({{ type: "step_start", sessionID: "ses_reconn_1" }}) + "\n");
  process.stderr.write("connect ECONNREFUSED 127.0.0.1:4096\n");
  process.exit(1);
}}
if (args[0] === "debug" && args[1] === "api") {{
  if (args[2] === "session.status") {{
    process.stdout.write(JSON.stringify({{ ses_reconn_1: {{ type: "busy" }} }}));
    process.exit(0);
  }}
  if (args[2] === "session.abort") {{
    process.stdout.write("true");
    process.exit(0);
  }}
  process.stdout.write("{{}}");
  process.exit(0);
}}
process.exit(0);
"#,
            serde_json::to_string(&log_file.to_string_lossy().into_owned()).unwrap()
        ),
    )
    .unwrap();
    let oc_shim = write_node_shim(tmp.path(), "fake-oc", &node, &oc_js);

    let workers_file = home_dir.join("workers.json");
    fs::write(
        &workers_file,
        serde_json::to_string_pretty(&json!({
            "default": "oc",
            "magicContextInJobs": true,
            "workers": {
                "oc": { "runs": "opencode", "agent": "general" }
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
        ("WORKERS_HOME", home_dir.to_string_lossy().into_owned()),
        ("WORKERS_FILE", workers_file.to_string_lossy().into_owned()),
        ("OPENCODE_EXE", oc_shim.to_string_lossy().into_owned()),
        ("WORKERS_OPENCODE_USE_SERVICE", "0".into()),
        ("WORKERS_OPENCODE_RESUME_WAIT_MS", "4000".into()),
        ("WORKERS_OPENCODE_RESUMES", "2".into()),
        ("WORKERS_MIN_FREE_MEMORY_MB", "0".into()),
        ("WORKERS_INSIDE_WORKER", String::new()),
    ];

    let mut srv = McpClient::spawn(&rust_bridge_bin(), &[], &env);
    srv.rpc("initialize", json!({}));

    let (start_text, start_err) = srv.call_tool(
        "run",
        json!({
            "worker": "oc",
            "prompt": "trigger reconnect",
            "directory": work_dir.to_string_lossy()
        }),
    );
    assert!(!start_err, "oc run failed: {start_text}");
    let oc_id = start_text
        .strip_prefix("started ")
        .and_then(|s| s.split([' ', ',']).next())
        .expect("oc job id")
        .to_string();

    // Wait until reconnect backoff has begun ("resumed": 1 in state file).
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut in_backoff = false;
    while Instant::now() < deadline {
        if let Ok(raw) = fs::read_to_string(state_dir.join(format!("{oc_id}.json"))) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if v["resumed"].as_u64() == Some(1) && v["status"] == "running" {
                    in_backoff = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(in_backoff, "OpenCode job never entered reconnect backoff");

    // Cancel during backoff: must stop promptly, interrupt session, and NEVER spawn a 2nd run.
    let t0 = Instant::now();
    let (cancel_text, cancel_err) = srv.call_tool("cancel", json!({ "job": oc_id }));
    assert!(!cancel_err, "oc cancel failed: {cancel_text}");
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "cancel during reconnect backoff waited too long: {:?}",
        t0.elapsed()
    );

    let saved: Value =
        serde_json::from_str(&fs::read_to_string(state_dir.join(format!("{oc_id}.json"))).unwrap())
            .unwrap();
    assert_eq!(saved["status"], "cancelled");

    // Wait briefly to confirm no second `run` is spawned after cancel.
    thread::sleep(Duration::from_millis(300));
    let calls = fs::read_to_string(&log_file).unwrap_or_default();
    let run_count = calls.lines().filter(|l| l.starts_with("[\"run\",")).count();
    assert_eq!(
        run_count, 1,
        "must not spawn replacement opencode run after cancel; calls:\n{calls}"
    );
    assert!(
        calls.contains("session.interrupt"),
        "cancel during reconnect must interrupt server-side session; calls:\n{calls}"
    );
}

#[test]
fn bidirectional_node_rust_state_fixtures_and_windows_state_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("state");
    let home_dir = tmp.path().join("home");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&home_dir).unwrap();

    let node = find_node();
    let server_mjs = repo_root().join("server.mjs");

    // 1. Synthetic orphaned running job -> Node reconciles it (writing real fractional mtimeMs
    //    into `finished`), plus completed & pending jobs with fractional fields and pending messages.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    fs::write(
        state_dir.join("job_orphan_1.json"),
        serde_json::to_string(&json!({
            "id": "job_orphan_1",
            "owner": 999999999u64,
            "instance": "dead0001",
            "status": "running",
            "started": now_ms - 5000,
            "running": now_ms - 4000,
            "lastEvent": now_ms - 3000,
            "timeoutMs": 60000.5,
            "idleMs": 15000.25,
            "serviceMode": "worker",
            "session": "ses_orphan",
            "messages": [{ "id": "m1", "delivered": false }]
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        state_dir.join("job_done_1.json"),
        serde_json::to_string(&json!({
            "id": "job_done_1",
            "owner": 999999999u64,
            "status": "done",
            "ok": true,
            "started": (now_ms - 4000) as f64 + 0.5,
            "finished": (now_ms - 1000) as f64 + 0.1943,
            "timeoutMs": 30000.5,
            "idleMs": 10000.25,
            "reply": "node completed ok"
        }))
        .unwrap(),
    )
    .unwrap();

    // Live pending job owned by current test process so neither bridge marks it lost.
    let live_pid = std::process::id();
    let inst_dir = state_dir.join("instances");
    fs::create_dir_all(&inst_dir).unwrap();
    fs::write(inst_dir.join(live_pid.to_string()), "live1234").unwrap();
    fs::write(
        state_dir.join("job_pend_1.json"),
        serde_json::to_string(&json!({
            "id": "job_pend_1",
            "owner": live_pid,
            "instance": "live1234",
            "status": "running",
            "started": (now_ms - 2000) as f64 + 0.25,
            "running": (now_ms - 1500) as f64 + 0.75,
            "timeoutMs": 60000.5,
            "idleMs": 15000.5,
            "serviceMode": "worker",
            "messages": [{ "id": "m_pend", "delivered": false }]
        }))
        .unwrap(),
    )
    .unwrap();

    let workers_file = home_dir.join("workers.json");
    fs::write(
        &workers_file,
        r#"{"default":"cl","workers":{"cl":{"runs":"claude","model":"sonnet"}}}"#,
    )
    .unwrap();
    let shared_env = vec![
        (
            "WORKERS_STATE_DIR",
            state_dir.to_string_lossy().into_owned(),
        ),
        ("WORKERS_HOME", home_dir.to_string_lossy().into_owned()),
        ("WORKERS_FILE", workers_file.to_string_lossy().into_owned()),
        ("WORKERS_INSIDE_WORKER", String::new()),
    ];

    // Let Node reconcile the orphaned job first.
    let mut node_srv = McpClient::spawn(&node, &[server_mjs.to_str().unwrap()], &shared_env);
    node_srv.rpc("initialize", json!({}));
    let (node_list, nl_err) = node_srv.call_tool("list", json!({}));
    assert!(!nl_err, "Node list failed: {node_list}");
    assert!(
        node_list.contains("job_orphan_1"),
        "Node list missing orphan: {node_list}"
    );
    assert!(
        node_list.contains("job_pend_1"),
        "Node list missing pending: {node_list}"
    );

    // Now Rust reads all three (including the Node-reconciled orphan with fractional finished).
    let mut rust_srv = McpClient::spawn(&rust_bridge_bin(), &[], &shared_env);
    rust_srv.rpc("initialize", json!({}));
    let (r_orphan, ro_err) = rust_srv.call_tool("result", json!({ "job": "job_orphan_1" }));
    assert!(
        ro_err && r_orphan.contains("status: lost") && !r_orphan.contains("unknown job"),
        "Rust must recognize Node-reconciled orphan job as lost: {r_orphan}"
    );
    let (r_done, rd_err) = rust_srv.call_tool("result", json!({ "job": "job_done_1" }));
    assert!(!rd_err, "Rust rejected Node completed job: {r_done}");
    assert!(r_done.contains("node completed ok"), "got: {r_done}");
    let (r_list, rl_err) = rust_srv.call_tool("list", json!({}));
    assert!(!rl_err, "Rust list failed: {r_list}");
    assert!(
        r_list.contains("job_pend_1"),
        "Rust list missing pending: {r_list}"
    );

    // Reverse direction: Rust-format completed & lost records read cleanly by Node.
    fs::write(
        state_dir.join("job_done_2.json"),
        serde_json::to_string(&json!({
            "id": "job_done_2",
            "owner": 999999999u64,
            "status": "done",
            "ok": true,
            "started": now_ms - 3000,
            "finished": now_ms - 500,
            "timeoutMs": 30000,
            "idleMs": 10000,
            "reply": "rust completed ok"
        }))
        .unwrap(),
    )
    .unwrap();
    let (n_done, nd_err) = node_srv.call_tool("result", json!({ "job": "job_done_2" }));
    assert!(!nd_err, "Node rejected Rust completed job: {n_done}");
    assert!(n_done.contains("rust completed ok"), "got: {n_done}");
    drop(node_srv);
    drop(rust_srv);

    // 2. Windows default state dir parity: TEMP wins over TMP when WORKERS_STATE_DIR is unset.
    #[cfg(windows)]
    {
        let temp_a = tmp.path().join("win_temp_a");
        let tmp_b = tmp.path().join("win_tmp_b");
        fs::create_dir_all(&temp_a).unwrap();
        fs::create_dir_all(&tmp_b).unwrap();
        let split_env = vec![
            ("WORKERS_STATE_DIR", String::new()),
            ("TEMP", temp_a.to_string_lossy().into_owned()),
            ("TMP", tmp_b.to_string_lossy().into_owned()),
            ("WORKERS_HOME", home_dir.to_string_lossy().into_owned()),
            ("WORKERS_FILE", workers_file.to_string_lossy().into_owned()),
            ("WORKERS_INSIDE_WORKER", String::new()),
        ];
        let mut r2 = McpClient::spawn(&rust_bridge_bin(), &[], &split_env);
        r2.rpc("initialize", json!({}));
        assert!(
            temp_a.join("claude-workers").join("instances").exists(),
            "Rust must use TEMP\\claude-workers when TEMP != TMP"
        );
        assert!(
            !tmp_b.join("claude-workers").exists(),
            "Rust must NOT use TMP\\claude-workers when TEMP is set"
        );
        drop(r2);
    }
}

#[test]
fn queued_claude_and_codex_recheck_quota_reserve_and_js_exclude_enforced() {
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("state");
    let home_dir = tmp.path().join("home");
    let work_dir = tmp.path().join("work");
    let slots_dir = state_dir.join("slots");
    fs::create_dir_all(&slots_dir).unwrap();
    fs::create_dir_all(&home_dir).unwrap();
    fs::create_dir_all(&work_dir).unwrap();

    let workers_file = home_dir.join("workers.json");
    fs::write(
        &workers_file,
        serde_json::to_string_pretty(&json!({
            "default": "cl-opus",
            "quotaReserve": 10,
            "workers": {
                "cl-sonnet": { "runs": "claude", "model": "sonnet" },
                "cl-opus": { "runs": "claude", "model": "opus" },
                "cx": { "runs": "codex", "model": "gpt-5.3-codex" }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // Occupy the single machine slot with our own live PID so queued jobs wait.
    let slot_file = slots_dir.join("all.0");
    fs::write(
        &slot_file,
        serde_json::to_string(&json!({
            "pid": std::process::id(),
            "job": "job_blocker_1"
        }))
        .unwrap(),
    )
    .unwrap();

    let quota_file = state_dir.join("quota.json");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let resets_at = (now_ms / 1000) + 3600;
    // Start with healthy quota (80% remaining) so request validation admits both queued jobs.
    fs::write(
        &quota_file,
        serde_json::to_string(&json!({
            "claude": {
                "readAt": now_ms,
                "windows": [{ "name": "5-hour", "remaining": 0.80, "resetsAt": resets_at, "rejected": false, "resetLabel": "18:00" }]
            },
            "codex/pro": {
                "readAt": now_ms,
                "windows": [{ "name": "5-hour", "remaining": 0.80, "resetsAt": resets_at, "rejected": false, "resetLabel": "18:00" }]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let missing_exe = tmp.path().join("does-not-exist-cli.exe");
    let env = vec![
        (
            "WORKERS_STATE_DIR",
            state_dir.to_string_lossy().into_owned(),
        ),
        ("WORKERS_HOME", home_dir.to_string_lossy().into_owned()),
        ("WORKERS_FILE", workers_file.to_string_lossy().into_owned()),
        ("WORKERS_MAX_CONCURRENT", "1".into()),
        ("WORKERS_QUOTA_RESERVE_PERCENT", "10".into()),
        ("WORKERS_MIN_FREE_MEMORY_MB", "0".into()),
        ("CLAUDE_EXE", missing_exe.to_string_lossy().into_owned()),
        ("CODEX_EXE", missing_exe.to_string_lossy().into_owned()),
        (
            "WORKERS_OPENCODE_MODEL_EXCLUDE",
            r"^claude-code/(?!opus$)".into(),
        ),
        ("WORKERS_INSIDE_WORKER", String::new()),
    ];

    let mut srv = McpClient::spawn(&rust_bridge_bin(), &[], &env);
    srv.rpc("initialize", json!({}));

    // 1. JS negative lookahead exclusion (#7): claude-code/sonnet worker must be refused!
    let (excl_text, excl_err) = srv.call_tool(
        "run",
        json!({
            "worker": "cl-sonnet",
            "prompt": "hi",
            "directory": work_dir.to_string_lossy()
        }),
    );
    assert!(
        excl_err && excl_text.contains("WORKERS_OPENCODE_MODEL_EXCLUDE"),
        "expected lookahead exclusion refusal, got err={excl_err}: {excl_text}"
    );

    // 2. Queue a Claude job (opus, not excluded) and a Codex job while slot is occupied.
    let (cl_start, cl_err) = srv.call_tool(
        "run",
        json!({
            "worker": "cl-opus",
            "prompt": "queued claude",
            "directory": work_dir.to_string_lossy()
        }),
    );
    assert!(!cl_err, "queued claude run failed: {cl_start}");
    let cl_id = cl_start
        .strip_prefix("started ")
        .and_then(|s| s.split([' ', ',']).next())
        .expect("cl_id")
        .to_string();

    let (cx_start, cx_err) = srv.call_tool(
        "run",
        json!({
            "worker": "cx",
            "prompt": "queued codex",
            "directory": work_dir.to_string_lossy()
        }),
    );
    assert!(!cx_err, "queued codex run failed: {cx_start}");
    let cx_id = cx_start
        .strip_prefix("started ")
        .and_then(|s| s.split([' ', ',']).next())
        .expect("cx_id")
        .to_string();

    // Drop shared quota to 1% (below 10% reserve) alongside an unrelated malformed entry (#8 + #9),
    // then release the occupied slot!
    fs::write(
        &quota_file,
        serde_json::to_string(&json!({
            "claude": {
                "readAt": now_ms + 1000,
                "windows": [{ "name": "5-hour", "remaining": 0.01, "resetsAt": resets_at, "rejected": false, "resetLabel": "18:00" }]
            },
            "codex/pro": {
                "readAt": now_ms + 1000,
                "windows": [{ "name": "5-hour", "remaining": 0.01, "resetsAt": resets_at, "rejected": false, "resetLabel": "18:00" }]
            },
            "other-future": { "readAt": now_ms + 2000 }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::remove_file(&slot_file).unwrap();

    // Both queued jobs must fail with quota reserve refusal (NEVER attempting spawn of missing_exe!).
    let (cl_res, cl_res_err) = srv.call_tool("result", json!({ "job": cl_id, "wait_seconds": 10 }));
    assert!(
        cl_res_err && cl_res.contains("reserve") && !cl_res.contains("spawn failed"),
        "queued Claude job should be refused by quota reserve, got: {cl_res}"
    );
    let (cx_res, cx_res_err) = srv.call_tool("result", json!({ "job": cx_id, "wait_seconds": 10 }));
    assert!(
        cx_res_err && cx_res.contains("reserve") && !cx_res.contains("spawn failed"),
        "queued Codex job should be refused by quota reserve, got: {cx_res}"
    );
}

#[test]
fn opencode_config_generation_bytes_and_hash_match_node_across_fixtures() {
    let repo = repo_root();
    let node = find_node();
    let rust_bin = rust_bridge_bin();
    let job_service_url = file_url(&repo.join("job-service.mjs"));

    struct Fixture {
        name: &'static str,
        files: &'static [(&'static str, &'static str)],
        known_limits: Option<&'static str>,
        workers_json: &'static str,
    }

    let fixtures = [
        Fixture {
            name: "ordinary_integer_cap",
            files: &[(
                "opencode.json",
                "{\n  \"provider\": { \"fake\": { \"models\": { \"m\": { \"limit\": { \"context\": 500000, \"input\": 300000, \"output\": 12000 } } } } },\n  \"agent\": { \"a\": { \"model\": \"fake/m\" } }\n}\n",
            )],
            known_limits: None,
            workers_json: r#"{"maxContext":250000,"workers":{"oc":{"runs":"opencode","agent":"a"}}}"#,
        },
        Fixture {
            name: "integral_float_temperature",
            files: &[(
                "opencode.json",
                "{\n  \"temperature\": 1.0,\n  \"provider\": { \"fake\": { \"models\": { \"m\": { \"limit\": { \"context\": 500000.0 } } } } },\n  \"agent\": { \"a\": { \"model\": \"fake/m\" } }\n}\n",
            )],
            known_limits: None,
            workers_json: r#"{"maxContext":2.5e5,"workers":{"oc":{"runs":"opencode","agent":"a"}}}"#,
        },
        Fixture {
            name: "numeric_object_keys",
            files: &[(
                "opencode.json",
                "{\n  \"custom\": { \"20\": \"twenty\", \"1\": \"one\", \"a\": \"alpha\", \"01\": \"leading\", \"0\": \"zero\" },\n  \"provider\": { \"fake\": { \"models\": { \"m\": { \"limit\": { \"context\": 500000 } } } } },\n  \"agent\": { \"a\": { \"model\": \"fake/m\" } }\n}\n",
            )],
            known_limits: None,
            workers_json: r#"{"maxContext":250000,"workers":{"oc":{"runs":"opencode","agent":"a"}}}"#,
        },
        Fixture {
            name: "accented_filenames",
            files: &[
                (
                    "opencode.json",
                    "{\n  \"provider\": { \"fake\": { \"models\": { \"m\": { \"limit\": { \"context\": 500000 } } } } },\n  \"agent\": { \"a\": { \"model\": \"fake/m\" } }\n}\n",
                ),
                ("\u{00e9}.md", "accented\n"),
                ("z.md", "zeta\n"),
                ("E.md", "upper-e\n"),
                ("a.md", "alpha\n"),
            ],
            known_limits: None,
            workers_json: r#"{"maxContext":250000,"workers":{"oc":{"runs":"opencode","agent":"a"}}}"#,
        },
        Fixture {
            name: "known_limits_no_source_config",
            files: &[],
            known_limits: Some(r#"{"fake/m":500000}"#),
            workers_json: r#"{"maxContext":250000,"workers":{"oc":{"runs":"opencode","agent":"a","model":"fake/m"}}}"#,
        },
        Fixture {
            name: "realistic_mixed_config",
            files: &[
                (
                    "opencode.jsonc",
                    "// Realistic owner config with comments, secrets, floats, numeric keys, and multiple workers\n{\n  \"compaction\": { \"auto\": false, \"prune\": false },\n  \"providers\": {\n    \"deepseek\": {\n      \"options\": { \"apiKey\": \"sk-secret-123\", \"timeout\": 30.0 },\n      \"models\": {\n        \"deepseek-flash\": {\n          \"limit\": { \"context\": 500000, \"input\": 300000, \"output\": 12000 },\n          \"variants\": { \"2\": { \"temp\": 0.0 }, \"1\": { \"temp\": 1.0 } }\n        }\n      }\n    }\n  },\n  \"agents\": {\n    \"flash\": { \"model\": \"deepseek/deepseek-flash\" },\n    \"tight\": { \"model\": \"deepseek/deepseek-flash\" }\n  }\n}\n",
                ),
                ("agents/caf\u{00e9}.md", "# cafe\n"),
                ("agents/caz.md", "# caz\n"),
            ],
            known_limits: None,
            workers_json: r#"{"maxContext":250000,"workers":{"w1":{"runs":"opencode","agent":"flash"},"w2":{"runs":"opencode","agent":"tight","maxContext":175000.0},"w3":{"runs":"opencode","agent":"flash","maxContext":0}}}"#,
        },
    ];

    for fx in fixtures {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let home = dir.path().join("home");
        let state = dir.path().join("state");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&state).unwrap();

        for (rel, content) in fx.files {
            let p = src.join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&p, content).unwrap();
        }
        let workers_file = home.join("workers.json");
        fs::write(&workers_file, fx.workers_json).unwrap();

        let js_root = home.join("job-service");
        let gen_file = js_root.join("generation.json");
        let limits_file = js_root.join("model-limits.json");
        let cfg_name = if fx.files.iter().any(|(n, _)| *n == "opencode.jsonc") {
            "opencode.jsonc"
        } else {
            "opencode.json"
        };
        let cfg_dst = js_root.join("config").join(cfg_name);

        let reset_js_root = || {
            let _ = fs::remove_dir_all(&js_root);
            fs::create_dir_all(&js_root).unwrap();
            if let Some(lim) = fx.known_limits {
                fs::write(&limits_file, lim).unwrap();
            }
            // Expired synthetic launch forces immediate standalone fallback without spawning a service.
            fs::write(
                &gen_file,
                r#"{"hash":"seed","files":[],"pid":null,"launch":"expired","requested":1}"#,
            )
            .unwrap();
        };

        // 1. Run Node generator.
        reset_js_root();
        let script = format!(
            "import {{ acquire }} from {:?}; const l = await acquire({{ waitForConfig: false }}); l.release();",
            job_service_url
        );
        let node_out = Command::new(&node)
            .args(["--input-type=module", "-e", &script])
            .env("WORKERS_HOME", &home)
            .env("OPENCODE_CONFIG_DIR", &src)
            .env("WORKERS_FILE", &workers_file)
            .env("OPENCODE_EXE", "nonexistent-opencode-exe")
            .output()
            .expect("run Node job-service.mjs");
        assert!(
            node_out.status.success(),
            "[{}] Node generator failed: {}",
            fx.name,
            String::from_utf8_lossy(&node_out.stderr)
        );
        let node_gen: Value =
            serde_json::from_str(&fs::read_to_string(&gen_file).unwrap()).unwrap();
        let node_hash = node_gen["hash"].as_str().unwrap().to_string();
        let node_bytes = fs::read(&cfg_dst).expect("Node wrote generated config");

        // 2. Run Rust generator on exact same paths via `workers-bridge auth status`
        // (invokes Profile::acquire -> snapshot -> install_generation directly).
        reset_js_root();
        let _rust_out = Command::new(&rust_bin)
            .args(["auth", "status"])
            .env("WORKERS_STATE_DIR", &state)
            .env("WORKERS_HOME", &home)
            .env("WORKERS_FILE", &workers_file)
            .env("OPENCODE_CONFIG_DIR", &src)
            .env("OPENCODE_EXE", "nonexistent-opencode-exe")
            .output()
            .expect("run Rust workers-bridge auth status");
        let rust_gen: Value =
            serde_json::from_str(&fs::read_to_string(&gen_file).unwrap()).unwrap();
        let rust_hash = rust_gen["hash"].as_str().unwrap().to_string();
        assert_ne!(
            rust_hash, "seed",
            "[{}] Rust did not install generation",
            fx.name
        );
        let rust_bytes = fs::read(&cfg_dst).expect("Rust wrote generated config");

        assert_eq!(
            String::from_utf8_lossy(&rust_bytes),
            String::from_utf8_lossy(&node_bytes),
            "[{}] generated {cfg_name} bytes differ between Rust and Node",
            fx.name
        );
        // The hash covers the files in name order. Only Windows has the ICU collation Node uses, so
        // elsewhere names with accents may sort differently.
        if cfg!(windows) || fx.files.iter().all(|(name, _)| name.is_ascii()) {
            assert_eq!(
                rust_hash, node_hash,
                "[{}] generation hash differs between Rust and Node",
                fx.name
            );
        }
    }
}
