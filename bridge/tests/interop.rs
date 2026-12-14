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
        rust_srv.rpc_raw("initialize", init_params.clone()),
        node_srv.rpc_raw("initialize", init_params),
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
        rust_srv.rpc_raw("server/discover", modern_meta.clone()),
        node_srv.rpc_raw("server/discover", modern_meta.clone()),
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
}
