//! Starting the real gateway (as a process, on an ephemeral port, with fake-claude as its CLI,
//! and fake-codex as its Codex CLI when a test asks for one), talking HTTP to it, and checking
//! processes.

#![allow(dead_code)]

pub mod cf;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

pub const KEY: &str = "test-key-0123456789abcdef0123456789abcdef";
/// Set on the gateway; must never reach the CLI.
pub const CANARY: &str = "GATEWAY_TEST_CANARY";
pub const API_KEY: &str = "sk-test-anthropic-key-not-real";

/// The model the tests' Codex CLI serves, and the options that offer it.
pub const CODEX_MODEL: &str = "gpt-test";

pub fn codex_args() -> [&'static str; 4] {
    ["--codex", env!("CARGO_BIN_EXE_fake-codex"), "--codex-model", CODEX_MODEL]
}

/// The model the tests' Antigravity CLI serves, and the options that offer it.
pub const AGY_MODEL: &str = "gemini-4-neon";

pub fn agy_args() -> [&'static str; 4] {
    ["--agy", env!("CARGO_BIN_EXE_fake-agy"), "--agy-model", AGY_MODEL]
}

pub fn unique_dir() -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "model-gateway-test-{}-{}-{nanos}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

pub struct Gateway {
    child: Child,
    pub addr: SocketAddr,
    pub dir: PathBuf,
    log: Arc<Mutex<String>>,
}

fn command(dir: &PathBuf, args: &[&str], key: Option<&str>) -> Command {
    let mut cmd = program();
    cmd.args(["--port", "0", "--claude", env!("CARGO_BIN_EXE_fake-claude")])
        .args(args)
        .env("CLAUDE_CONFIG_DIR", dir)
        // Where fake-codex finds the script even when an Images run has a private CODEX_HOME.
        .env("XDG_DATA_HOME", dir)
        .env("CODEX_HOME", dir)
        .env("OPENAI_API_KEY", "sk-test-openai-key-not-real")
        .env(CANARY, "canary-value-7781")
        .env("ANTHROPIC_API_KEY", API_KEY)
        .env("CLAUDE_CODE_OAUTH_TOKEN", "oauth-token-not-passed")
        .env_remove("MODEL_GATEWAY_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if !args.contains(&"--state-dir") {
        cmd.arg("--state-dir").arg(dir.join("state"));
    }
    if args.contains(&env!("CARGO_BIN_EXE_fake-agy")) {
        // AGY keeps its own database below the platform home, including on Windows.
        cmd.env("HOME", dir).env("USERPROFILE", dir);
    }
    if let Some(key) = key {
        cmd.env("MODEL_GATEWAY_KEY", key);
    }
    cmd
}

/// The gateway's program, cut off from the files and secrets of whoever runs the tests. Every
/// place it looks for something by default (the operator's config file, which may name a remote
/// gateway and send a command out through ssh; the keys file; the state directory, where a real
/// gateway's admin channel is found) is moved into a directory that does not exist, and no key
/// or Cloudflare token comes from the environment. Every test that runs the program starts it
/// through here; a test that wants one of these sets it again after.
pub fn program() -> Command {
    let nowhere = std::env::temp_dir().join("model-gateway-test-no-profile");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_model-gateway"));
    for name in ["APPDATA", "LOCALAPPDATA", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "HOME"] {
        cmd.env(name, &nowhere);
    }
    cmd.env_remove(model_gateway::cloudflare::TOKEN_ENV).env_remove("MODEL_GATEWAY_KEY");
    cmd
}

/// An operator command (`status`, `keys`, ...): the program as [`program`] starts it.
pub fn operator_command() -> Command {
    program()
}

impl Gateway {
    pub fn start(script: Value, args: &[&str], key: Option<&str>) -> Gateway {
        let dir = unique_dir();
        std::fs::write(dir.join("script.json"), script.to_string()).unwrap();
        let mut child = command(&dir, args, key).spawn().unwrap();
        let stderr = child.stderr.take().unwrap();
        let log = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = mpsc::channel();
        let sink = log.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if let Some(rest) = line.split("listening on http://").nth(1) {
                    let addr = rest.split('/').next().unwrap_or("").to_string();
                    let _ = tx.send(addr);
                }
                let mut log = sink.lock().unwrap();
                log.push_str(&line);
                log.push('\n');
            }
        });
        let addr = rx.recv_timeout(Duration::from_secs(30)).expect("the gateway did not start");
        Gateway { child, addr: addr.parse().unwrap(), dir, log }
    }

    pub fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    pub fn request(&self, method: &str, path: &str, key: Option<&str>, body: Option<&str>) -> Resp {
        request(self.addr, method, path, key, body)
    }

    pub fn chat(&self, key: Option<&str>, body: &Value) -> Resp {
        self.request("POST", "/v1/chat/completions", key, Some(&body.to_string()))
    }

    /// The records fake-claude wrote, one per run.
    pub fn records(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&self.dir).unwrap().flatten() {
            let name = entry.file_name().into_string().unwrap_or_default();
            if name.starts_with("run-") && name.ends_with(".json") {
                if let Ok(text) = std::fs::read_to_string(entry.path()) {
                    if let Ok(v) = serde_json::from_str(&text) {
                        out.push(v);
                    }
                }
            }
        }
        out
    }

    /// Waits until `n` runs have written their records.
    pub fn wait_records(&self, n: usize) -> Vec<Value> {
        let start = Instant::now();
        loop {
            let records = self.records();
            if records.len() >= n || start.elapsed() > Duration::from_secs(20) {
                return records;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Waits for a line of the log: what the gateway wrote before it answered may be read here
    /// only after the answer.
    pub fn wait_log(&self, text: &str) -> bool {
        let start = Instant::now();
        while !self.log().contains(text) {
            if start.elapsed() > Duration::from_secs(20) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    /// Every fake-claude process this gateway started is gone (waits a little).
    pub fn assert_no_cli_left(&self) {
        for record in self.records() {
            let pid = record["pid"].as_u64().unwrap() as u32;
            assert!(wait_gone(pid, Duration::from_secs(15)), "fake CLI {pid} is still running");
        }
        // Each run logs its end after its process is gone and its directory removed.
        let runs = self.records().len();
        let start = Instant::now();
        while self.log().matches("run ended:").count() < runs {
            assert!(start.elapsed() < Duration::from_secs(15), "a run did not end");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Waits for the gateway to exit by itself (after a signal); returns its log.
    pub fn wait_exit(mut self, within: Duration) -> Option<String> {
        let start = Instant::now();
        while start.elapsed() < within {
            if let Ok(Some(_)) = self.child.try_wait() {
                std::thread::sleep(Duration::from_millis(100));
                return Some(self.log());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    pub fn stop(mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        std::thread::sleep(Duration::from_millis(100));
        self.log()
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        // Let runs that are finishing clean up (process, directory) before the gateway is killed.
        let start = Instant::now();
        while self.log().matches("run ended:").count() < self.records().len()
            && start.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Runs the gateway expecting it to refuse to start; returns its exit code and output.
pub fn start_fails(args: &[&str], key: Option<&str>) -> (Option<i32>, String) {
    let dir = unique_dir();
    let out = command(&dir, args, key).output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[derive(Debug)]
pub struct Resp {
    pub status: u16,
    pub head: String,
    pub body: String,
}

impl Resp {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(field, _)| field.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|_| panic!("not JSON: {}", self.body))
    }
}

pub fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: Option<&str>,
    close: bool,
) -> TcpStream {
    let auth = key.map(|k| format!("Authorization: Bearer {k}\r\n")).unwrap_or_default();
    send_with(addr, method, path, &auth, body, close)
}

/// `headers` are whole header lines, each ending in `\r\n`.
pub fn send_with(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &str,
    body: Option<&str>,
    close: bool,
) -> TcpStream {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let body = body.unwrap_or("");
    let connection = if close { "close" } else { "keep-alive" };
    // The gateway's own address, as a client on this machine names it, unless the test names one.
    let host = if headers.to_ascii_lowercase().contains("host:") { String::new() } else { format!("Host: {addr}\r\n") };
    let request = format!(
        "{method} {path} HTTP/1.1\r\n{host}{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: {connection}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    stream
}

/// One request from the given local address. `headers`: whole header lines, each ending `\r\n`.
pub fn from(source: &str, addr: SocketAddr, method: &str, path: &str, headers: &str, body: Option<&str>) -> Resp {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(format!("{source}:0").parse().unwrap()).unwrap();
        let mut stream = socket.connect(addr).await.unwrap();
        let body = body.unwrap_or("");
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(60), stream.read_to_end(&mut raw)).await;
        parse_response(&raw)
    })
}

pub fn request(addr: SocketAddr, method: &str, path: &str, key: Option<&str>, body: Option<&str>) -> Resp {
    let auth = key.map(|k| format!("Authorization: Bearer {k}\r\n")).unwrap_or_default();
    request_with(addr, method, path, &auth, body)
}

pub fn request_with(addr: SocketAddr, method: &str, path: &str, headers: &str, body: Option<&str>) -> Resp {
    let mut stream = send_with(addr, method, path, headers, body, true);
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    parse_response(&raw)
}

/// A Messages request as the client's Anthropic adapter sends it (`x-api-key`, `anthropic-version`).
pub fn messages(addr: SocketAddr, key: Option<&str>, body: &Value) -> Resp {
    let mut headers = String::from("anthropic-version: 2026-10-21\r\n");
    if let Some(k) = key {
        headers.push_str(&format!("x-api-key: {k}\r\n"));
    }
    request_with(addr, "POST", "/v1/messages", &headers, Some(&body.to_string()))
}

/// What an Anthropic stream said: text, `(id, name, input json)` calls, the stop reason, an
/// error, whether `message_stop` came, and the usage of `message_delta`.
pub fn read_anthropic_sse(body: &str) -> (Streamed, Value) {
    let mut out = Streamed::default();
    let mut usage = Value::Null;
    let mut by_index: Vec<(u64, usize)> = Vec::new();
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data: ") else { continue };
        let v: Value = serde_json::from_str(data).unwrap();
        match v["type"].as_str().unwrap_or("") {
            "content_block_start" if v["content_block"]["type"] == "tool_use" => {
                by_index.push((v["index"].as_u64().unwrap(), out.calls.len()));
                let b = &v["content_block"];
                out.calls.push((b["id"].as_str().unwrap().into(), b["name"].as_str().unwrap().into(), String::new()));
            }
            "content_block_delta" => {
                let d = &v["delta"];
                if let Some(t) = d["text"].as_str() {
                    out.text.push_str(t);
                }
                if let Some(p) = d["partial_json"].as_str() {
                    let index = v["index"].as_u64().unwrap();
                    let at = by_index.iter().find(|(i, _)| *i == index).unwrap().1;
                    out.calls[at].2.push_str(p);
                }
            }
            "message_delta" => {
                out.finish = v["delta"]["stop_reason"].as_str().map(str::to_owned);
                usage = v["usage"].clone();
            }
            "message_stop" => out.done = true,
            "error" => out.error = v["error"]["message"].as_str().map(str::to_owned),
            _ => {}
        }
    }
    (out, usage)
}

pub fn parse_response(raw: &[u8]) -> Resp {
    let text = String::from_utf8_lossy(raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let body = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        dechunk(body.as_bytes())
    } else {
        body.to_string()
    };
    Resp { status, head: head.to_string(), body }
}

fn dechunk(mut body: &[u8]) -> String {
    let mut out = Vec::new();
    while let Some(pos) = body.windows(2).position(|w| w == b"\r\n") {
        let size = String::from_utf8_lossy(&body[..pos]).trim().to_string();
        let Ok(n) = usize::from_str_radix(&size, 16) else { break };
        let rest = &body[pos + 2..];
        if n == 0 || rest.len() < n {
            break;
        }
        out.extend_from_slice(&rest[..n]);
        body = rest.get(n + 2..).unwrap_or(&[]);
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What a streamed answer said.
#[derive(Debug, Default)]
pub struct Streamed {
    pub text: String,
    pub calls: Vec<(String, String, String)>,
    pub finish: Option<String>,
    pub error: Option<String>,
    pub done: bool,
}

pub fn read_sse(body: &str) -> Streamed {
    let mut out = Streamed::default();
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data: ") else { continue };
        if data == "[DONE]" {
            out.done = true;
            continue;
        }
        let v: Value = serde_json::from_str(data).unwrap();
        if let Some(m) = v["error"]["message"].as_str() {
            out.error = Some(m.to_string());
            continue;
        }
        let choice = &v["choices"][0];
        if let Some(t) = choice["delta"]["content"].as_str() {
            out.text.push_str(t);
        }
        if let Some(calls) = choice["delta"]["tool_calls"].as_array() {
            for c in calls {
                let index = c["index"].as_u64().unwrap() as usize;
                if out.calls.len() <= index {
                    out.calls.resize(index + 1, Default::default());
                }
                let slot = &mut out.calls[index];
                if let Some(id) = c["id"].as_str() {
                    slot.0 = id.to_string();
                }
                if let Some(name) = c["function"]["name"].as_str() {
                    slot.1 = name.to_string();
                }
                if let Some(args) = c["function"]["arguments"].as_str() {
                    slot.2.push_str(args);
                }
            }
        }
        if let Some(f) = choice["finish_reason"].as_str() {
            out.finish = Some(f.to_string());
        }
    }
    out
}

pub fn pid_alive(pid: u32) -> bool {
    if cfg!(windows) {
        // Every process these tests ask about is a fake CLI. Windows gives the number of a
        // process that has ended to the next one at once, so on a busy machine a number alone
        // may name some other program by the time it is looked at.
        ["fake-claude.exe", "fake-codex.exe", "fake-agy.exe"].iter().any(|image| {
            let out = Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/FI", &format!("IMAGENAME eq {image}"), "/NH", "/FO", "CSV"])
                .output();
            match out {
                Ok(o) => String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")),
                Err(_) => true,
            }
        })
    } else if std::path::Path::new("/proc/self/stat").exists() {
        // Linux: a process that has exited but was not yet waited for (a zombie, as an orphan is
        // for a moment, or for good where nothing reaps orphans, as in some containers) is gone
        // for these tests. Its state follows the last ')' of its stat line.
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => !stat.rsplit(')').next().is_some_and(|rest| rest.trim_start().starts_with('Z')),
            Err(_) => false,
        }
    } else {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(true)
    }
}

pub fn wait_gone(pid: u32, within: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < within {
        if !pid_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    !pid_alive(pid)
}

pub fn user(text: &str) -> Value {
    json!({"role": "user", "content": text})
}

pub fn tools() -> Value {
    json!([
        {"type": "function", "function": {"name": "search_mail", "description": "Search the mailbox.",
            "parameters": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}}},
        {"type": "function", "function": {"name": "list_folders", "description": "List the folders.",
            "parameters": {"type": "object", "properties": {}}}}
    ])
}

/// The scenario steps for "two tools, then echo the results".
pub fn two_tool_steps() -> Value {
    json!([
        {"text": "Let me look. "},
        {"tools": [{"name": "search_mail", "input": {"query": "invoice"}}, {"name": "list_folders", "input": {}}]},
        {"echo": true}
    ])
}

/// The follow-up request: the assistant turn with the calls, then results in the given order.
pub fn follow_up(
    first: &[Value],
    calls: &[(String, String, String)],
    results: &[(usize, &str)],
    stream: bool,
) -> Value {
    let mut messages = first.to_vec();
    let tool_calls: Vec<Value> = calls
        .iter()
        .map(|(id, name, args)| json!({"id": id, "type": "function", "function": {"name": name, "arguments": args}}))
        .collect();
    messages.push(json!({"role": "assistant", "content": null, "tool_calls": tool_calls}));
    for (i, text) in results {
        messages.push(json!({"role": "tool", "tool_call_id": calls[*i].0, "content": text}));
    }
    json!({"model": "haiku", "stream": stream, "messages": messages, "tools": tools()})
}

pub fn calls_of_whole(v: &Value) -> Vec<(String, String, String)> {
    v["choices"][0]["message"]["tool_calls"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|c| {
                    (
                        c["id"].as_str().unwrap().to_string(),
                        c["function"]["name"].as_str().unwrap().to_string(),
                        c["function"]["arguments"].as_str().unwrap().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}
