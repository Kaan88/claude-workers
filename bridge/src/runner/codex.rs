use crate::{
    config::{
        codex_model, codex_model_window, codex_ref, compute_context_cap, effective_max_context,
        is_uuid, js_num, WorkerEntry, VERSION,
    },
    job::{finish_job, JobArgs, JobCancel, SteerRequest},
    mcp::ServerState,
    state::{
        attach_child_job, cap, clean_text, flight_phrase, idle_reason, idle_verdict, kill_job_tree,
        now_ms, resume_note, secs, stats_line, strip_ansi, tool_label, InFlight, JobMessage,
        JobState, QuotaWriter, LAST_TEXT_MAX,
    },
};
use regex::{Regex, RegexBuilder};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    env,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, OnceLock},
    time::{Duration, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{mpsc, oneshot, Mutex, Notify},
};
use workers_core::{
    identity::{
        check_match, kill_verified_tree, process_birth, process_descendants, ProcessMatch,
        ProcessRecord,
    },
    paths::home_path,
    quota::parse_codex_quota,
};

pub const CODEX_READ_ONLY_NOTE: &str = "READ-ONLY TASK: do not create, modify or delete any files in the working directory and do not run state-changing commands. Generating an image with your built-in image tool is still allowed when the task asks for one: leave it where the tool saved it and give its full path.";

pub const CODEX_SANDBOX_NOTE: &str = "SANDBOX: your commands can write only inside the working folder and your temp folder. A build or tool that writes elsewhere (for example Cargo's shared build folder set in ~/.cargo/config.toml, or a package cache) fails in the sandbox with \"Access is denied\" or \"Operation not permitted\". Run such commands with escalated permissions (outside the sandbox) and a one-line justification; the reviewer approves them. Do not move or redirect build folders to get around this.";

const CODEX_QUOTA_MARKER: &str = "account/rateLimits/updated";
pub const CODEX_STEER_WINDOW_MS: u64 = 8500;

pub fn codex_relay_window_ok(deadline_ms: u64, now_ms: u64) -> bool {
    deadline_ms.saturating_sub(now_ms) >= CODEX_STEER_WINDOW_MS
}

pub fn is_image_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".gif")
        || lower.ends_with(".webp")
}

pub fn codex_home() -> PathBuf {
    env::var("CODEX_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_path().join(".codex"))
}

/// Ports `server.mjs:codexCommand`: unwraps shell invocations (`pwsh -Command '...'`, `bash -lc "..."`, `cmd /c "..."`).
pub fn codex_command(command: &str) -> String {
    static HEAD_RE: OnceLock<Regex> = OnceLock::new();
    static PS_FLAG_RE: OnceLock<Regex> = OnceLock::new();
    static CMD_FLAG_RE: OnceLock<Regex> = OnceLock::new();
    static SH_FLAG_RE: OnceLock<Regex> = OnceLock::new();

    let trimmed = command.trim();
    let head_re = HEAD_RE.get_or_init(|| {
        RegexBuilder::new(
            r#"^(?:"(?:[^"]*[\\/])?(pwsh|powershell|bash|zsh|sh|cmd)(?:\.exe)?"|(?:[^"\s]*[\\/])?(pwsh|powershell|bash|zsh|sh|cmd)(?:\.exe)?)\s+([\s\S]+)$"#,
        )
        .case_insensitive(true)
        .build()
        .expect("valid head regex")
    });
    let Some(caps) = head_re.captures(trimmed) else {
        return command.to_string();
    };
    let shell = caps
        .get(1)
        .or_else(|| caps.get(2))
        .map(|m| m.as_str().to_ascii_lowercase())
        .unwrap_or_default();
    let after_shell = caps.get(3).map(|m| m.as_str()).unwrap_or("");
    let is_ps = shell == "pwsh" || shell == "powershell";
    let is_cmd = shell == "cmd";

    // One token per flag (CodeQL-safe: no ambiguous split, linear time).
    let flag_re = if is_ps {
        PS_FLAG_RE.get_or_init(|| {
            RegexBuilder::new(r"^(?:-\w+\s+)*-(?:command|c)\s+([\s\S]+)$")
                .case_insensitive(true)
                .build()
                .expect("valid ps flag regex")
        })
    } else if is_cmd {
        CMD_FLAG_RE.get_or_init(|| {
            RegexBuilder::new(r"^(?:/[a-z]\s+)*/c\s+([\s\S]+)$")
                .case_insensitive(true)
                .build()
                .expect("valid cmd flag regex")
        })
    } else {
        SH_FLAG_RE.get_or_init(|| {
            Regex::new(r"^(?:-\S+\s+)*-[a-z]*c\s+([\s\S]+)$").expect("valid sh flag regex")
        })
    };

    let Some(flag_caps) = flag_re.captures(after_shell) else {
        return command.to_string();
    };
    let rest = flag_caps.get(1).map(|m| m.as_str()).unwrap_or("");
    let chars: Vec<char> = rest.chars().collect();
    if chars.is_empty() {
        return rest.to_string();
    }

    if chars[0] == '\'' && !is_cmd {
        let mut out = String::new();
        let mut i = 1;
        while i < chars.len() {
            if chars[i] == '\'' {
                if is_ps && i + 1 < chars.len() && chars[i + 1] == '\'' {
                    out.push('\'');
                    i += 2;
                    continue;
                }
                return if i == chars.len() - 1 {
                    out
                } else {
                    rest.to_string()
                };
            }
            out.push(chars[i]);
            i += 1;
        }
        return rest.to_string();
    }

    if chars[0] == '"' {
        let mut out = String::new();
        let mut i = 1;
        while i < chars.len() {
            if is_ps
                && chars[i] == '`'
                && i + 1 < chars.len()
                && matches!(chars[i + 1], '"' | '`' | '$')
            {
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if !is_ps
                && !is_cmd
                && chars[i] == '\\'
                && i + 1 < chars.len()
                && matches!(chars[i + 1], '"' | '\\' | '$' | '`')
            {
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if chars[i] == '"' {
                if is_ps && i + 1 < chars.len() && chars[i + 1] == '"' {
                    out.push('"');
                    i += 2;
                    continue;
                }
                return if i == chars.len() - 1 {
                    out
                } else {
                    rest.to_string()
                };
            }
            out.push(chars[i]);
            i += 1;
        }
        return rest.to_string();
    }

    rest.to_string()
}

/// Ports `server.mjs:codexImages`.
pub fn codex_images(session: &str, since_ms: u64, home: &Path) -> Vec<String> {
    if !is_uuid(session) {
        return Vec::new();
    }
    let dir = home.join("generated_images").join(session);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(fname) = name.to_str() else {
            continue;
        };
        if !is_image_file(fname) {
            continue;
        }
        let full = dir.join(fname);
        let mtime = fs::metadata(&full)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        if mtime >= since_ms {
            out.push(full.to_string_lossy().into_owned());
        }
    }
    out.sort();
    out
}

/// Ports `server.mjs:codexEnv`.
pub fn codex_env(
    cwd: &Path,
    temp: Option<&Path>,
    net_env: &[(&str, String)],
    job_id: Option<&str>,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (k, v) in env::vars() {
        let upper = k.to_ascii_uppercase();
        if upper.starts_with("CLAUDE")
            || upper.starts_with("ANTHROPIC_")
            || upper.starts_with("WORKERS_PROVIDER_")
            || upper == "OPENCODE_PASSWORD"
            || upper == "OPENCODE_SERVER_PASSWORD"
            || upper == "PWD"
            || (temp.is_some() && matches!(upper.as_str(), "TEMP" | "TMP" | "TMPDIR"))
            || (job_id.is_some() && upper == "WORKERS_INSIDE_WORKER")
            || net_env.iter().any(|(nk, _)| nk.eq_ignore_ascii_case(&k))
        {
            continue;
        }
        out.push((k, v));
    }
    out.push(("PWD".into(), cwd.to_string_lossy().into_owned()));
    if let Some(t) = temp {
        let ts = t.to_string_lossy().into_owned();
        out.push(("TEMP".into(), ts.clone()));
        out.push(("TMP".into(), ts.clone()));
        out.push(("TMPDIR".into(), ts));
    }
    for (k, v) in net_env {
        out.push(((*k).to_string(), v.clone()));
    }
    if let Some(id) = job_id {
        out.push(("WORKERS_INSIDE_WORKER".into(), id.to_string()));
    }
    out
}

/// Ports `server.mjs:ghToken`. Honors `FAKE_GH_TOKEN` in tests (no-op in production).
pub fn gh_token() -> String {
    if let Ok(fake) = env::var("FAKE_GH_TOKEN") {
        if !fake.is_empty() {
            return fake.trim().to_string();
        }
    }
    let mut cmd = std::process::Command::new("gh");
    cmd.args(["auth", "token"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(mut child) = cmd.spawn() else {
        return String::new();
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return String::new();
                }
                let mut buf = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    let _ = std::io::Read::read_to_string(&mut stdout, &mut buf);
                }
                return buf.trim().to_string();
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return String::new();
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => return String::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CodexLaunchSpec {
    pub args: Vec<String>,
    pub prompt: String,
    pub net_env: Vec<(&'static str, String)>,
    pub model: String,
    pub effort: String,
    pub session: String,
    pub images: Vec<String>,
    pub sandbox: &'static str,
    pub approval_policy: &'static str,
    pub approvals_reviewer: Option<&'static str>,
    pub codex_limit: Option<u64>,
}

#[allow(clippy::too_many_arguments)]
/// Builds `codex app-server` CLI args, policy, net env, and prompt (ports `server.mjs:2653-2685`).
pub fn codex_build_spec(
    allow_edits: bool,
    model_ref: &str,
    effort: &str,
    session: &str,
    files: &[String],
    prompt: &str,
    worker: Option<&WorkerEntry>,
    token: &str,
    codex_limit: Option<u64>,
) -> CodexLaunchSpec {
    let mut args = vec!["app-server".to_string()];
    let push_c = |args: &mut Vec<String>, k: &str, v: Value| {
        args.push("-c".into());
        args.push(format!("{k}={v}"));
    };

    let net = allow_edits || worker.is_some_and(|w| w.network);
    let sandbox = if net { "workspace-write" } else { "read-only" };
    let approval_policy = if allow_edits { "on-request" } else { "never" };
    let approvals_reviewer = if allow_edits {
        Some("auto_review")
    } else {
        None
    };

    push_c(&mut args, "sandbox_mode", json!(sandbox));
    push_c(&mut args, "approval_policy", json!(approval_policy));
    if let Some(rev) = approvals_reviewer {
        push_c(&mut args, "approvals_reviewer", json!(rev));
    }

    let mut net_env: Vec<(&'static str, String)> = Vec::new();
    if net {
        push_c(
            &mut args,
            "sandbox_workspace_write.network_access",
            json!(true),
        );
        if !token.is_empty() {
            net_env.push(("GH_TOKEN", token.to_string()));
            net_env.push(("GIT_CONFIG_COUNT", "2".into()));
            net_env.push(("GIT_CONFIG_KEY_0", "http.sslBackend".into()));
            net_env.push(("GIT_CONFIG_VALUE_0", "openssl".into()));
            net_env.push((
                "GIT_CONFIG_KEY_1",
                "credential.https://github.com.helper".into(),
            ));
            net_env.push(("GIT_CONFIG_VALUE_1", "!gh auth git-credential".into()));
        }
        push_c(
            &mut args,
            "shell_environment_policy.ignore_default_excludes",
            json!(true),
        );
    }

    let selected_model = codex_model(model_ref).to_string();
    if !selected_model.is_empty() {
        push_c(&mut args, "model", json!(selected_model));
    }
    if !effort.is_empty() {
        push_c(&mut args, "model_reasoning_effort", json!(effort));
    }
    if let Some(limit) = codex_limit {
        push_c(&mut args, "model_auto_compact_token_limit", json!(limit));
    }

    let mut images = Vec::new();
    let mut others = Vec::new();
    for f in files {
        if is_image_file(f) {
            images.push(f.clone());
        } else {
            others.push(f.clone());
        }
    }

    let mut full_prompt = prompt.to_string();
    if let Some(instr) = worker
        .map(|w| w.instructions.as_str())
        .filter(|s| !s.is_empty())
    {
        if session.is_empty() {
            full_prompt = format!("{instr}\n\n{full_prompt}");
        }
    }
    if allow_edits {
        full_prompt = format!("{CODEX_SANDBOX_NOTE}\n\n{full_prompt}");
    }
    if !others.is_empty() {
        full_prompt = format!(
            "{full_prompt}\n\nFiles to read first:\n{}",
            others.join("\n")
        );
    }

    CodexLaunchSpec {
        args,
        prompt: full_prompt,
        net_env,
        model: selected_model,
        effort: effort.to_string(),
        session: session.to_string(),
        images,
        sandbox,
        approval_policy,
        approvals_reviewer,
        codex_limit,
    }
}

pub fn stdin_for_codex(text: &str, allow_edits: bool) -> String {
    if allow_edits {
        text.to_string()
    } else {
        format!("{CODEX_READ_ONLY_NOTE}\n\n{text}")
    }
}

fn make_codex_temp(state_dir: &Path, job_id: &str) -> std::io::Result<PathBuf> {
    let base = state_dir.join("codex-tmp");
    fs::create_dir_all(&base)?;
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    for _ in 0..32 {
        let mut buf = [0u8; 6];
        let _ = getrandom::fill(&mut buf);
        let suffix: String = buf
            .iter()
            .map(|&b| CHARS[(b as usize) % CHARS.len()] as char)
            .collect();
        let candidate = base.join(format!("{job_id}-{suffix}"));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate unique codex-tmp directory",
    ))
}

fn remove_codex_temp(temp: &Path) {
    let _ = fs::remove_dir_all(temp);
}

#[derive(Debug, Clone)]
pub enum CodexTreeState {
    NotCaptured,
    Unverified,
    Captured(Vec<ProcessRecord>),
}

/// Ports `server.mjs:cleanupCodexTemp`.
pub async fn cleanup_codex_temp(
    temp: &Path,
    tree: &CodexTreeState,
    is_closed: impl Fn() -> bool,
    turn_requested: bool,
) {
    match tree {
        CodexTreeState::Unverified => return,
        CodexTreeState::NotCaptured if turn_requested => return,
        _ => {}
    }
    let records: &[ProcessRecord] = match tree {
        CodexTreeState::Captured(list) => list.as_slice(),
        _ => &[],
    };
    for _ in 0..30 {
        let active = !is_closed()
            || records
                .iter()
                .any(|r| check_match(r.pid, &r.birth) != ProcessMatch::Dead);
        if !active {
            remove_codex_temp(temp);
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub struct CodexAcc {
    pub texts: Vec<String>,
    pub final_text: Option<String>,
    pub errors: Vec<String>,
    pub tokens: u64,
    pub reasoning: u64,
    pub stderr: String,
    pub tools: usize,
    pub peak_idle: u64,
    pub flights: HashMap<String, InFlight>,
}

impl CodexAcc {
    pub fn new() -> Self {
        Self {
            texts: Vec::new(),
            final_text: None,
            errors: Vec::new(),
            tokens: 0,
            reasoning: 0,
            stderr: String::new(),
            tools: 0,
            peak_idle: 0,
            flights: HashMap::new(),
        }
    }

    fn first_flight(&self) -> Option<&InFlight> {
        self.flights.values().next()
    }
}

/// Ports `server.mjs:absorbCodex`.
pub fn absorb_codex(state: &mut JobState, acc: &mut CodexAcc, ev: &Value) {
    let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
    if ev_type == "thread.started" {
        if let Some(tid) = ev
            .get("thread_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if state.session.is_empty() {
                state.session = tid.to_string();
            }
        }
    }
    if let Some(item) = ev.get("item").and_then(Value::as_object) {
        if ev_type == "item.started" || ev_type == "item.completed" {
            let ended = ev_type == "item.completed";
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
            let call: Option<(String, Option<String>)> = match item_type {
                "command_execution" => {
                    let cmd = item.get("command").and_then(Value::as_str).unwrap_or("");
                    let unwrapped = codex_command(cmd);
                    Some(("shell".into(), (!unwrapped.is_empty()).then_some(unwrapped)))
                }
                "mcp_tool_call" => {
                    let server = item
                        .get("server")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("mcp");
                    let tool = item
                        .get("tool")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("tool");
                    Some((format!("{server}.{tool}"), None))
                }
                "web_search" => {
                    let query = item
                        .get("query")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    Some(("web_search".into(), query))
                }
                "file_change" => {
                    let path = item
                        .get("changes")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(|c| c.get("path"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    Some(("apply_patch".into(), path))
                }
                _ => None,
            };

            if item_type == "agent_message" && ended {
                if let Some(text) = item
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    acc.texts.push(text.to_string());
                    acc.final_text = Some(text.to_string());
                    state.retry = None;
                }
            }
            if let Some((name, detail)) = call {
                let key = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{name}#{}", acc.tools));
                state.last_tool = name.clone();
                if ended {
                    acc.flights.remove(&key);
                    acc.tools += 1;
                } else {
                    acc.flights.insert(
                        key,
                        InFlight {
                            label: tool_label(&name, detail.as_deref()),
                            since: now_ms(),
                            background: None,
                            unknown: None,
                            count: None,
                        },
                    );
                }
            }
            if item_type == "file_change" && ended {
                if let Some(changes) = item.get("changes").and_then(Value::as_array) {
                    for c in changes {
                        if let Some(p) = c.get("path").and_then(Value::as_str) {
                            if !state.files.iter().any(|x| x == p) {
                                state.files.push(p.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    if ev_type == "turn.started" {
        acc.final_text = None;
    }
    if ev_type == "turn.completed" {
        acc.flights.clear();
        if let Some(usage) = ev.get("usage").and_then(Value::as_object) {
            let inp = usage
                .get("input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let out = usage
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let reas = usage
                .get("reasoning_output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            acc.tokens += inp + out;
            acc.reasoning += reas;
        }
    }
    if ev_type == "error" {
        let msg: String = ev
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(160)
            .collect();
        state.retry = (!msg.is_empty()).then_some(msg);
    }
    if ev_type == "turn.failed" {
        let msg: String = ev
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("the turn failed")
            .chars()
            .take(1000)
            .collect();
        acc.errors.push(msg);
    }
}

fn build_stats(s: &mut JobState, acc: &CodexAcc, now: u64) -> String {
    s.extra.insert("tools".into(), json!(acc.tools));
    let last_ev = s.last_event.unwrap_or(now);
    let peak = acc.peak_idle.max(now.saturating_sub(last_ev));
    s.extra.insert("peakIdleMs".into(), json!(peak));
    let running = s.running.unwrap_or(now);
    let waited = running.saturating_sub(s.started);
    let base = stats_line(
        acc.tools,
        now as i64 - s.running.unwrap_or(s.started) as i64,
        peak as i64,
        &s.last_tool,
    );
    if waited >= 1000 {
        format!("{base} · queued {} first", secs(waited as i64))
    } else {
        base
    }
}

fn build_summary(
    s: &mut JobState,
    acc: &CodexAcc,
    status: &str,
    reason: &str,
    note: &str,
    now: u64,
) -> String {
    let last = clean_text(&acc.texts.join("\n\n"));
    let stats_str = build_stats(s, acc, now);
    let session_str = if s.session.is_empty() {
        "(none)".to_string()
    } else {
        format!(
            "{} (pass as `session` to continue or ask what it got done)",
            s.session
        )
    };
    let files_str = if s.files.is_empty() {
        "(none reported)".to_string()
    } else {
        s.files.join(", ")
    };
    let mut lines = vec![
        format!("status: {status} ({reason})"),
        format!("stats: {stats_str}"),
        format!("session: {session_str}"),
        format!("files edited: {files_str}"),
    ];
    if !note.is_empty() {
        lines.insert(3, note.to_string());
    }
    if let Some(n) = s.note.as_deref().filter(|v| !v.is_empty()) {
        lines.push(format!("note: {n}"));
    }
    if !acc.errors.is_empty() {
        let start = acc.errors.len().saturating_sub(3);
        lines.push(format!("errors: {}", acc.errors[start..].join("\n")));
    }
    if let Some(r) = s.retry.as_deref().filter(|v| !v.is_empty()) {
        lines.push(format!("provider retrying ({r})"));
    }
    if !acc.stderr.trim().is_empty() {
        let cleaned = strip_ansi(&acc.stderr);
        let trimmed = cleaned.trim();
        let chars: Vec<char> = trimmed.chars().collect();
        let tail: String = if chars.len() > 800 {
            chars[chars.len() - 800..].iter().collect()
        } else {
            trimmed.to_string()
        };
        lines.push(format!("stderr (tail): {tail}"));
    }
    let last_line = if last.is_empty() {
        "(none)".to_string()
    } else {
        let chars: Vec<char> = last.chars().collect();
        if chars.len() > LAST_TEXT_MAX {
            let tail: String = chars[chars.len() - LAST_TEXT_MAX..].iter().collect();
            format!("…{tail}")
        } else {
            last
        }
    };
    lines.push(format!("last text: {last_line}"));
    lines.push(format!("log: {}", s.log));
    lines.join("\n")
}

#[derive(Debug, Clone)]
struct RpcError {
    code: Option<i64>,
    message: String,
}

enum StdinCmd {
    Write(
        String,
        Option<tokio::time::Instant>,
        oneshot::Sender<std::io::Result<()>>,
    ),
    Close,
}

type PendingRpcMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>>;

struct RpcClient {
    stdin_tx: mpsc::UnboundedSender<StdinCmd>,
    pending: PendingRpcMap,
    next_id: Arc<std::sync::atomic::AtomicU64>,
}

impl RpcClient {
    fn new(stdin_tx: mpsc::UnboundedSender<StdinCmd>) -> Self {
        Self {
            stdin_tx,
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_id: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    async fn send(&self, frame: Value) -> Result<(), String> {
        self.send_with_deadline(frame, None).await
    }

    async fn send_with_deadline(
        &self,
        frame: Value,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<(), String> {
        let mut line = serde_json::to_string(&frame).map_err(|e| e.to_string())?;
        line.push('\n');
        let (tx, rx) = oneshot::channel();
        self.stdin_tx
            .send(StdinCmd::Write(line, deadline, tx))
            .map_err(|_| "Codex stdin closed.".to_string())?;
        let res = match deadline {
            Some(dl) => match tokio::time::timeout_at(dl, rx).await {
                Ok(r) => r,
                Err(_) => return Err("Codex stdin write timed out.".to_string()),
            },
            None => rx.await,
        };
        res.map_err(|_| "Codex stdin closed.".to_string())?
            .map_err(|e| e.to_string())
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, RpcError> {
        // Start the deadline BEFORE writing to stdin so a blocked stdin pipe is covered by
        // the confirmation window (matching Node's timer placement in server.mjs).
        let deadline = timeout.map(|dur| tokio::time::Instant::now() + dur);
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let frame = json!({ "id": id, "method": method, "params": params });
        if let Err(e) = self.send_with_deadline(frame, deadline).await {
            self.pending.lock().await.remove(&id);
            let timed_out = deadline.is_some_and(|dl| tokio::time::Instant::now() >= dl);
            return Err(RpcError {
                code: None,
                message: if timed_out {
                    format!("Codex did not confirm {method}.")
                } else {
                    e
                },
            });
        }
        let res = match deadline {
            Some(dl) => match tokio::time::timeout_at(dl, rx).await {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err(RpcError {
                    code: None,
                    message: "Codex app-server closed the connection.".to_string(),
                }),
                Err(_) => {
                    self.pending.lock().await.remove(&id);
                    Err(RpcError {
                        code: None,
                        message: format!("Codex did not confirm {method}."),
                    })
                }
            },
            None => match rx.await {
                Ok(r) => r,
                Err(_) => Err(RpcError {
                    code: None,
                    message: "Codex app-server closed the connection.".to_string(),
                }),
            },
        };
        res
    }

    async fn fail_all(&self, msg: &str) {
        let mut map = self.pending.lock().await;
        for (_, tx) in map.drain() {
            let _ = tx.send(Err(RpcError {
                code: None,
                message: msg.to_string(),
            }));
        }
    }

    fn close_stdin(&self) {
        let _ = self.stdin_tx.send(StdinCmd::Close);
    }
}

fn is_archived_error(msg: &str, session: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        RegexBuilder::new(r#"\bsession\s+[`'"]?([\da-f-]+)[`'"]?\s+is archived\b"#)
            .case_insensitive(true)
            .build()
            .expect("valid archived regex")
    });
    re.captures(msg)
        .and_then(|c| c.get(1))
        .is_some_and(|m| m.as_str().eq_ignore_ascii_case(session))
}

fn is_unsupported_unarchive_error(err: &RpcError) -> bool {
    if err.code == Some(-32601) {
        return true;
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        RegexBuilder::new(
            r"(?:unknown|unrecognized|unsupported) (?:method|variant).*thread/unarchive",
        )
        .case_insensitive(true)
        .build()
        .expect("valid unarchive regex")
    });
    re.is_match(&err.message)
}

fn input_text(text: &str) -> Value {
    json!({ "type": "text", "text": text, "text_elements": [] })
}

struct SharedCodexState {
    thread_id: Option<String>,
    turn_id: Option<String>,
    completed: bool,
    turn_requested: bool,
    ended: bool,
    unarchive_handle: Option<tokio::task::JoinHandle<()>>,
    interrupt_notify: Arc<Notify>,
    steering_ids: HashMap<String, bool>,
}

/// Runs a Codex (`codex app-server`) job end-to-end.
pub async fn run_codex(
    state: Arc<Mutex<ServerState>>,
    job_id: String,
    args: JobArgs,
    mut cancel_rx: mpsc::UnboundedReceiver<JobCancel>,
    mut steer_rx: mpsc::UnboundedReceiver<SteerRequest>,
) {
    let quota_writer = {
        let st = state.lock().await;
        st.quota_writer.clone()
    };
    quota_writer.flush().await;

    let (
        exe,
        allow_edits,
        model_ref,
        effort,
        worker,
        cwd,
        log_path,
        state_dir,
        max_reply,
        timeout_ms,
        idle_ms,
        tool_idle_ms,
        default_max_context,
    ) = {
        let mut st = state.lock().await;
        let cancelled =
            st.jobs.get(&job_id).is_some_and(|j| j.cancelled) || st.store.cancel_asked(&job_id);
        if cancelled {
            finish_job(
                &mut st,
                &job_id,
                "cancelled",
                "cancelled before it started".into(),
                false,
            );
            return;
        }
        let blocked = st.cfg.quota_problem(
            workers_core::workers::WorkerRuns::Codex,
            args.allow_edits,
            None,
        );
        if !blocked.is_empty() {
            finish_job(&mut st, &job_id, "failed", blocked, false);
            return;
        }
        let w = args
            .worker
            .clone()
            .or_else(|| args.agent.as_deref().and_then(|a| st.cfg.codex_worker(a)));
        let allow_edits = args.allow_edits && !w.as_ref().is_some_and(|x| x.read_only);
        let model_ref = args
            .model
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                w.as_ref()
                    .map(codex_ref)
                    .unwrap_or_else(|| "codex/default".into())
            });
        let effort = args
            .effort
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                w.as_ref()
                    .map(|x| x.effort.clone())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_default();
        let cwd = args
            .directory
            .as_deref()
            .filter(|d| Path::new(d).is_dir())
            .map(PathBuf::from)
            .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let (log_path, timeout_ms, idle_ms, tool_idle_ms) = {
            let js = &st.jobs.get(&job_id).expect("job exists").state;
            (
                PathBuf::from(&js.log),
                js.timeout_ms,
                js.idle_ms,
                js.tool_idle_ms.unwrap_or(js.idle_ms),
            )
        };
        (
            st.cfg.codex_exe.clone(),
            allow_edits,
            model_ref,
            effort,
            w,
            cwd,
            log_path,
            st.cfg.state_dir.clone(),
            st.cfg.max_reply,
            timeout_ms,
            idle_ms,
            tool_idle_ms,
            st.cfg.worker_set().max_context,
        )
    };

    let net = allow_edits || worker.as_ref().is_some_and(|w| w.network);
    let token = if net {
        let mut gh_fut = tokio::task::spawn_blocking(gh_token);
        tokio::select! {
            biased;
            Some(kind) = cancel_rx.recv() => {
                let reason = match kind {
                    JobCancel::User => "cancelled before it started",
                    JobCancel::Shutdown => "its Claude session closed before it started",
                };
                quota_writer.flush().await;
                let mut st = state.lock().await;
                finish_job(&mut st, &job_id, "cancelled", reason.into(), false);
                return;
            }
            res = &mut gh_fut => res.unwrap_or_default(),
        }
    } else {
        String::new()
    };

    // Re-check cancellation, pending state, slot ownership, and quota right after async
    // preparation (gh_token) and immediately before spawning Codex.
    quota_writer.flush().await;
    {
        let mut st = state.lock().await;
        let still_active = st
            .jobs
            .get(&job_id)
            .is_some_and(|j| j.state.is_pending() && !j.cancelled)
            && !st.store.cancel_asked(&job_id)
            && st.store.holds_slot_for(&job_id);
        if !still_active {
            finish_job(
                &mut st,
                &job_id,
                "cancelled",
                "cancelled before it started".into(),
                false,
            );
            return;
        }
        let blocked = st.cfg.quota_problem(
            workers_core::workers::WorkerRuns::Codex,
            args.allow_edits,
            None,
        );
        if !blocked.is_empty() {
            finish_job(&mut st, &job_id, "failed", blocked, false);
            return;
        }
    }
    let selected_codex_model = worker
        .as_ref()
        .map(|w| w.model.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| codex_model(&model_ref));
    let codex_cap = effective_max_context(worker.as_ref(), default_max_context);
    let codex_limit = compute_context_cap(
        workers_core::workers::WorkerRuns::Codex,
        selected_codex_model,
        codex_model_window(selected_codex_model),
        codex_cap,
        false,
    )
    .codex_limit;
    let spec = codex_build_spec(
        allow_edits,
        &model_ref,
        &effort,
        args.session.as_deref().unwrap_or(""),
        &args.files,
        &args.prompt,
        worker.as_ref(),
        &token,
        codex_limit,
    );
    let initial_text = stdin_for_codex(&spec.prompt, allow_edits);

    // Best-effort log file creation
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut log_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)
        .ok();

    let codex_temp = match make_codex_temp(&state_dir, &job_id) {
        Ok(p) => p,
        Err(e) => {
            drop(log_file);
            quota_writer.flush().await;
            let mut st = state.lock().await;
            finish_job(
                &mut st,
                &job_id,
                "failed",
                format!("spawn failed: {e}"),
                false,
            );
            return;
        }
    };

    let env_vars = codex_env(&cwd, Some(&codex_temp), &spec.net_env, Some(&job_id));
    let mut cmd = Command::new(&exe);
    cmd.args(&spec.args)
        .current_dir(&cwd)
        .env_clear()
        .envs(env_vars)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    #[cfg(unix)]
    cmd.process_group(0); // so that cancelling reaches everything it started
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            remove_codex_temp(&codex_temp);
            drop(log_file);
            quota_writer.flush().await;
            let mut st = state.lock().await;
            finish_job(
                &mut st,
                &job_id,
                "failed",
                format!("spawn failed: {e}"),
                false,
            );
            return;
        }
    };

    let child_job = attach_child_job(&child);
    let child_pid = child.id().unwrap_or(0);
    let child_birth = if child_pid > 0 {
        process_birth(child_pid).ok().flatten()
    } else {
        None
    };

    let transitioned = {
        let mut st = state.lock().await;
        let now = now_ms();
        let can_run = st
            .jobs
            .get(&job_id)
            .is_some_and(|j| j.state.is_pending() && !j.cancelled)
            && !st.store.cancel_asked(&job_id)
            && st.store.holds_slot_for(&job_id);
        if can_run {
            if let Some(job) = st.jobs.get_mut(&job_id) {
                job.state.status = "running".into();
                job.state.child_pid = (child_pid > 0).then_some(child_pid);
                job.state.child_birth = child_birth.clone();
                job.state.running = Some(now);
                job.state.last_event = Some(now);
                job.state.message_relay = Some(true);
                let snap = job.state.clone();
                st.store.save_state(&snap);
            }
            true
        } else {
            finish_job(
                &mut st,
                &job_id,
                "cancelled",
                "cancelled before it started".into(),
                false,
            );
            false
        }
    };
    if !transitioned {
        let job_killed = child_job.as_ref().is_some_and(|cj| cj.terminate());
        if !job_killed {
            if let Some(ref b) = child_birth {
                kill_verified_tree(child_pid, b);
            }
            let _ = child.start_kill();
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        remove_codex_temp(&codex_temp);
        drop(log_file);
        return;
    }

    let child_stdin = child.stdin.take().expect("piped stdin");
    let child_stdout = child.stdout.take().expect("piped stdout");
    let child_stderr = child.stderr.take().expect("piped stderr");

    // Dedicated stdin writer task so large prompts never deadlock the stdout/stderr reader.
    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<StdinCmd>();
    let stdin_task = tokio::spawn(async move {
        let mut stdin = Some(child_stdin);
        while let Some(cmd) = stdin_rx.recv().await {
            match cmd {
                StdinCmd::Write(data, deadline, reply) => {
                    if deadline.is_some_and(|dl| tokio::time::Instant::now() >= dl) {
                        let _ = reply.send(Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "Codex stdin write deadline expired before send",
                        )));
                        continue;
                    }
                    if let Some(ref mut w) = stdin {
                        let res = match w.write_all(data.as_bytes()).await {
                            Ok(()) => w.flush().await,
                            Err(e) => Err(e),
                        };
                        let _ = reply.send(res);
                    } else {
                        let _ = reply.send(Err(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "stdin closed",
                        )));
                    }
                }
                StdinCmd::Close => {
                    stdin = None;
                }
            }
        }
    });

    let rpc = Arc::new(RpcClient::new(stdin_tx));
    let shared = Arc::new(Mutex::new(SharedCodexState {
        thread_id: None,
        turn_id: None,
        completed: false,
        turn_requested: false,
        ended: false,
        unarchive_handle: None,
        interrupt_notify: Arc::new(Notify::new()),
        steering_ids: HashMap::new(),
    }));

    // Spawn the JSON-RPC startup handshake task (initialize -> initialized -> thread/start|resume -> turn/start).
    let (start_err_tx, mut start_err_rx) = oneshot::channel::<String>();
    {
        let rpc_s = rpc.clone();
        let shared_s = shared.clone();
        let state_s = state.clone();
        let job_id_s = job_id.clone();
        let spec_s = spec.clone();
        let cwd_s = cwd.clone();
        let exe_s = exe.clone();
        let temp_s = codex_temp.clone();
        tokio::spawn(async move {
            let res: Result<(), String> = async {
                rpc_s
                    .request(
                        "initialize",
                        json!({ "clientInfo": { "name": "claude-workers", "version": VERSION } }),
                        None,
                    )
                    .await
                    .map_err(|e| e.message)?;
                if shared_s.lock().await.ended {
                    return Ok(());
                }
                rpc_s.send(json!({ "method": "initialized" })).await?;

                let mut settings = serde_json::Map::new();
                settings.insert("cwd".into(), json!(cwd_s.to_string_lossy()));
                if !spec_s.model.is_empty() {
                    settings.insert("model".into(), json!(spec_s.model));
                }
                settings.insert("sandbox".into(), json!(spec_s.sandbox));
                settings.insert("approvalPolicy".into(), json!(spec_s.approval_policy));
                if let Some(rev) = spec_s.approvals_reviewer {
                    settings.insert("approvalsReviewer".into(), json!(rev));
                }
                if let Some(limit) = spec_s.codex_limit {
                    settings.insert(
                        "config".into(),
                        json!({ "model_auto_compact_token_limit": limit }),
                    );
                }

                let open_thread = || {
                    let rpc_o = rpc_s.clone();
                    let mut params = settings.clone();
                    let ses = spec_s.session.clone();
                    async move {
                        if !ses.is_empty() {
                            params.insert("threadId".into(), json!(ses));
                            rpc_o
                                .request("thread/resume", Value::Object(params), None)
                                .await
                        } else {
                            rpc_o
                                .request("thread/start", Value::Object(params), None)
                                .await
                        }
                    }
                };

                let opened = match open_thread().await {
                    Ok(v) => v,
                    Err(err) => {
                        if spec_s.session.is_empty()
                            || !is_archived_error(&err.message, &spec_s.session)
                            || shared_s.lock().await.ended
                        {
                            return Err(err.message);
                        }
                        if let Err(unarch_err) = rpc_s
                            .request(
                                "thread/unarchive",
                                json!({ "threadId": spec_s.session }),
                                Some(Duration::from_secs(10)),
                            )
                            .await
                        {
                            if !is_unsupported_unarchive_error(&unarch_err)
                                || shared_s.lock().await.ended
                            {
                                return Err(unarch_err.message);
                            }
                            let cli_env = codex_env(&cwd_s, Some(&temp_s), &[], None);
                            let mut ucmd = Command::new(&exe_s);
                            ucmd.args(["unarchive", &spec_s.session])
                                .current_dir(&cwd_s)
                                .env_clear()
                                .envs(cli_env)
                                .stdin(Stdio::null())
                                .stdout(Stdio::null())
                                .stderr(Stdio::null());
                            #[cfg(windows)]
                            {
                                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                                ucmd.creation_flags(CREATE_NO_WINDOW);
                            }
                            let (done_tx, done_rx) = oneshot::channel::<bool>();
                            let handle = tokio::spawn(async move {
                                let ok = match tokio::time::timeout(
                                    Duration::from_secs(10),
                                    ucmd.status(),
                                )
                                .await
                                {
                                    Ok(Ok(status)) => status.success(),
                                    _ => false,
                                };
                                let _ = done_tx.send(ok);
                            });
                            shared_s.lock().await.unarchive_handle = Some(handle);
                            let ok = done_rx.await.unwrap_or(false);
                            if !ok {
                                return Err(format!(
                                    "Codex could not unarchive session {} using its CLI.",
                                    spec_s.session
                                ));
                            }
                        }
                        if shared_s.lock().await.ended {
                            return Ok(());
                        }
                        open_thread().await.map_err(|e| e.message)?
                    }
                };

                let tid = opened
                    .get("thread")
                    .and_then(|t| t.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "Codex did not return a thread id.".to_string())?
                    .to_string();

                {
                    shared_s.lock().await.thread_id = Some(tid.clone());
                    let mut st = state_s.lock().await;
                    if let Some(job) = st.jobs.get_mut(&job_id_s) {
                        job.state.session = tid.clone();
                        let snap = job.state.clone();
                        st.store.save_state(&snap);
                    }
                }
                if shared_s.lock().await.ended {
                    return Ok(());
                }

                shared_s.lock().await.turn_requested = true;
                let mut input = vec![input_text(&initial_text)];
                for img in &spec_s.images {
                    input.push(json!({ "type": "localImage", "path": img }));
                }
                let mut turn_params = serde_json::Map::new();
                turn_params.insert("threadId".into(), json!(tid));
                turn_params.insert("cwd".into(), json!(cwd_s.to_string_lossy()));
                if !spec_s.effort.is_empty() {
                    turn_params.insert("effort".into(), json!(spec_s.effort));
                }
                turn_params.insert("input".into(), Value::Array(input));

                let started = rpc_s
                    .request("turn/start", Value::Object(turn_params), None)
                    .await
                    .map_err(|e| e.message)?;
                let turn_id = started
                    .get("turn")
                    .and_then(|t| t.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "Codex did not return a turn id.".to_string())?
                    .to_string();
                let mut sh = shared_s.lock().await;
                if !sh.completed {
                    sh.turn_id = Some(turn_id);
                }
                Ok(())
            }
            .await;

            if let Err(msg) = res {
                let _ = start_err_tx.send(msg);
            }
        });
    }

    let mut stdout_reader = BufReader::new(child_stdout);
    let mut stderr_reader = child_stderr;
    let mut acc = CodexAcc::new();
    let mut dirty = false;
    let mut stdout_done = false;
    let mut stderr_done = false;
    let mut start_done = false;
    let mut codex_tree = CodexTreeState::NotCaptured;
    let mut force_deadline: Option<tokio::time::Instant> = None;
    let mut timers_active = true;
    type RelayReceiptMap = Arc<Mutex<HashMap<String, (u64, (String, bool))>>>;
    let relay_receipts: RelayReceiptMap = Arc::new(Mutex::new(HashMap::new()));
    let relay_in_flight: Arc<Mutex<std::collections::HashSet<String>>> =
        Arc::new(Mutex::new(std::collections::HashSet::new()));

    let wall_deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut idle_tick = tokio::time::interval(Duration::from_secs(1));
    idle_tick.tick().await;

    let mut stdout_buf = Vec::new();
    let mut stderr_buf = [0u8; 4096];

    enum LoopOutcome {
        Closed,
        ForcedCompletion,
        Abort(&'static str, String),
    }

    let outcome = loop {
        let force_fut = async {
            match force_deadline {
                Some(dl) => tokio::time::sleep_until(dl).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            biased;

            Some(cancel_kind) = cancel_rx.recv() => {
                let reason = match cancel_kind {
                    JobCancel::User => "stopped by `cancel`",
                    JobCancel::Shutdown => "its Claude session closed",
                };
                break LoopOutcome::Abort("cancelled", reason.to_string());
            }

            start_res = &mut start_err_rx, if !start_done => {
                start_done = true;
                if let Ok(start_err) = start_res {
                    // Only abort if the child hasn't already exited (exit itself is reported otherwise).
                    if child.try_wait().ok().flatten().is_none() {
                        acc.errors.push(format!("could not start the Codex turn: {start_err}"));
                        break LoopOutcome::Abort("failed", "could not start the Codex turn".to_string());
                    }
                }
            }

            Some(req) = steer_rx.recv() => {
                let rpc_s = rpc.clone();
                let shared_s = shared.clone();
                let state_s = state.clone();
                let job_id_s = job_id.clone();
                let text_s = stdin_for_codex(&req.text, allow_edits);
                tokio::spawn(async move {
                    let res = handle_codex_steer(
                        &rpc_s,
                        &shared_s,
                        &state_s,
                        &job_id_s,
                        &req.id,
                        &text_s,
                    )
                    .await;
                    let _ = req.reply.send(res);
                });
            }

            _ = force_fut => {
                break LoopOutcome::ForcedCompletion;
            }

            _ = tokio::time::sleep_until(wall_deadline), if timers_active => {
                let now = now_ms();
                let flight = acc.first_flight();
                let tail = match flight {
                    Some(f) if f.unknown != Some(true) => format!("; {}", flight_phrase(f, now)),
                    _ => String::new(),
                };
                break LoopOutcome::Abort(
                    "timeout",
                    format!("wall-clock limit {}s{tail}", js_num(timeout_ms as f64 / 1000.0)),
                );
            }

            res = stdout_reader.read_until(b'\n', &mut stdout_buf), if !stdout_done => {
                match res {
                    Ok(0) => {
                        if !stdout_buf.is_empty() {
                            let mut ctx = CodexStdoutCtx {
                                state: &state,
                                job_id: &job_id,
                                rpc: &rpc,
                                shared: &shared,
                                quota_writer: &quota_writer,
                                acc: &mut acc,
                                log_file: &mut log_file,
                                dirty: &mut dirty,
                            };
                            if process_codex_stdout_line(&mut ctx, &mut stdout_buf).await {
                                timers_active = false;
                                if matches!(codex_tree, CodexTreeState::NotCaptured) {
                                    codex_tree = capture_tree(child_pid, child_birth.as_deref());
                                }
                                force_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(1500));
                                rpc.close_stdin();
                            }
                        }
                        stdout_done = true;
                        if stderr_done {
                            break LoopOutcome::Closed;
                        }
                    }
                    Ok(_) => {
                        let mut ctx = CodexStdoutCtx {
                            state: &state,
                            job_id: &job_id,
                            rpc: &rpc,
                            shared: &shared,
                            quota_writer: &quota_writer,
                            acc: &mut acc,
                            log_file: &mut log_file,
                            dirty: &mut dirty,
                        };
                        if process_codex_stdout_line(&mut ctx, &mut stdout_buf).await {
                            // Stop wall/idle timers, capture descendants before closing stdin,
                            // and arm 1.5s force-completion timer.
                            timers_active = false;
                            if matches!(codex_tree, CodexTreeState::NotCaptured) {
                                codex_tree = capture_tree(child_pid, child_birth.as_deref());
                            }
                            force_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(1500));
                            rpc.close_stdin();
                        }
                    }
                    Err(_) => {
                        stdout_done = true;
                        if stderr_done {
                            break LoopOutcome::Closed;
                        }
                    }
                }
            }

            res = stderr_reader.read(&mut stderr_buf), if !stderr_done => {
                match res {
                    Ok(0) | Err(_) => {
                        stderr_done = true;
                        if stdout_done {
                            break LoopOutcome::Closed;
                        }
                    }
                    Ok(n) => {
                        let chunk = String::from_utf8_lossy(&stderr_buf[..n]);
                        acc.stderr.push_str(&chunk);
                        let chars: Vec<char> = acc.stderr.chars().collect();
                        if chars.len() > 4000 {
                            acc.stderr = chars[chars.len() - 4000..].iter().collect();
                        }
                        let now = now_ms();
                        {
                            let mut st = state.lock().await;
                            if let Some(job) = st.jobs.get_mut(&job_id) {
                                let last = job.state.last_event.unwrap_or(now);
                                acc.peak_idle = acc.peak_idle.max(now.saturating_sub(last));
                                job.state.last_event = Some(now);
                            }
                        }
                        dirty = true;
                    }
                }
            }

            _ = idle_tick.tick(), if timers_active => {
                let now = now_ms();
                let flight = acc.first_flight().cloned();
                let (quiet_ms, cancel_from_peer, pending_relays) = {
                    let mut st = state.lock().await;
                    let quiet = st
                        .jobs
                        .get(&job_id)
                        .map(|j| now.saturating_sub(j.state.last_event.unwrap_or(now)))
                        .unwrap_or(0);
                    let cur_label = st
                        .jobs
                        .get(&job_id)
                        .and_then(|j| j.state.in_flight.as_ref())
                        .map(|f| f.label.as_str())
                        .unwrap_or("");
                    let new_label = flight.as_ref().map(|f| f.label.as_str()).unwrap_or("");
                    if cur_label != new_label {
                        if let Some(job) = st.jobs.get_mut(&job_id) {
                            job.state.in_flight = flight.clone();
                        }
                        dirty = true;
                    }
                    if dirty {
                        if let Some(job) = st.jobs.get(&job_id) {
                            let snap = job.state.clone();
                            dirty = !st.store.save_state(&snap);
                        }
                    }
                    let cancel_peer = st.store.cancel_asked(&job_id);
                    let relays = crate::runner::agy::scan_message_relays(&st, &job_id, now);
                    (quiet, cancel_peer, relays)
                };

                if cancel_from_peer {
                    break LoopOutcome::Abort("cancelled", "stopped by `cancel` from another session".to_string());
                }

                // Process cross-instance `.message` relay files without blocking the stdout reader
                {
                    let mut rr = relay_receipts.lock().await;
                    rr.retain(|_, (dl, _)| *dl > now);
                }
                for (req_id, path, deadline, req_text) in pending_relays {
                    if let Some((_, (cached_text, cached_err))) =
                        relay_receipts.lock().await.get(&req_id).cloned()
                    {
                        let st = state.lock().await;
                        st.store.write_message_reply(&path, &cached_text, cached_err);
                        continue;
                    }
                    if !relay_in_flight.lock().await.insert(req_id.clone()) {
                        continue;
                    }
                    let rpc_s = rpc.clone();
                    let shared_s = shared.clone();
                    let state_s = state.clone();
                    let job_id_s = job_id.clone();
                    let receipts_s = relay_receipts.clone();
                    let inflight_s = relay_in_flight.clone();
                    let text_s = stdin_for_codex(&req_text, allow_edits);
                    tokio::spawn(async move {
                        let (reply_text, reply_err) = if !codex_relay_window_ok(deadline, now_ms()) {
                            (
                                "The message was not sent because its relay deadline was too close."
                                    .to_string(),
                                true,
                            )
                        } else if !path.exists() {
                            (
                                format!("{job_id_s}: The job or message request has ended."),
                                true,
                            )
                        } else {
                            match handle_codex_steer(
                                &rpc_s,
                                &shared_s,
                                &state_s,
                                &job_id_s,
                                &req_id,
                                &text_s,
                            )
                            .await
                            {
                                Ok(msg) => (msg, false),
                                Err(e) => (format!("{job_id_s}: {e}"), true),
                            }
                        };
                        receipts_s
                            .lock()
                            .await
                            .insert(req_id.clone(), (deadline, (reply_text.clone(), reply_err)));
                        inflight_s.lock().await.remove(&req_id);
                        if deadline > now_ms() {
                            let st = state_s.lock().await;
                            st.store.write_message_reply(&path, &reply_text, reply_err);
                        }
                    });
                }

                let (limit_ms, expired) = idle_verdict(quiet_ms, idle_ms, tool_idle_ms, flight.is_some());
                if expired {
                    break LoopOutcome::Abort("timeout", idle_reason(limit_ms, flight.as_ref(), now));
                }
            }
        }
    };

    match outcome {
        LoopOutcome::Abort(status, reason) => {
            shared.lock().await.ended = true;
            // Capture descendants before interrupt can let app-server exit.
            if matches!(codex_tree, CodexTreeState::NotCaptured)
                && child_pid > 0
                && child.try_wait().ok().flatten().is_none()
            {
                codex_tree = capture_tree(child_pid, child_birth.as_deref());
            }

            // Send turn/interrupt if a turn is active, continuing to drain stdout so the
            // JSON-RPC response and `turn/completed` notification can actually resolve.
            let interrupt_info = {
                let sh = shared.lock().await;
                if !sh.completed {
                    sh.thread_id
                        .clone()
                        .zip(sh.turn_id.clone())
                        .map(|(th, tu)| (th, tu, sh.interrupt_notify.clone()))
                } else {
                    None
                }
            };
            if let Some((th, tu, notify)) = interrupt_info {
                let mut ctx = CodexStdoutCtx {
                    state: &state,
                    job_id: &job_id,
                    rpc: &rpc,
                    shared: &shared,
                    quota_writer: &quota_writer,
                    acc: &mut acc,
                    log_file: &mut log_file,
                    dirty: &mut dirty,
                };
                drain_codex_interrupt(
                    &mut ctx,
                    &mut stdout_reader,
                    &mut stdout_buf,
                    stdout_done,
                    th,
                    tu,
                    notify,
                    Duration::from_millis(1500),
                )
                .await;
            }

            rpc.close_stdin();
            stdin_task.abort();
            rpc.fail_all("Codex app-server closed the connection.")
                .await;

            // Prefer the assigned Windows Job Object as the primary termination mechanism (no tree
            // walk when assignment succeeded and TerminateJobObject succeeds).
            let job_killed = child_job.as_ref().is_some_and(|cj| cj.terminate());
            let mut tree_killed = job_killed;
            if !job_killed {
                tree_killed = {
                    let st = state.lock().await;
                    st.jobs
                        .get(&job_id)
                        .is_some_and(|j| kill_job_tree(&j.state))
                };
                if let CodexTreeState::Captured(ref descendants) = codex_tree {
                    for rec in descendants {
                        if kill_verified_tree(rec.pid, &rec.birth) {
                            tree_killed = true;
                        }
                    }
                }
            }
            if !tree_killed && child.try_wait().ok().flatten().is_none() {
                let _ = child.start_kill();
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;

            // Termination can leave complete frames in BufReader or in the OS pipe.
            if !stdout_done {
                let mut ctx = CodexStdoutCtx {
                    state: &state,
                    job_id: &job_id,
                    rpc: &rpc,
                    shared: &shared,
                    quota_writer: &quota_writer,
                    acc: &mut acc,
                    log_file: &mut log_file,
                    dirty: &mut dirty,
                };
                drain_tail(
                    &mut ctx,
                    &mut stdout_reader,
                    &mut stdout_buf,
                    Duration::from_millis(300),
                )
                .await;
            }
            // Wait for any CLI unarchive fallback before cleaning codex-tmp.
            let unarch = shared.lock().await.unarchive_handle.take();
            if let Some(h) = unarch {
                let _ = h.await;
            }
            let turn_req = shared.lock().await.turn_requested;
            let closed_now = child.try_wait().ok().flatten().is_some();
            cleanup_codex_temp(&codex_temp, &codex_tree, || closed_now, turn_req).await;

            drop(log_file);
            quota_writer.flush().await;
            let mut st = state.lock().await;
            let now = now_ms();
            let reply = if let Some(job) = st.jobs.get_mut(&job_id) {
                job.tree_kill_requested = tree_killed;
                job.state.in_flight = None;
                let note = resume_note(true, &job.state.session, None, None);
                build_summary(&mut job.state, &acc, status, &reason, &note, now)
            } else {
                return;
            };
            finish_job(&mut st, &job_id, status, reply, false);
            return;
        }
        LoopOutcome::ForcedCompletion => {
            // App-server ignored stdin EOF after turn/completed: kill it and its descendants, then finish normally.
            if matches!(codex_tree, CodexTreeState::NotCaptured)
                && child_pid > 0
                && child.try_wait().ok().flatten().is_none()
            {
                codex_tree = capture_tree(child_pid, child_birth.as_deref());
            }
            let job_killed = child_job.as_ref().is_some_and(|cj| cj.terminate());
            let mut tree_killed = job_killed;
            if !job_killed {
                tree_killed = {
                    let st = state.lock().await;
                    st.jobs
                        .get(&job_id)
                        .is_some_and(|j| kill_job_tree(&j.state))
                };
                if let CodexTreeState::Captured(ref descendants) = codex_tree {
                    for rec in descendants {
                        if kill_verified_tree(rec.pid, &rec.birth) {
                            tree_killed = true;
                        }
                    }
                }
            }
            if !tree_killed && child.try_wait().ok().flatten().is_none() {
                let _ = child.start_kill();
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            // Termination can leave complete frames in BufReader or in the OS pipe.
            if !stdout_done {
                let mut ctx = CodexStdoutCtx {
                    state: &state,
                    job_id: &job_id,
                    rpc: &rpc,
                    shared: &shared,
                    quota_writer: &quota_writer,
                    acc: &mut acc,
                    log_file: &mut log_file,
                    dirty: &mut dirty,
                };
                drain_tail(
                    &mut ctx,
                    &mut stdout_reader,
                    &mut stdout_buf,
                    Duration::from_millis(300),
                )
                .await;
            }
        }
        LoopOutcome::Closed => {
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        }
    }

    stdin_task.abort();
    rpc.fail_all("Codex app-server closed the connection.")
        .await;
    quota_writer.flush().await;
    let exit_code = child.try_wait().ok().flatten().and_then(|s| s.code());
    let turn_completed = shared.lock().await.completed;
    let turn_requested = shared.lock().await.turn_requested;

    let retry_str = {
        let st = state.lock().await;
        st.jobs
            .get(&job_id)
            .and_then(|j| j.state.retry.clone())
            .unwrap_or_default()
    };

    if !turn_completed && acc.errors.is_empty() {
        acc.errors.push(if !retry_str.is_empty() {
            retry_str.clone()
        } else {
            "Codex app-server closed before completing the turn.".to_string()
        });
    }
    if exit_code != Some(0) && acc.errors.is_empty() && !retry_str.is_empty() {
        acc.errors.push(retry_str);
    }

    let raw_reply = acc
        .final_text
        .clone()
        .unwrap_or_else(|| acc.texts.join("\n\n"));
    let text = clean_text(&raw_reply);
    let ok = (turn_completed || exit_code == Some(0)) && !text.is_empty() && acc.errors.is_empty();

    let unarch = shared.lock().await.unarchive_handle.take();
    if let Some(h) = unarch {
        let _ = h.await;
    }
    let closed_now = child.try_wait().ok().flatten().is_some();
    cleanup_codex_temp(&codex_temp, &codex_tree, || closed_now, turn_requested).await;
    drop(log_file);

    let mut st = state.lock().await;
    let now = now_ms();
    if !ok {
        let reason = match exit_code {
            Some(0) => {
                if !text.is_empty() {
                    "the agent reported errors".to_string()
                } else {
                    "empty reply".to_string()
                }
            }
            Some(c) => format!("codex exited {c}"),
            None => "codex exited null".to_string(),
        };
        let reply = if let Some(job) = st.jobs.get_mut(&job_id) {
            job.state.in_flight = None;
            let note = resume_note(true, &job.state.session, None, None);
            build_summary(&mut job.state, &acc, "failed", &reason, &note, now)
        } else {
            return;
        };
        finish_job(&mut st, &job_id, "failed", reply, false);
        return;
    }

    let reply = if let Some(job) = st.jobs.get_mut(&job_id) {
        job.state.in_flight = None;
        let since = job.state.running.unwrap_or(now).saturating_sub(2000);
        let images = codex_images(&job.state.session, since, &codex_home());
        if !images.is_empty() {
            job.state.extra.insert("images".into(), json!(images));
        }
        let stats_str = build_stats(&mut job.state, &acc, now);
        let images_block = if images.is_empty() {
            String::new()
        } else {
            format!(
                "images generated (open one with the Read tool to see it):\n{}\n",
                images.join("\n")
            )
        };
        let session_line = if job.state.session.is_empty() {
            String::new()
        } else {
            format!(
                "session: {} (pass as `session` to continue this conversation) · {} tok · reasoning {} tok\n",
                job.state.session, acc.tokens, acc.reasoning
            )
        };
        let footer = format!("\n\n---\n{images_block}{session_line}stats: {stats_str}");
        let body_max = max_reply.saturating_sub(footer.chars().count());
        format!("{}{footer}", cap(&text, body_max, &job.state.log))
    } else {
        return;
    };
    finish_job(&mut st, &job_id, "done", reply, true);
}

fn capture_tree(child_pid: u32, child_birth: Option<&str>) -> CodexTreeState {
    match child_birth {
        Some(b) if child_pid > 0 => match process_descendants(child_pid, b) {
            Some(list) => CodexTreeState::Captured(list),
            None => CodexTreeState::Unverified,
        },
        _ => CodexTreeState::Unverified,
    }
}

async fn handle_codex_steer(
    rpc: &Arc<RpcClient>,
    shared: &Arc<Mutex<SharedCodexState>>,
    state: &Arc<Mutex<ServerState>>,
    job_id: &str,
    msg_id: &str,
    text: &str,
) -> Result<String, String> {
    let (thread_id, expected_turn_id) = {
        let mut sh = shared.lock().await;
        if sh.ended || sh.completed {
            return Err("Codex has no active turn for this job.".to_string());
        }
        let pair = match (&sh.thread_id, &sh.turn_id) {
            (Some(th), Some(tu)) => (th.clone(), tu.clone()),
            _ => return Err("Codex has no active turn for this job.".to_string()),
        };
        sh.steering_ids.insert(msg_id.to_string(), false);
        pair
    };
    let res = rpc
        .request(
            "turn/steer",
            json!({
                "threadId": thread_id,
                "expectedTurnId": expected_turn_id,
                "clientUserMessageId": msg_id,
                "input": [input_text(text)],
            }),
            Some(Duration::from_secs(8)),
        )
        .await;
    match res {
        Ok(val) => {
            if val.get("turnId").and_then(Value::as_str) != Some(expected_turn_id.as_str()) {
                shared.lock().await.steering_ids.remove(msg_id);
                return Err("Codex did not confirm the expected turn.".to_string());
            }
            let delivered = shared
                .lock()
                .await
                .steering_ids
                .get(msg_id)
                .copied()
                .unwrap_or(false);
            let mut st = state.lock().await;
            if let Some(job) = st.jobs.get_mut(job_id) {
                job.state
                    .messages
                    .get_or_insert_with(Vec::new)
                    .push(JobMessage {
                        id: msg_id.to_string(),
                        delivered,
                        withdrawn: None,
                        unconfirmed: None,
                    });
                let snap = job.state.clone();
                st.store.save_state(&snap);
            }
            Ok("accepted for turn".to_string())
        }
        Err(e) => {
            shared.lock().await.steering_ids.remove(msg_id);
            Err(e.message)
        }
    }
}

struct CodexStdoutCtx<'a> {
    state: &'a Arc<Mutex<ServerState>>,
    job_id: &'a str,
    rpc: &'a Arc<RpcClient>,
    shared: &'a Arc<Mutex<SharedCodexState>>,
    quota_writer: &'a QuotaWriter,
    acc: &'a mut CodexAcc,
    log_file: &'a mut Option<std::fs::File>,
    dirty: &'a mut bool,
}

/// Processes one stdout line from `codex app-server`. Shared between the normal event loop
/// and the `turn/interrupt` drain so quota frames, RPC responses, partial buffers, and
/// `turn/completed` turn-ID matching behave identically in both paths.
/// Returns `true` when the active turn transitions to completed.
async fn process_codex_stdout_line(ctx: &mut CodexStdoutCtx<'_>, stdout_buf: &mut Vec<u8>) -> bool {
    if stdout_buf.is_empty() {
        return false;
    }
    let raw_line = String::from_utf8_lossy(stdout_buf).into_owned();
    let line_no_nl = raw_line.trim_end_matches(&['\r', '\n'][..]);
    let newline = if raw_line.ends_with('\n') { "\n" } else { "" };
    stdout_buf.clear();

    let now = now_ms();
    {
        let mut st = ctx.state.lock().await;
        if let Some(job) = st.jobs.get_mut(ctx.job_id) {
            let last = job.state.last_event.unwrap_or(now);
            ctx.acc.peak_idle = ctx.acc.peak_idle.max(now.saturating_sub(last));
            job.state.last_event = Some(now);
        }
    }
    *ctx.dirty = true;

    let trimmed = line_no_nl.trim();
    let parsed: Option<Value> = if trimmed.starts_with('{') {
        match workers_core::json_compat::parse_node_json_value(trimmed) {
            Ok(frame) => Some(frame),
            Err(e) => {
                ctx.acc
                    .errors
                    .push(format!("Invalid Codex stream event: {e}"));
                None
            }
        }
    } else {
        None
    };

    let is_quota = parsed.as_ref().is_some_and(|ev| {
        ev.get("method").and_then(Value::as_str) == Some(CODEX_QUOTA_MARKER)
            || ev.get("type").and_then(Value::as_str) == Some(CODEX_QUOTA_MARKER)
    });
    if is_quota {
        if let Some(ev) = parsed.as_ref() {
            if let Some(entry) = parse_codex_quota(ev) {
                ctx.quota_writer.record(vec![entry]);
            }
        }
        return false;
    }
    if let Some(ref mut f) = ctx.log_file {
        if parsed.is_some() || !line_no_nl.contains(CODEX_QUOTA_MARKER) {
            let _ = f.write_all(line_no_nl.as_bytes());
            let _ = f.write_all(newline.as_bytes());
        }
    }
    let Some(frame) = parsed else {
        return false;
    };

    // Handle JSON-RPC response or server-initiated request
    if let Some(fid) = frame.get("id") {
        if let Some(method) = frame.get("method").and_then(Value::as_str) {
            let response = if method == "mcpServer/elicitation/request" {
                json!({ "id": fid, "result": { "action": "cancel", "content": null } })
            } else {
                json!({ "id": fid, "error": { "code": -32603, "message": format!("{method} is unavailable in a headless worker.") } })
            };
            let rpc_r = ctx.rpc.clone();
            tokio::spawn(async move {
                let _ = rpc_r.send(response).await;
            });
        } else if let Some(id_num) = fid.as_u64() {
            if let Some(tx) = ctx.rpc.pending.lock().await.remove(&id_num) {
                if let Some(err) = frame.get("error").and_then(Value::as_object) {
                    let msg = err
                        .get("message")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Codex RPC failed.")
                        .to_string();
                    let code = err.get("code").and_then(Value::as_i64);
                    let _ = tx.send(Err(RpcError { code, message: msg }));
                } else {
                    let _ = tx.send(Ok(frame.get("result").cloned().unwrap_or(Value::Null)));
                }
            }
        }
        return false;
    }

    // Notification frame
    let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
    let Some(params) = frame.get("params").and_then(Value::as_object) else {
        return false;
    };
    let cur_thread = ctx.shared.lock().await.thread_id.clone();
    if let Some(p_tid) = params.get("threadId").and_then(Value::as_str) {
        if cur_thread.as_deref() != Some(p_tid) {
            return false;
        }
    }

    if method == "turn/started" {
        if let Some(tid) = params
            .get("turn")
            .and_then(|t| t.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let mut sh = ctx.shared.lock().await;
            if !sh.ended {
                sh.turn_id = Some(tid.to_string());
            }
        }
        let mut st = ctx.state.lock().await;
        if let Some(job) = st.jobs.get_mut(ctx.job_id) {
            absorb_codex(&mut job.state, ctx.acc, &json!({ "type": "turn.started" }));
        }
    } else if method == "item/started" || method == "item/completed" {
        let cur_turn = ctx.shared.lock().await.turn_id.clone();
        let p_turn = params.get("turnId").and_then(Value::as_str);
        if p_turn.is_some() && cur_turn.is_some() && p_turn != cur_turn.as_deref() {
            return false;
        }
        let Some(item) = params.get("item").and_then(Value::as_object) else {
            return false;
        };
        let raw_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        if method == "item/completed" && raw_type == "userMessage" {
            if let Some(cid) = item.get("clientId").and_then(Value::as_str) {
                let tracked = {
                    let mut sh = ctx.shared.lock().await;
                    if sh.steering_ids.contains_key(cid) {
                        sh.steering_ids.insert(cid.to_string(), true);
                        true
                    } else {
                        false
                    }
                };
                if tracked {
                    let mut st = ctx.state.lock().await;
                    if let Some(job) = st.jobs.get_mut(ctx.job_id) {
                        if let Some(msgs) = job.state.messages.as_mut() {
                            if let Some(m) = msgs.iter_mut().find(|m| m.id == cid) {
                                m.delivered = true;
                            }
                        }
                        let snap = job.state.clone();
                        st.store.save_state(&snap);
                    }
                }
            }
        }
        let mapped_type = match raw_type {
            "agentMessage" => "agent_message",
            "commandExecution" => "command_execution",
            "mcpToolCall" => "mcp_tool_call",
            "webSearch" => "web_search",
            "fileChange" => "file_change",
            _ => "",
        };
        let mut item_clone = item.clone();
        if mapped_type.is_empty() {
            item_clone.remove("type");
        } else {
            item_clone.insert("type".into(), json!(mapped_type));
        }
        let norm = json!({
            "type": method.replace('/', "."),
            "item": Value::Object(item_clone),
        });
        let mut st = ctx.state.lock().await;
        if let Some(job) = st.jobs.get_mut(ctx.job_id) {
            absorb_codex(&mut job.state, ctx.acc, &norm);
        }
    } else if method == "thread/tokenUsage/updated" {
        let usage = params
            .get("tokenUsage")
            .and_then(|tu| tu.get("total").or_else(|| tu.get("last")))
            .and_then(Value::as_object);
        if let Some(u) = usage {
            let inp = u.get("inputTokens").and_then(Value::as_u64).unwrap_or(0);
            let out = u.get("outputTokens").and_then(Value::as_u64).unwrap_or(0);
            let reas = u
                .get("reasoningOutputTokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            ctx.acc.tokens = inp + out;
            ctx.acc.reasoning = reas;
        }
    } else if method == "error" {
        let msg = params
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut st = ctx.state.lock().await;
        if let Some(job) = st.jobs.get_mut(ctx.job_id) {
            absorb_codex(
                &mut job.state,
                ctx.acc,
                &json!({ "type": "error", "message": msg }),
            );
        }
    } else if method == "turn/completed" {
        let p_turn_id = params
            .get("turn")
            .and_then(|t| t.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let mut sh = ctx.shared.lock().await;
        let matches_turn =
            p_turn_id.is_some() && (sh.turn_id.is_none() || sh.turn_id.as_deref() == p_turn_id);
        if !sh.completed && matches_turn {
            sh.completed = true;
            ctx.acc.flights.clear();
            let t_status = params
                .get("turn")
                .and_then(|t| t.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if t_status != "completed" {
                let err_msg = params
                    .get("turn")
                    .and_then(|t| t.get("error"))
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Codex turn {t_status}."));
                ctx.acc.errors.push(err_msg);
            }
            sh.interrupt_notify.notify_waiters();
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
async fn drain_codex_interrupt<R: tokio::io::AsyncBufRead + Unpin>(
    ctx: &mut CodexStdoutCtx<'_>,
    stdout_reader: &mut R,
    stdout_buf: &mut Vec<u8>,
    stdout_done: bool,
    thread_id: String,
    turn_id: String,
    notify: Arc<tokio::sync::Notify>,
    budget: Duration,
) {
    let rpc_i = Arc::clone(ctx.rpc);
    let int_task = tokio::spawn(async move {
        rpc_i
            .request(
                "turn/interrupt",
                json!({ "threadId": thread_id, "turnId": turn_id }),
                Some(budget),
            )
            .await
            .is_ok()
    });
    let interrupt_deadline = tokio::time::Instant::now() + budget;
    let mut turn_done = false;
    let mut req_fut = int_task;
    let mut req_finished = false;
    while !turn_done && !stdout_done {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(interrupt_deadline) => break,
            _ = notify.notified() => {
                turn_done = true;
            }
            res = &mut req_fut, if !req_finished => {
                req_finished = true;
                if !res.unwrap_or(false) {
                    break;
                }
            }
            read_res = stdout_reader.read_until(b'\n', stdout_buf), if !stdout_done => {
                match read_res {
                    Ok(0) => {
                        if !stdout_buf.is_empty() {
                            let _ = process_codex_stdout_line(ctx, stdout_buf).await;
                        }
                        break;
                    }
                    Err(_) => {
                        break;
                    }
                    Ok(_) => {
                        if process_codex_stdout_line(ctx, stdout_buf).await {
                            turn_done = true;
                        }
                    }
                }
            }
        }
    }
    // The active turn ending is not the end of the stdout stream. Closing the
    // input lets app-server finish sending quota notifications before exit.
    ctx.rpc.close_stdin();
    if !stdout_done {
        drain_tail(
            ctx,
            stdout_reader,
            stdout_buf,
            interrupt_deadline.saturating_duration_since(tokio::time::Instant::now()),
        )
        .await;
    }
}

async fn drain_tail<R: tokio::io::AsyncBufRead + Unpin>(
    ctx: &mut CodexStdoutCtx<'_>,
    reader: &mut R,
    buf: &mut Vec<u8>,
    budget: Duration,
) {
    let deadline = tokio::time::Instant::now() + budget;
    while tokio::time::Instant::now() < deadline {
        let Ok(Ok(n)) = tokio::time::timeout_at(deadline, reader.read_until(b'\n', buf)).await
        else {
            break;
        };
        process_codex_stdout_line(ctx, buf).await;
        if n == 0 {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workers_core::workers::WorkerRuns;

    #[test]
    fn codex_command_unwraps_shells_safely() {
        assert_eq!(
            codex_command(r#""C:\Users\me\pwsh.exe" -Command 'git status'"#),
            "git status"
        );
        assert_eq!(
            codex_command(
                r#""C:\Program Files\PowerShell\7\pwsh.exe" -NoProfile -Command "git status""#
            ),
            "git status"
        );
        assert_eq!(codex_command(r#"bash -lc "npm test""#), "npm test");
        assert_eq!(codex_command(r#"bash -lc "ls -la""#), "ls -la");
        assert_eq!(codex_command("cargo build"), "cargo build");
        assert_eq!(codex_command("pwsh -Command 'a' ; 'b'"), "'a' ; 'b'");
        assert_eq!(codex_command(r#"bash -lc "a" ; "b""#), r#""a" ; "b""#);
        assert_eq!(codex_command("pwsh -Command 'echo ''x'''"), "echo 'x'");
        assert_eq!(codex_command("bash -lc 'echo ''x'''"), "'echo ''x'''");
        assert_eq!(codex_command(r#"bash -lc "echo \"x\"""#), r#"echo "x""#);
        assert_eq!(
            codex_command(r#"pwsh -Command "echo `"x`"""#),
            r#"echo "x""#
        );
        assert_eq!(
            codex_command(r#"pwsh -Command "echo ""x""""#),
            r#"echo "x""#
        );
        assert_eq!(codex_command("bash -x script.sh"), "bash -x script.sh");
        let evil = format!("bash -{}x", "--\t-".repeat(5000));
        let t0 = std::time::Instant::now();
        assert_eq!(codex_command(&evil), evil);
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert_eq!(
            codex_command("pwsh -NoProfile -File build.ps1"),
            "pwsh -NoProfile -File build.ps1"
        );
        assert_eq!(codex_command(r#"cmd /c "echo hi""#), "echo hi");
        assert_eq!(codex_command(r#"cmd /c "a" & "b""#), r#""a" & "b""#);
    }

    #[test]
    fn absorb_codex_tracks_tools_files_tokens_and_errors() {
        let mut s = JobState {
            id: "job_1_1".into(),
            owner: 1,
            instance: None,
            status: "running".into(),
            started: 0,
            running: None,
            finished: None,
            last_event: None,
            directory: ".".into(),
            session: String::new(),
            timeout_ms: 60_000,
            idle_ms: 60_000,
            tool_idle_ms: None,
            last_tool: String::new(),
            files: Vec::new(),
            reply: String::new(),
            ok: false,
            log: String::new(),
            label: None,
            worker: None,
            model: "codex/gpt-test".into(),
            effort: None,
            effort_default: None,
            wait_pool: None,
            wait_memory: None,
            child_pid: None,
            child_birth: None,
            in_flight: None,
            retry: None,
            note: None,
            profile_note: None,
            service_mode: None,
            magic_context: None,
            message_relay: None,
            messages: None,
            extra: serde_json::Map::new(),
        };
        let mut acc = CodexAcc::new();
        absorb_codex(
            &mut s,
            &mut acc,
            &json!({ "type": "thread.started", "thread_id": "01a2376e-be0e-7fb0-92e7-bcaae2a5cd7c" }),
        );
        absorb_codex(
            &mut s,
            &mut acc,
            &json!({ "type": "item.completed", "item": { "id": "i0", "type": "error", "message": "ignored setting" } }),
        );
        absorb_codex(&mut s, &mut acc, &json!({ "type": "turn.started" }));
        absorb_codex(
            &mut s,
            &mut acc,
            &json!({ "type": "item.completed", "item": { "id": "i1", "type": "agent_message", "text": "first" } }),
        );
        absorb_codex(
            &mut s,
            &mut acc,
            &json!({ "type": "item.started", "item": { "id": "i2", "type": "command_execution", "command": "bash -lc 'npm test'" } }),
        );
        assert_eq!(acc.first_flight().unwrap().label, r#"shell "npm test""#);
        absorb_codex(
            &mut s,
            &mut acc,
            &json!({ "type": "item.completed", "item": { "id": "i2", "type": "command_execution", "command": "bash -lc 'npm test'", "exit_code": 0 } }),
        );
        absorb_codex(
            &mut s,
            &mut acc,
            &json!({ "type": "item.completed", "item": { "id": "i3", "type": "file_change", "changes": [{ "path": "a.js" }, { "path": "b.js" }] } }),
        );
        absorb_codex(
            &mut s,
            &mut acc,
            &json!({ "type": "item.completed", "item": { "id": "i4", "type": "agent_message", "text": "last" } }),
        );
        absorb_codex(
            &mut s,
            &mut acc,
            &json!({ "type": "turn.completed", "usage": { "input_tokens": 10, "output_tokens": 3, "reasoning_output_tokens": 2 } }),
        );
        assert_eq!(s.session, "01a2376e-be0e-7fb0-92e7-bcaae2a5cd7c");
        assert_eq!(acc.final_text.as_deref(), Some("last"));
        assert_eq!(acc.tools, 2);
        assert!(acc.flights.is_empty());
        assert!(acc.errors.is_empty());
        assert_eq!(acc.tokens, 13);
        assert_eq!(acc.reasoning, 2);
        assert_eq!(s.files, vec!["a.js", "b.js"]);

        absorb_codex(
            &mut s,
            &mut acc,
            &json!({ "type": "turn.failed", "error": { "message": "no" } }),
        );
        assert_eq!(acc.errors, vec!["no"]);
        assert!(codex_images("ses_x", 0, Path::new(".")).is_empty());
    }

    #[test]
    fn codex_build_spec_policies_and_network() {
        let w_net = WorkerEntry {
            name: "cxnet".into(),
            runs: WorkerRuns::Codex,
            read_only: false,
            description: String::new(),
            model: String::new(),
            effort: String::new(),
            agent: String::new(),
            instructions: "Be brief.".into(),
            network: true,
            max_context: None,
        };
        let ro_net = codex_build_spec(
            false,
            "codex/default",
            "",
            "",
            &[],
            "look",
            Some(&w_net),
            "tok",
            None,
        );
        assert_eq!(ro_net.sandbox, "workspace-write");
        assert_eq!(ro_net.approval_policy, "never");
        assert_eq!(ro_net.approvals_reviewer, None);
        assert_eq!(
            ro_net.args.join(" "),
            r#"app-server -c sandbox_mode="workspace-write" -c approval_policy="never" -c sandbox_workspace_write.network_access=true -c shell_environment_policy.ignore_default_excludes=true"#
        );
        assert!(ro_net
            .net_env
            .iter()
            .any(|(k, v)| *k == "GH_TOKEN" && v == "tok"));
        assert!(stdin_for_codex(&ro_net.prompt, false).starts_with("READ-ONLY TASK:"));

        let ro_plain = codex_build_spec(
            false,
            "codex/default",
            "",
            "",
            &[],
            "look",
            None,
            "tok",
            None,
        );
        assert_eq!(ro_plain.sandbox, "read-only");
        assert_eq!(ro_plain.approval_policy, "never");
        assert!(ro_plain.net_env.is_empty());
        assert_eq!(
            ro_plain.args.join(" "),
            r#"app-server -c sandbox_mode="read-only" -c approval_policy="never""#
        );

        let edit = codex_build_spec(
            true,
            "codex/gpt-test",
            "high",
            "",
            &["ref.png".into(), "spec.md".into()],
            "draw",
            Some(&w_net),
            "tok",
            Some(400_000),
        );
        assert!(edit
            .args
            .iter()
            .any(|a| a == "model_auto_compact_token_limit=400000"));
        assert_eq!(edit.codex_limit, Some(400_000));
        assert_eq!(edit.sandbox, "workspace-write");
        assert_eq!(edit.approval_policy, "on-request");
        assert_eq!(edit.approvals_reviewer, Some("auto_review"));
        assert_eq!(edit.images, vec!["ref.png"]);
        assert!(edit.prompt.starts_with(CODEX_SANDBOX_NOTE));
        assert!(edit.prompt.contains("Be brief."));
        assert!(edit.prompt.ends_with("Files to read first:\nspec.md"));
    }

    #[test]
    fn codex_relay_window_matches_node_8500ms() {
        assert!(!codex_relay_window_ok(10_000, 8_000)); // 2s left < 8.5s
        assert!(!codex_relay_window_ok(18_499, 10_000)); // 8499ms left < 8.5s
        assert!(codex_relay_window_ok(18_500, 10_000)); // 8500ms left == 8.5s
        assert!(codex_relay_window_ok(30_000, 10_000));
    }

    #[tokio::test]
    async fn rpc_request_timeout_bounds_blocked_stdin_write() {
        // Hold receiver open without answering the oneshot reply to simulate a blocked stdin pipe.
        let (tx, _rx) = mpsc::unbounded_channel::<StdinCmd>();
        let rpc = RpcClient::new(tx);
        let start = std::time::Instant::now();
        let err = rpc
            .request("turn/steer", json!({}), Some(Duration::from_millis(120)))
            .await
            .expect_err("blocked stdin write must time out");
        assert!(err.message.contains("Codex did not confirm turn/steer."));
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "timeout must cover stdin write latency"
        );
        assert!(
            rpc.pending.lock().await.is_empty(),
            "timed-out request must be removed from pending map"
        );
    }

    #[tokio::test]
    async fn codex_interrupt_drain_ingests_quota_carries_partial_buf_and_matches_turn_id() {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let quota_file = dir.path().join("quota.json");
        std::fs::create_dir_all(&state_dir).unwrap();

        let mut cfg = crate::config::Config::from_env();
        cfg.state_dir = state_dir;
        cfg.quota_file = quota_file.clone();
        let server_state = ServerState::new(cfg);
        let quota_writer = server_state.quota_writer.clone();
        let shared_state = Arc::new(Mutex::new(server_state));

        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<StdinCmd>();
        let rpc = Arc::new(RpcClient::new(stdin_tx));
        let notify = Arc::new(Notify::new());
        let codex_shared = Arc::new(Mutex::new(SharedCodexState {
            thread_id: Some("thread_abc".into()),
            turn_id: Some("turn_target".into()),
            ended: true,
            completed: false,
            turn_requested: true,
            steering_ids: HashMap::new(),
            interrupt_notify: notify.clone(),
            unarchive_handle: None,
        }));

        let (mut writer, reader) = tokio::io::duplex(8192);
        let mut stdout_reader = tokio::io::BufReader::new(reader);

        // Pre-populate stdout_buf with the first half of a quota frame to verify partial-buffer carryover.
        let quota_frame = serde_json::to_string(&json!({
            "method": CODEX_QUOTA_MARKER,
            "params": {
                "rateLimits": {
                    "planType": "plus",
                    "primary": { "usedPercent": 99, "windowDurationMins": 300, "resetsAt": 4_102_444_800u64 }
                }
            }
        }))
        .unwrap();
        let split = quota_frame.len() / 2;
        let mut stdout_buf = quota_frame.as_bytes()[..split].to_vec();
        let quota_rest = format!("{}\n", &quota_frame[split..]);

        // Fake app-server responds on duplex when it sees `turn/interrupt` on stdin_rx.
        let responder = tokio::spawn(async move {
            let cmd = stdin_rx.recv().await.expect("interrupt request sent");
            let StdinCmd::Write(line, _, ack) = cmd else {
                panic!("expected write command");
            };
            let _ = ack.send(Ok(()));
            let req: Value = serde_json::from_str(line.trim()).unwrap();
            let id = req["id"].as_u64().unwrap();
            // 1) Finish the partial quota line carried over from stdout_buf.
            writer.write_all(quota_rest.as_bytes()).await.unwrap();
            // 2) Respond to turn/interrupt.
            let resp = format!("{}\n", json!({ "id": id, "result": {} }));
            writer.write_all(resp.as_bytes()).await.unwrap();
            // 3) Emit a mismatched turn/completed that must be ignored.
            let wrong_turn = format!(
                "{}\n",
                json!({
                    "method": "turn/completed",
                    "params": {
                        "threadId": "thread_abc",
                        "turn": { "id": "turn_other", "status": "interrupted" }
                    }
                })
            );
            writer.write_all(wrong_turn.as_bytes()).await.unwrap();
            // 4) Emit a second quota frame AFTER the wrong turn/completed to prove drain did not stop early.
            let quota2 = format!(
                "{}\n",
                json!({
                    "method": CODEX_QUOTA_MARKER,
                    "params": {
                        "rateLimits": {
                            "planType": "pro",
                            "primary": { "usedPercent": 98, "windowDurationMins": 300, "resetsAt": 4_102_444_800u64 }
                        }
                    }
                })
            );
            writer.write_all(quota2.as_bytes()).await.unwrap();
            // 5) Finally emit the matching turn/completed.
            let right_turn = format!(
                "{}\n",
                json!({
                    "method": "turn/completed",
                    "params": {
                        "threadId": "thread_abc",
                        "turn": { "id": "turn_target", "status": "interrupted" }
                    }
                })
            );
            // Include a second plan *after* the matching completion, in the same write.
            let tail = quota2.replace("\"pro\"", "\"team\"");
            writer
                .write_all(format!("{right_turn}{tail}").as_bytes())
                .await
                .unwrap();
            writer.flush().await.unwrap();
        });

        let mut acc = CodexAcc::new();
        let mut log_file = None;
        let mut dirty = false;
        let mut ctx = CodexStdoutCtx {
            state: &shared_state,
            job_id: "job_test_1",
            rpc: &rpc,
            shared: &codex_shared,
            quota_writer: &quota_writer,
            acc: &mut acc,
            log_file: &mut log_file,
            dirty: &mut dirty,
        };
        drain_codex_interrupt(
            &mut ctx,
            &mut stdout_reader,
            &mut stdout_buf,
            false,
            "thread_abc".into(),
            "turn_target".into(),
            notify,
            Duration::from_secs(2),
        )
        .await;
        responder.await.unwrap();
        quota_writer.flush().await;

        assert!(codex_shared.lock().await.completed);
        let raw = std::fs::read_to_string(&quota_file).expect("quota store written");
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert!(
            parsed["codex/team"]["windows"][0]["remaining"]
                .as_f64()
                .unwrap()
                < 0.03
        );
        assert!(
            (parsed["codex/plus"]["windows"][0]["remaining"]
                .as_f64()
                .unwrap()
                - 0.01)
                .abs()
                < 1e-6
        );
        assert!(
            (parsed["codex/pro"]["windows"][0]["remaining"]
                .as_f64()
                .unwrap()
                - 0.02)
                .abs()
                < 1e-6
        );
    }
}
