use crate::{
    config::{agy_model, agy_ref, is_uuid, WorkerEntry, AGY_MISSING},
    job::{finish_job, JobArgs, JobCancel, SteerRequest},
    mcp::ServerState,
    state::{
        attach_child_job, cap, clean_text, flight_phrase, idle_reason, idle_verdict, kill_job_tree,
        now_ms, resume_note, secs, stats_line, strip_ansi, tool_label, InFlight, JobMessage,
        JobState, LAST_TEXT_MAX,
    },
};
use regex::{Regex, RegexBuilder};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    env,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{mpsc, Mutex},
};
use workers_core::{
    identity::process_birth,
    quota::{parse_antigravity_quota, WorkerQuotas},
};

pub const READ_ONLY_NOTE: &str =
    "READ-ONLY TASK: do not create, modify or delete any files and do not run state-changing commands.";
pub const AGY_SANDBOX_NOTE: &str =
    "SANDBOX: if a build needs to write outside the working folder or temp folder, request approval with a one-line justification. Never move or redirect build folders.";
pub const AGY_SIGN_IN: &str =
    "Antigravity authentication required; run agy once in a terminal to sign in";

/// Default reasoning effort for unsuffixed Antigravity model families.
/// Neither `agy models` nor Antigravity's local settings/cache files publish per-model defaults.
const AGY_MODEL_DEFAULT_EFFORTS: &[(&str, &str)] = &[("gemini-4-neon", "high")];
const AGY_FALLBACK_DEFAULT_EFFORT: &str = "medium";

/// Extracts the effort carried by a suffixed Antigravity model id (e.g. `gemini-4-neon-high`).
pub fn agy_model_suffix_effort(model: &str) -> Option<String> {
    let (family, suffix) = model.trim().rsplit_once('-')?;
    if family.is_empty() {
        return None;
    }
    let lower = suffix.to_ascii_lowercase();
    workers_core::workers::AGY_EFFORTS
        .iter()
        .any(|&e| e == lower)
        .then_some(lower)
}

fn agy_unsuffixed_default_effort(model: &str) -> &'static str {
    let lower = model.trim().to_ascii_lowercase();
    AGY_MODEL_DEFAULT_EFFORTS
        .iter()
        .find(|(family, _)| *family == lower)
        .map(|(_, effort)| *effort)
        .unwrap_or(AGY_FALLBACK_DEFAULT_EFFORT)
}

fn agy_settings_model_effort(home: &Path) -> Option<String> {
    let path = home
        .join(".gemini")
        .join("antigravity-cli")
        .join("settings.json");
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let model = val.get("model").and_then(Value::as_str)?.trim();
    if model.is_empty() {
        return None;
    }
    if let Some(open) = model.rfind('(') {
        if let Some(inner) = model[open + 1..].strip_suffix(')') {
            let eff = inner.trim().to_ascii_lowercase();
            if workers_core::workers::AGY_EFFORTS.iter().any(|&e| e == eff) {
                return Some(eff);
            }
        }
    }
    if !model.chars().any(char::is_whitespace) {
        if let Some(eff) = agy_model_suffix_effort(model) {
            return Some(eff);
        }
        return Some(agy_unsuffixed_default_effort(model).to_string());
    }
    None
}

/// Resolves `(effort, effort_default)` for an Antigravity model when neither call nor worker
/// set an explicit effort.
pub fn agy_default_effort_at(home: &Path, model: &str) -> (Option<String>, Option<bool>) {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return match agy_settings_model_effort(home) {
            Some(eff) => (Some(eff), Some(true)),
            None => (None, None),
        };
    }
    if let Some(eff) = agy_model_suffix_effort(trimmed) {
        return (Some(eff), None);
    }
    (
        Some(agy_unsuffixed_default_effort(trimmed).to_string()),
        Some(true),
    )
}

pub fn agy_default_effort(model: &str) -> (Option<String>, Option<bool>) {
    agy_default_effort_at(&workers_core::paths::home_path(), model)
}

const AGY_INSPECTION_ARGS: &str = r"(?:[ \t]+[^\r\n;&|<>$`(){}]*)?";

const AGY_INSPECTION_COMMANDS: &[(&str, bool)] = &[
    (
        r"git[ \t]+(?:status|diff|log|show|blame|grep|ls-files|rev-parse)",
        true,
    ),
    (r"git[ \t]+branch[ \t]+--show-current", false),
    (
        "(?:rg|grep|ls|cat|head|tail|wc|Get-Content|Get-ChildItem|Select-String|Get-Location|Test-Path|dir|type)",
        true,
    ),
    ("pwd", false),
    (r"cargo[ \t]+(?:check|test|tree|metadata)", true),
    (r"(?:npm[ \t]+test|node[ \t]+--test)", true),
];

fn agy_branch_denied_rule() -> String {
    let opt = "--show-current";
    let chars: Vec<char> = opt.chars().collect();
    let mut alts: Vec<String> = Vec::new();
    for (idx, &ch) in chars.iter().enumerate() {
        let prefix: String = chars[..idx].iter().collect();
        let neg = if ch == '-' {
            "[^-]".to_string()
        } else {
            format!("[^{ch}]")
        };
        alts.push(format!("{prefix}{neg}.*"));
    }
    for idx in 0..chars.len() {
        let prefix: String = chars[..idx].iter().collect();
        alts.push(prefix);
    }
    alts.push(format!("{opt}\\s+\\S.*"));
    format!("git\\s+branch\\s+(?:{})", alts.join("|"))
}

fn agy_rule(pattern: &str) -> String {
    format!("command(regex:(?i)^\\s*(?:{pattern})\\s*$)")
}

/// Ports `server.mjs:agyReadOnlySettings` exactly.
pub fn agy_read_only_settings(network: bool) -> Value {
    let mut allow: Vec<String> = AGY_INSPECTION_COMMANDS
        .iter()
        .map(|&(cmd, has_args)| {
            if has_args {
                agy_rule(&format!("{cmd}{AGY_INSPECTION_ARGS}"))
            } else {
                agy_rule(cmd)
            }
        })
        .collect();

    let branch_deny = agy_branch_denied_rule();
    let denied_patterns = [
        ".*>.*",
        r"(?:rm|del|erase|rmdir|rd|mv|move|cp|copy|mkdir|md|touch|Remove-Item|Move-Item|Copy-Item|New-Item|Rename-Item|Set-Content|Add-Content|Out-File|Clear-Content|ni|sc|ac)(?:\s.*)?",
        r"git\s+(?:add|commit|push|pull|fetch|checkout|switch|reset|restore|rm|mv|stash|merge|rebase|cherry-pick|revert|tag|clean|apply|am|init|clone|config|worktree|submodule|gc|prune)(?:\s.*)?",
        &branch_deny,
        r"(?:npm|pnpm|yarn)\s+(?:install|i|add|remove|uninstall|update|publish|run)(?:\s.*)?",
        r"cargo\s+(?:build|run|install|uninstall|clean|fix|update|add|remove|publish|new|init|fmt)(?:\s.*)?",
        r".*\s--(?:output|pre|target-dir)(?:[=\s].*)?",
        r"git\s+grep(?:\s.*)?\s(?:-[A-Za-z0-9]*o|--op).*",
    ];

    let mut deny: Vec<String> = vec!["write_file(*)".into(), "execute_url(*)".into()];
    deny.extend(denied_patterns.iter().map(|p| agy_rule(p)));

    if network {
        allow.push("read_url(*)".into());
    } else {
        deny.push("read_url(*)".into());
    }

    json!({
        "agentMode": "",
        "toolPermission": "request-review",
        "permissions": {
            "allow": allow,
            "deny": deny,
        }
    })
}

/// Builds the exact `agy` CLI arguments and initial prompt string (matching `server.mjs:2687-2699`).
pub fn agy_build_args(
    allow_edits: bool,
    model_ref: &str,
    effort: &str,
    session: &str,
    files: &[String],
    prompt: &str,
    worker: Option<&WorkerEntry>,
) -> (Vec<String>, String) {
    let mut args = vec![
        "--input-format".to_string(),
        "stream-json".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
    ];
    if allow_edits {
        args.push("--mode".into());
        args.push("auto".into());
    } else {
        let network = worker.is_some_and(|w| w.network);
        args.push("--settings".into());
        args.push(agy_read_only_settings(network).to_string());
    }
    let selected_model = agy_model(model_ref);
    if !selected_model.is_empty() {
        args.push("--model".into());
        args.push(selected_model.to_string());
    }
    if !effort.is_empty() {
        args.push("--effort".into());
        args.push(effort.to_string());
    }
    if let Some(agent) = worker.map(|w| w.agent.as_str()).filter(|s| !s.is_empty()) {
        args.push("--agent".into());
        args.push(agent.to_string());
    }
    if !session.is_empty() {
        args.push("--conversation".into());
        args.push(session.to_string());
    }
    args.push("--print=".into());

    let mut full_prompt = prompt.to_string();
    if let Some(instr) = worker
        .map(|w| w.instructions.as_str())
        .filter(|s| !s.is_empty())
    {
        full_prompt = format!("{instr}\n\n{full_prompt}");
    }
    if allow_edits {
        full_prompt = format!("{AGY_SANDBOX_NOTE}\n\n{full_prompt}");
    }
    if !files.is_empty() {
        full_prompt = format!(
            "{full_prompt}\n\nFiles to read first:\n{}",
            files.join("\n")
        );
    }
    (args, full_prompt)
}

pub fn stdin_for_agy(text: &str, allow_edits: bool) -> String {
    if allow_edits {
        text.to_string()
    } else {
        format!("{READ_ONLY_NOTE}\n\n{text}")
    }
}

/// Scrubs host Claude/Anthropic/OpenCode/provider secrets from the environment
/// (matching `server.mjs:codexEnv`).
pub fn agy_env(cwd: &Path, job_id: Option<&str>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (k, v) in env::vars() {
        let upper = k.to_ascii_uppercase();
        if upper.starts_with("CLAUDE")
            || upper.starts_with("ANTHROPIC_")
            || upper.starts_with("WORKERS_PROVIDER_")
            || upper == "OPENCODE_PASSWORD"
            || upper == "OPENCODE_SERVER_PASSWORD"
            || upper == "PWD"
            || (job_id.is_some() && upper == "WORKERS_INSIDE_WORKER")
        {
            continue;
        }
        out.push((k, v));
    }
    out.push(("PWD".into(), cwd.to_string_lossy().into_owned()));
    if let Some(id) = job_id {
        out.push(("WORKERS_INSIDE_WORKER".into(), id.to_string()));
    }
    out
}

pub fn clean_agy(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        RegexBuilder::new(
            r"^.*Attempting to perform the InitializeDefaultDrives operation on the 'FileSystem' provider failed\.[^\S\r\n]*(?:\r?\n|$)",
        )
        .multi_line(true)
        .build()
        .expect("valid regex")
    });
    re.replace_all(text, "").into_owned()
}

pub fn agy_auto_warning(text: &str) -> Option<String> {
    static AUTO_RE: OnceLock<Regex> = OnceLock::new();
    static FAIL_RE: OnceLock<Regex> = OnceLock::new();
    let auto_re = AUTO_RE.get_or_init(|| {
        RegexBuilder::new(r"\bauto(?:[- ](?:mode|approval)|\b)")
            .case_insensitive(true)
            .build()
            .expect("valid regex")
    });
    let fail_re = FAIL_RE.get_or_init(|| {
        RegexBuilder::new(
            r"unavailable|not (?:available|supported|enabled|eligible)|unsupported|fall(?:s|ing)? back|requires|disabled|cannot",
        )
        .case_insensitive(true)
        .build()
        .expect("valid regex")
    });
    clean_agy(text)
        .lines()
        .find(|line| auto_re.is_match(line) && fail_re.is_match(line))
        .map(str::to_string)
}

fn is_write_tool(name: &str) -> bool {
    matches!(
        name,
        "write_file"
            | "write_to_file"
            | "edit_file"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "sed_file"
            | "notebook_edit"
    )
}

fn agy_denied_names(denied: &[&Value]) -> Vec<String> {
    denied
        .iter()
        .filter_map(|item| {
            item.get("display_name")
                .and_then(Value::as_str)
                .map(clean_agy)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    item.get("action")
                        .and_then(Value::as_str)
                        .map(clean_agy)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                })
        })
        .collect()
}

/// Whether `display_parts` names a refusal not yet in `refused`.
fn is_new_refusal(refused: &[String], display_parts: &[String]) -> bool {
    if display_parts.is_empty() {
        return !refused.iter().any(|r| r == "a tool");
    }
    display_parts
        .iter()
        .any(|name| !refused.iter().any(|r| r == name))
}

fn record_refused(refused: &mut Vec<String>, display_parts: &[String]) {
    if display_parts.is_empty() {
        if !refused.iter().any(|r| r == "a tool") {
            refused.push("a tool".into());
        }
        return;
    }
    for name in display_parts {
        if !refused.iter().any(|r| r == name) {
            refused.push(name.clone());
        }
    }
}

pub fn agy_refusal_message(display_parts: &[String], allow_edits: bool) -> String {
    let display = if display_parts.is_empty() {
        "a tool".to_string()
    } else {
        display_parts
            .iter()
            .take(8)
            .map(|part| json!(part.chars().take(180).collect::<String>()).to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    if allow_edits {
        format!(
            "The bridge refused {display}: these commands are not allowed in worker jobs. Do not retry refused actions or work around them. Continue the task without them, and say in your report what you could not do because of it."
        )
    } else {
        format!(
            "The bridge refused {display}: this is a READ-ONLY job; only inspection commands run and files cannot be changed. Do not retry refused actions. Continue the task without it and give your report."
        )
    }
}

/// Refreshes Antigravity quota via `agy usage --json` if older than 60s.
/// Ports `server.mjs:agyQuota`.
pub async fn refresh_agy_quota(state: &Arc<Mutex<ServerState>>) {
    let quota_lock = {
        let st = state.lock().await;
        st.agy_quota_lock.clone()
    };
    let _guard = quota_lock.lock().await;

    let (exe, quota_writer) = {
        let st = state.lock().await;
        let now = now_ms();
        if st.agy_quota_until > now {
            return;
        }
        let readings = WorkerQuotas::read(st.cfg.quota_file.clone());
        if readings.has_recent_antigravity_quota(now, 60_000) {
            return;
        }
        if st.cfg.agy_exe.is_empty() {
            return;
        }
        (st.cfg.agy_exe.clone(), st.quota_writer.clone())
    };

    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let env_vars = agy_env(&cwd, None);

    let mut cmd = Command::new(&exe);
    if env::var("FAKE_AGY_NODE").ok().as_deref() == Some(exe.as_str()) {
        cmd.arg("--");
    }
    cmd.args(["usage", "--json"])
        .env_clear()
        .envs(env_vars)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    if let Ok(Ok(output)) = tokio::time::timeout(Duration::from_secs(20), cmd.output()).await {
        if output.status.success() {
            if let Ok(val) = serde_json::from_slice::<Value>(&output.stdout) {
                let entries = parse_antigravity_quota(&val);
                if !entries.is_empty() {
                    quota_writer.record(entries);
                    quota_writer.flush().await;
                }
            }
        }
    }

    let mut st = state.lock().await;
    st.agy_quota_until = now_ms() + 60_000;
}

struct AgyAcc {
    texts: Vec<String>,
    agy_answers: Vec<String>,
    refused: Vec<String>,
    errors: Vec<String>,
    tokens: u64,
    reasoning: u64,
    stderr: String,
    tools: usize,
    peak_idle: u64,
    flights: HashMap<String, InFlight>,
}

impl AgyAcc {
    fn new() -> Self {
        Self {
            texts: Vec::new(),
            agy_answers: Vec::new(),
            refused: Vec::new(),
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

enum PendingTurn {
    Initial,
    Continuation,
    Message(String),
}

fn build_stats(s: &mut JobState, acc: &AgyAcc, now: u64) -> String {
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
    acc: &AgyAcc,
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
    if !acc.refused.is_empty() {
        lines.push(format!("Refused commands: {}", acc.refused.join(", ")));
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

/// Runs an Antigravity (`agy`) job end-to-end.
pub async fn run_agy(
    state: Arc<Mutex<ServerState>>,
    job_id: String,
    args: JobArgs,
    mut cancel_rx: mpsc::UnboundedReceiver<JobCancel>,
    mut steer_rx: mpsc::UnboundedReceiver<SteerRequest>,
) {
    // 1. Refresh quota (once per 60s across bridges) & flush pending writes before checking reserve
    refresh_agy_quota(&state).await;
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
        max_reply,
        timeout_ms,
        idle_ms,
        tool_idle_ms,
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
        let w = args
            .worker
            .clone()
            .or_else(|| args.agent.as_deref().and_then(|a| st.cfg.agy_worker(a)));
        let model_for_quota = w.as_ref().map(|w| w.model.clone()).unwrap_or_else(|| {
            let r = args.model.clone().unwrap_or_else(|| agy_ref(w.as_ref()));
            agy_model(&r).to_string()
        });
        let blocked = st.cfg.quota_problem(
            workers_core::workers::WorkerRuns::Antigravity,
            args.allow_edits,
            (!model_for_quota.is_empty()).then_some(model_for_quota.as_str()),
        );
        if !blocked.is_empty() {
            finish_job(&mut st, &job_id, "failed", blocked, false);
            return;
        }
        let allow_edits = args.allow_edits && !w.as_ref().is_some_and(|x| x.read_only);
        let model_ref = args
            .model
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| agy_ref(w.as_ref()));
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
            st.cfg.agy_exe.clone(),
            allow_edits,
            model_ref,
            effort,
            w,
            cwd,
            log_path,
            st.cfg.max_reply,
            timeout_ms,
            idle_ms,
            tool_idle_ms,
        )
    };

    let (cli_args, full_prompt) = agy_build_args(
        allow_edits,
        &model_ref,
        &effort,
        args.session.as_deref().unwrap_or(""),
        &args.files,
        &args.prompt,
        worker.as_ref(),
    );
    let initial_text = stdin_for_agy(&full_prompt, allow_edits);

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

    // Spawn agy process (when tests run node.exe hard-linked as agy.exe via FAKE_AGY_NODE,
    // prepend "--" so node.exe passes `--input-format` etc. through to fake-agy.mjs).
    let env_vars = agy_env(&cwd, Some(&job_id));
    let mut cmd = Command::new(&exe);
    if env::var("FAKE_AGY_NODE").ok().as_deref() == Some(exe.as_str()) {
        cmd.arg("--");
    }
    cmd.args(&cli_args)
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
            let msg = if e.kind() == std::io::ErrorKind::NotFound {
                AGY_MISSING.to_string()
            } else {
                format!("spawn failed: {e}")
            };
            let mut st = state.lock().await;
            finish_job(&mut st, &job_id, "failed", msg, false);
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

    // Transition job to running conditionally (never resurrect a cancelled job).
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
                let snapshot = job.state.clone();
                st.store.save_state(&snapshot);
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
            let _ = child.start_kill();
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        drop(log_file);
        return;
    }

    let wall_deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut idle_tick = tokio::time::interval(Duration::from_secs(1));
    idle_tick.tick().await;

    let raw_stdin = child.stdin.take();
    let child_stdout = child.stdout.take().expect("piped stdout");
    let child_stderr = child.stderr.take().expect("piped stderr");

    let mut stdout_reader = BufReader::new(child_stdout);
    let mut stderr_reader = child_stderr;

    let mut acc = AgyAcc::new();
    let mut pending_turns: VecDeque<PendingTurn> = VecDeque::new();
    let mut results_count: usize = 0;
    let mut resumes_count: usize = 0;
    let mut turn_text = String::new();
    let mut stdin_closed = raw_stdin.is_none();
    let mut stdin_broken = false;
    let mut dirty = false;
    let mut stdout_done = false;
    let mut stderr_done = false;
    let mut exit_code: Option<i32> = None;
    let mut relay_receipts: HashMap<String, (u64, (String, bool))> = HashMap::new();

    // Dedicated async stdin writer task so blocked writes never stall cancellation or deadlines.
    let (stdin_err_tx, mut stdin_err_rx) = mpsc::channel::<(bool, String)>(4);
    let (mut stdin_tx, stdin_task) = if let Some(mut stdin) = raw_stdin {
        let (tx, mut rx) = mpsc::channel::<(bool, Vec<u8>)>(32);
        let handle = tokio::spawn(async move {
            while let Some((is_initial, bytes)) = rx.recv().await {
                if let Err(e) = stdin.write_all(&bytes).await {
                    let _ = stdin_err_tx.send((is_initial, e.to_string())).await;
                    return;
                }
                let _ = stdin.flush().await;
            }
            let _ = stdin.shutdown().await;
        });
        (Some(tx), Some(handle))
    } else {
        (None, None)
    };

    // Enqueue initial prompt frame without blocking before entering the select! loop.
    if let Some(ref tx) = stdin_tx {
        let frame = json!({ "event": "user", "message": { "content": initial_text } });
        let line = format!("{frame}\n");
        pending_turns.push_back(PendingTurn::Initial);
        if tx.try_send((true, line.into_bytes())).is_err() {
            pending_turns.pop_back();
            stdin_closed = true;
            stdin_broken = true;
            stdin_tx = None;
        }
    }

    let mut stdout_buf = Vec::new();
    let mut stderr_buf = [0u8; 4096];

    // Helper loop keeping exit, stdin, stdout, stderr, cancellation, and deadlines concurrent.
    let abort_reason: Option<(&'static str, String)> = loop {
        if stdout_done && stderr_done && exit_code.is_some() {
            break None;
        }
        tokio::select! {
            biased;

            // Cancel requested by own server or shutdown
            Some(cancel_kind) = cancel_rx.recv() => {
                let reason = match cancel_kind {
                    JobCancel::User => "stopped by `cancel`",
                    JobCancel::Shutdown => "its Claude session closed",
                };
                break Some(("cancelled", reason.to_string()));
            }

            // Stdin write failure reported asynchronously by writer task
            Some((is_initial, err)) = stdin_err_rx.recv(), if !stdin_broken => {
                stdin_broken = true;
                stdin_closed = true;
                stdin_tx = None;
                if is_initial {
                    if matches!(pending_turns.front(),Some(PendingTurn::Initial)) {
                        pending_turns.pop_front();
                    }
                    acc.errors
                        .push(format!("Could not send the Antigravity prompt: {err}"));
                } else {
                    break Some(("failed", format!("Could not send Antigravity follow-up: {err}")));
                }
            }

            // Steering message from `message` tool
            Some(req) = steer_rx.recv() => {
                let res = match stdin_tx.as_ref().filter(|_| !stdin_closed && !stdin_broken) {
                    None => Err("Antigravity has stopped accepting input for this job.".to_string()),
                    Some(tx) => {
                        let text = stdin_for_agy(&req.text, allow_edits);
                        let frame = json!({ "event": "user", "message": { "content": text } });
                        let line = format!("{frame}\n");
                        match tx.try_send((false, line.into_bytes())) {
                            Ok(()) => {
                                pending_turns.push_back(PendingTurn::Message(req.id.clone()));
                                let mut st = state.lock().await;
                                if let Some(job) = st.jobs.get_mut(&job_id) {
                                    job.state.messages.get_or_insert_with(Vec::new).push(JobMessage {
                                        id: req.id,
                                        delivered: false,
                                        withdrawn: None,
                                        unconfirmed: None,
                                    });
                                    let snap = job.state.clone();
                                    st.store.save_state(&snap);
                                }
                                Ok("queued; runs after the current turn".to_string())
                            }
                            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                                Err("Antigravity input queue is full.".to_string())
                            }
                            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                                stdin_closed = true;
                                stdin_broken = true;
                                stdin_tx = None;
                                Err("Antigravity has stopped accepting input for this job.".to_string())
                            }
                        }
                    }
                };
                let _ = req.reply.send(res);
            }

            // Wall-clock timeout
            _ = tokio::time::sleep_until(wall_deadline) => {
                let now = now_ms();
                let flight = acc.first_flight();
                let tail = match flight {
                    Some(f) if f.unknown != Some(true) => format!("; {}", flight_phrase(f, now)),
                    _ => String::new(),
                };
                break Some((
                    "timeout",
                    format!("wall-clock limit {}s{tail}", crate::config::js_num(timeout_ms as f64 / 1000.0)),
                ));
            }

            // Observe child exit concurrently with stdout/stderr/cancellation/deadlines
            status = child.wait(), if exit_code.is_none() => {
                exit_code = Some(status.ok().and_then(|s| s.code()).unwrap_or(1));
            }

            // Read stdout line-by-line (preserving raw bytes in log)
            res = stdout_reader.read_until(b'\n', &mut stdout_buf), if !stdout_done => {
                match res {
                    // A cancelled read_until may already have appended the last
                    // unterminated frame. Zero means no *new* bytes this time.
                    Ok(0) if stdout_buf.is_empty() => {
                        stdout_done = true;
                    }
                    Ok(_) => {
                        if let Some(ref mut f) = log_file {
                            let _ = f.write_all(&stdout_buf);
                        }
                        let raw_line = String::from_utf8_lossy(&stdout_buf).into_owned();
                        stdout_buf.clear();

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

                        let trimmed = raw_line.trim();
                        if trimmed.starts_with('{') {
                            let event=match workers_core::json_compat::parse_node_json_value(trimmed) {
                                Ok(event)=>event,
                                Err(e)=>break Some(("failed",format!("Invalid Antigravity stream event: {e}"))),
                            };
                            {
                                let ev_name = event.get("event").and_then(Value::as_str).unwrap_or("");
                                let body = event.get(ev_name).unwrap_or(&event);
                                let conv = body
                                    .get("conversation_id")
                                    .or_else(|| event.get("conversation_id"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if is_uuid(conv) {
                                    let mut st = state.lock().await;
                                    if let Some(job) = st.jobs.get_mut(&job_id) {
                                        job.state.session = conv.to_string();
                                    }
                                }
                                if ev_name == "init" {
                                    let mut warn_parts: Vec<String> = Vec::new();
                                    for key in ["warning", "message"] {
                                        if let Some(s) = body.get(key).and_then(Value::as_str) {
                                            warn_parts.push(s.to_string());
                                        }
                                    }
                                    if let Some(arr) = body.get("warnings").and_then(Value::as_array) {
                                        for item in arr {
                                            if let Some(s) = item.as_str() {
                                                warn_parts.push(s.to_string());
                                            }
                                        }
                                    }
                                    if allow_edits {
                                        if let Some(w) = agy_auto_warning(&warn_parts.join("\n")) {
                                            acc.errors.push(format!("Antigravity's auto mode is unavailable on this machine: {w}"));
                                            break Some(("failed", "Antigravity could not start in auto mode".to_string()));
                                        }
                                    }
                                } else if ev_name == "step_update" {
                                    let step_type = body.get("step_type").and_then(Value::as_str).unwrap_or("");
                                    if step_type == "agent_response" {
                                        if let Some(delta) = body.get("text_delta").and_then(Value::as_str) {
                                            turn_text.push_str(delta);
                                            acc.texts = vec![turn_text.clone()];
                                        }
                                    } else if step_type == "tool" {
                                        let name = body
                                            .get("tool_name")
                                            .and_then(Value::as_str)
                                            .or_else(|| body.get("tool_info").and_then(|ti| ti.get("name")).and_then(Value::as_str))
                                            .filter(|s| !s.is_empty())
                                            .unwrap_or("tool");
                                        let params = body.get("tool_info").and_then(|ti| ti.get("parameters"));
                                        let file = params
                                            .and_then(|p| {
                                                ["Path", "FilePath", "TargetFile", "AbsolutePath", "path", "file_path"]
                                                    .iter()
                                                    .find_map(|k| p.get(*k).and_then(Value::as_str))
                                            })
                                            .unwrap_or("");
                                        let label = if name == "run_command" {
                                            let cmd_line = params
                                                .and_then(|p| p.get("CommandLine"))
                                                .and_then(Value::as_str)
                                                .map(clean_agy);
                                            tool_label(name, cmd_line.as_deref())
                                        } else if !file.is_empty() {
                                            format!("{name} {}", clean_agy(file))
                                        } else {
                                            name.to_string()
                                        };
                                        let step_idx = body
                                            .get("step_index")
                                            .map(|v| v.to_string())
                                            .unwrap_or_default();
                                        let step_state = body.get("state").and_then(Value::as_str).unwrap_or("");
                                        {
                                            let mut st = state.lock().await;
                                            if let Some(job) = st.jobs.get_mut(&job_id) {
                                                job.state.last_tool = label.clone();
                                            }
                                        }
                                        if step_state == "ACTIVE" {
                                            acc.flights.entry(step_idx).or_insert_with(|| InFlight {
                                                label,
                                                since: now_ms(),
                                                background: None,
                                                unknown: None,
                                                count: None,
                                            });
                                        } else {
                                            acc.flights.remove(&step_idx);
                                            acc.tools += 1;
                                            if step_state == "DONE" && !file.is_empty() && is_write_tool(name) {
                                                let mut st = state.lock().await;
                                                if let Some(job) = st.jobs.get_mut(&job_id) {
                                                    if !job.state.files.iter().any(|f| f == file) {
                                                        job.state.files.push(file.to_string());
                                                    }
                                                }
                                            }
                                        }
                                    }
                                } else if ev_name == "result" {
                                    let denied: Vec<&Value> = body
                                        .get("denied_actions")
                                        .and_then(Value::as_array)
                                        .map(|a| a.iter().collect())
                                        .unwrap_or_default();
                                    let rstatus = body.get("status").and_then(Value::as_str).unwrap_or("");
                                    let intermediate = matches!(rstatus, "WAITING" | "RUNNING");
                                    if intermediate && denied.is_empty() {
                                        continue;
                                    }
                                    results_count += 1;
                                    let popped = pending_turns.pop_front();
                                    let continuation = matches!(popped, Some(PendingTurn::Continuation));
                                    acc.flights.clear();
                                    let answer = clean_agy(body.get("response").and_then(Value::as_str).unwrap_or("")).trim().to_string();
                                    if let Some(usage) = body.get("usage").and_then(Value::as_object) {
                                        acc.tokens = usage.get("total_tokens").and_then(Value::as_u64).unwrap_or(0);
                                        acc.reasoning = usage.get("thinking_tokens").and_then(Value::as_u64).unwrap_or(0);
                                    }
                                    turn_text.clear();

                                    if let Some(PendingTurn::Message(msg_id)) = popped {
                                        let mut st = state.lock().await;
                                        if let Some(job) = st.jobs.get_mut(&job_id) {
                                            if let Some(msgs) = job.state.messages.as_mut() {
                                                if let Some(m) = msgs.iter_mut().find(|m| m.id == msg_id) {
                                                    m.delivered = true;
                                                }
                                            }
                                        }
                                    }

                                    let display_parts = agy_denied_names(&denied);
                                    // Antigravity lists a conversation's earlier refusals again on
                                    // every later result. A refusal already answered, on a result
                                    // that carries an answer, is the final report: keep it.
                                    let needs_continuation = !denied.is_empty()
                                        && (intermediate
                                            || answer.is_empty()
                                            || is_new_refusal(&acc.refused, &display_parts));
                                    if !denied.is_empty() {
                                        record_refused(&mut acc.refused, &display_parts);
                                    }
                                    // A denial can accompany a genuine backend error. Only a
                                    // refusal without an independent failure can be continued.
                                    // Agy may be waiting for our reply before it can finish.
                                    let error = body.get("error").filter(|e| !e.is_null() && *e != "");
                                    if (!intermediate && rstatus != "SUCCESS") || error.is_some() {
                                        let detail = error
                                            .and_then(|e| {
                                                e.get("message")
                                                    .and_then(Value::as_str)
                                                    .or_else(|| e.as_str())
                                            })
                                            .map(clean_agy)
                                            .filter(|s| !s.trim().is_empty())
                                            .unwrap_or_else(|| format!("Antigravity returned {rstatus} with an error"));
                                        acc.errors.push(detail);
                                        break Some(("failed", "Antigravity reported an error".into()));
                                    }
                                    if needs_continuation {
                                        if resumes_count >= 3 {
                                            break Some(("failed", "Antigravity stopped on refused commands.".into()));
                                        }
                                        let Some(tx) = stdin_tx.as_ref().filter(|_| !stdin_closed && !stdin_broken) else {
                                            break Some((
                                                "failed",
                                                "Could not continue after a refused command: input closed".into(),
                                            ));
                                        };
                                        let message = agy_refusal_message(&display_parts, allow_edits);
                                        let frame = json!({"event":"user","message":{"content":message}});
                                        if let Err(e) = tx.try_send((false, format!("{frame}\n").into_bytes())) {
                                            break Some((
                                                "failed",
                                                format!("Could not continue after a refused command: {e}"),
                                            ));
                                        }
                                        resumes_count += 1;
                                        pending_turns.push_back(PendingTurn::Continuation);
                                    } else if !answer.is_empty() {
                                        acc.agy_answers.push(answer);
                                    } else if continuation {
                                        break Some((
                                            "failed",
                                            "Antigravity returned no answer after a refusal.".into(),
                                        ));
                                    }

                                    {
                                        let st = state.lock().await;
                                        if let Some(job) = st.jobs.get(&job_id) {
                                            let snap = job.state.clone();
                                            st.store.save_state(&snap);
                                        }
                                    }

                                    if !stdin_closed && results_count > 0 && pending_turns.is_empty() {
                                        stdin_closed = true;
                                        stdin_tx = None;
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => break Some(("failed",format!("Could not read worker stdout: {e}"))),
                }
            }

            // Read stderr
            res = stderr_reader.read(&mut stderr_buf), if !stderr_done => {
                match res {
                    Ok(0) | Err(_) => {
                        stderr_done = true;
                    }
                    Ok(n) => {
                        let chunk = String::from_utf8_lossy(&stderr_buf[..n]);
                        acc.stderr.push_str(&chunk);
                        let chars: Vec<char> = acc.stderr.chars().collect();
                        if chars.len() > 4000 {
                            acc.stderr = chars[chars.len() - 4000..].iter().collect();
                        }
                        if allow_edits {
                            if let Some(w) = agy_auto_warning(&acc.stderr) {
                                acc.errors.push(format!("Antigravity's auto mode is unavailable on this machine: {w}"));
                                break Some(("failed", "Antigravity could not start in auto mode".to_string()));
                            }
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

            // 1s idle / cancel-file / message-relay / dirty-state tick
            _ = idle_tick.tick() => {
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
                    let relays = scan_message_relays(&st, &job_id, now);
                    (quiet, cancel_peer, relays)
                };

                if cancel_from_peer {
                    break Some(("cancelled", "stopped by `cancel` from another session".to_string()));
                }

                // Process cross-instance `.message` relay files
                relay_receipts.retain(|_, (dl, _)| *dl > now);
                for (req_id, path, deadline, req_text) in pending_relays {
                    if let Some((_, (cached_text, cached_err))) = relay_receipts.get(&req_id) {
                        let st = state.lock().await;
                        st.store.write_message_reply(&path, cached_text, *cached_err);
                        continue;
                    }
                    let (reply_text, reply_err) = if deadline.saturating_sub(now) < 1000 {
                        (
                            "The message was not sent because its relay deadline was too close."
                                .to_string(),
                            true,
                        )
                    } else if stdin_closed || stdin_broken || stdin_tx.is_none() || !path.exists() {
                        (
                            format!("{job_id}: The job or message request has ended."),
                            true,
                        )
                    } else {
                        let text = stdin_for_agy(&req_text, allow_edits);
                        let frame = json!({ "event": "user", "message": { "content": text } });
                        let line = format!("{frame}\n");
                        let tx = stdin_tx.as_ref().unwrap();
                        match tx.try_send((false, line.into_bytes())) {
                            Ok(()) => {
                                pending_turns.push_back(PendingTurn::Message(req_id.clone()));
                                let mut st = state.lock().await;
                                if let Some(job) = st.jobs.get_mut(&job_id) {
                                    job.state.messages.get_or_insert_with(Vec::new).push(JobMessage {
                                        id: req_id.clone(),
                                        delivered: false,
                                        withdrawn: None,
                                        unconfirmed: None,
                                    });
                                    let snap = job.state.clone();
                                    st.store.save_state(&snap);
                                }
                                ("queued; runs after the current turn".to_string(), false)
                            }
                            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                                (format!("{job_id}: input queue is full"), true)
                            }
                            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                                stdin_closed = true;
                                stdin_broken = true;
                                stdin_tx = None;
                                (
                                    format!("{job_id}: The job or message request has ended."),
                                    true,
                                )
                            }
                        }
                    };
                    relay_receipts.insert(req_id, (deadline, (reply_text.clone(), reply_err)));
                    if deadline > now_ms() {
                        let st = state.lock().await;
                        st.store.write_message_reply(&path, &reply_text, reply_err);
                    }
                }

                let (limit_ms, expired) = idle_verdict(quiet_ms, idle_ms, tool_idle_ms, flight.is_some());
                if expired {
                    break Some(("timeout", idle_reason(limit_ms, flight.as_ref(), now)));
                }
            }
        }
    };

    // Terminal result errors take the early failure path, unlike stderr-only errors.
    acc.stderr = clean_agy(&acc.stderr);
    if std::iter::once(&acc.stderr).chain(&acc.errors).any(|line| {
        line.to_ascii_lowercase()
            .contains("authentication required")
    }) {
        acc.errors.push(AGY_SIGN_IN.into());
    }

    // Abort path (cancel, timeout, or early auto-mode/turn failure)
    if let Some((status, reason)) = abort_reason {
        drop(stdin_tx);
        if let Some(handle) = stdin_task {
            handle.abort();
        }
        // Prefer the assigned Windows Job Object as the primary termination mechanism (no tree
        // walk needed when assignment succeeded and TerminateJobObject succeeds).
        let job_killed = child_job.as_ref().is_some_and(|cj| cj.terminate());
        let tree_killed = if job_killed {
            false
        } else {
            let st = state.lock().await;
            st.jobs
                .get(&job_id)
                .is_some_and(|j| kill_job_tree(&j.state))
        };
        if !job_killed && !tree_killed {
            let _ = child.start_kill();
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        drop(log_file);

        let mut st = state.lock().await;
        let now = now_ms();
        let reply = if let Some(job) = st.jobs.get_mut(&job_id) {
            job.tree_kill_requested = tree_killed || job_killed;
            job.state.in_flight = None;
            let note = resume_note(true, &job.state.session, None, None);
            build_summary(&mut job.state, &acc, status, &reason, &note, now)
        } else {
            return;
        };
        finish_job(&mut st, &job_id, status, reply, false);
        return;
    }

    // Normal exit path: exit_code was already observed inside the select! loop.
    drop(stdin_tx);
    if let Some(handle) = stdin_task {
        handle.abort();
    }
    let exit_code = exit_code.unwrap_or(1);
    drop(log_file);

    if exit_code != 0 && acc.stderr.trim().is_empty() && acc.errors.is_empty() {
        acc.errors
            .push("Antigravity exited without an error message.".into());
    }
    if (results_count == 0 || !pending_turns.is_empty()) && acc.errors.is_empty() {
        acc.errors
            .push("Antigravity closed before reporting a result for all turns.".into());
    }

    let text = clean_text(&acc.agy_answers.join("\n\n## Follow-up answer\n\n"));
    let ok = exit_code == 0 && !text.is_empty() && acc.errors.is_empty();

    let mut st = state.lock().await;
    let now = now_ms();
    if !ok {
        let reason = if exit_code == 0 {
            if !text.is_empty() {
                "the agent reported errors".to_string()
            } else {
                "empty reply".to_string()
            }
        } else {
            format!("agy exited {exit_code}")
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
        let stats_str = build_stats(&mut job.state, &acc, now);
        let session_line = if job.state.session.is_empty() {
            String::new()
        } else {
            format!(
                "session: {} (pass as `session` to continue this conversation) · {} tok · reasoning {} tok\n",
                job.state.session, acc.tokens, acc.reasoning
            )
        };
        let refused_line = if acc.refused.is_empty() {
            String::new()
        } else {
            format!("Refused commands: {}\n", acc.refused.join(", "))
        };
        let footer = format!("\n\n---\n{refused_line}{session_line}stats: {stats_str}");
        let body_max = max_reply.saturating_sub(footer.chars().count());
        format!("{}{footer}", cap(&text, body_max, &job.state.log))
    } else {
        return;
    };
    finish_job(&mut st, &job_id, "done", reply, true);
}

pub(crate) fn scan_message_relays(
    st: &ServerState,
    job_id: &str,
    now: u64,
) -> Vec<(String, PathBuf, u64, String)> {
    let mut out = Vec::new();
    let prefix = format!("{job_id}.");
    let Ok(entries) = fs::read_dir(&st.store.state_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(f) = name.to_str() else {
            continue;
        };
        let Some(rest) = f.strip_prefix(&prefix) else {
            continue;
        };
        let Some(req_id) = rest.strip_suffix(".message") else {
            continue;
        };
        if !is_uuid(req_id) {
            continue;
        }
        let path = entry.path();
        if let Some((inst, deadline, text)) = st.store.read_message_request(&path) {
            if inst == st.store.instance && deadline > now && !text.trim().is_empty() {
                out.push((req_id.to_string(), path, deadline, text));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use workers_core::workers::WorkerRuns;

    #[test]
    fn agy_read_only_settings_matches_node_rules() {
        let settings = agy_read_only_settings(false);
        assert_eq!(settings["toolPermission"], "request-review");
        let allow: Vec<Regex> = settings["permissions"]["allow"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str()?.strip_prefix("command(regex:"))
            .map(|r| Regex::new(&r[..r.len() - 1]).unwrap())
            .collect();
        let deny: Vec<Regex> = settings["permissions"]["deny"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str()?.strip_prefix("command(regex:"))
            .map(|r| Regex::new(&r[..r.len() - 1]).unwrap())
            .collect();
        let verdict = |cmd: &str| {
            if deny.iter().any(|r| r.is_match(cmd)) {
                "deny"
            } else if allow.iter().any(|r| r.is_match(cmd)) {
                "allow"
            } else {
                "ask"
            }
        };

        for cmd in [
            "git log --oneline -5",
            "git grep -n foo",
            "rg foo",
            "Get-Content x",
            "GIT branch --show-current",
            "cargo metadata",
            "node --test",
            "npm test",
        ] {
            assert_eq!(verdict(cmd), "allow", "{cmd}");
        }
        for cmd in [
            "echo hi > a",
            "Remove-Item a",
            "git commit -m x",
            "git diff --output=x",
            "cargo build",
            "git branch topic",
            "git branch --show-current --list",
            "rg --pre=cmd foo",
            "cargo test --target-dir x",
            "git grep -Ocalc foo",
            "git grep -nO calc foo",
            "git grep --open-files-in-pager=calc foo",
            "git grep --open calc foo",
        ] {
            assert_eq!(verdict(cmd), "deny", "{cmd}");
        }
        for cmd in [
            "unlisted-tool",
            "rg foo; rm a",
            "git status\nrm a",
            "rg $(whoami)",
            "rg foo | cat",
        ] {
            assert_eq!(verdict(cmd), "ask", "{cmd}");
        }
    }

    #[test]
    fn agy_build_args_edit_vs_read_only() {
        let w = WorkerEntry {
            name: "agy".into(),
            runs: WorkerRuns::Antigravity,
            read_only: false,
            description: String::new(),
            model: "gemini-4-hydrogen-high".into(),
            effort: "high".into(),
            agent: "reviewer".into(),
            instructions: "Report findings first.".into(),
            network: true,
            max_context: None,
        };
        let (edit_args, edit_prompt) = agy_build_args(
            true,
            "antigravity/gemini-4-hydrogen-high",
            "high",
            "",
            &["README.md".into()],
            "Check this",
            Some(&w),
        );
        assert_eq!(
            edit_args,
            vec![
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--mode",
                "auto",
                "--model",
                "gemini-4-hydrogen-high",
                "--effort",
                "high",
                "--agent",
                "reviewer",
                "--print=",
            ]
        );
        assert!(edit_prompt.starts_with("SANDBOX:"));
        assert!(edit_prompt.contains("Report findings first."));
        assert!(edit_prompt.ends_with("Files to read first:\nREADME.md"));

        let (ro_args, ro_prompt) = agy_build_args(
            false,
            "antigravity/default",
            "",
            "11111111-1111-1111-1111-111111111111",
            &[],
            "Inspect",
            Some(&w),
        );
        assert!(ro_args.contains(&"--settings".to_string()));
        assert!(!ro_args.contains(&"--mode".to_string()));
        assert!(ro_args.contains(&"--conversation".to_string()));
        assert!(stdin_for_agy(&ro_prompt, false).starts_with("READ-ONLY TASK:"));
    }

    #[test]
    fn clean_agy_strips_powershell_drive_noise() {
        let noisy = "Attempting to perform the InitializeDefaultDrives operation on the 'FileSystem' provider failed.\r\nPONG";
        assert_eq!(clean_agy(noisy), "PONG");
    }

    #[test]
    fn only_unseen_refusals_are_new() {
        let mut refused = Vec::new();
        assert!(is_new_refusal(&refused, &["Bash".into()]));
        assert!(is_new_refusal(&refused, &[]));
        record_refused(&mut refused, &["Bash".into()]);
        assert!(!is_new_refusal(&refused, &["Bash".into()]));
        assert!(is_new_refusal(
            &refused,
            &["Bash".into(), "git push".into()]
        ));
        assert!(is_new_refusal(&refused, &[]));
        record_refused(&mut refused, &[]);
        assert!(!is_new_refusal(&refused, &[]));
    }

    #[test]
    fn agy_refusal_messages_distinguish_edit_and_read_only() {
        let parts = vec!["git push".to_string(), "rm -rf".to_string()];
        let edit_msg = agy_refusal_message(&parts, true);
        assert!(edit_msg.starts_with(
            "The bridge refused \"git push\", \"rm -rf\": these commands are not allowed in worker jobs."
        ));
        assert!(edit_msg.contains("Do not retry refused actions or work around them."));
        assert!(edit_msg.contains("say in your report what you could not do because of it."));

        let ro_msg = agy_refusal_message(&parts, false);
        assert!(ro_msg
            .starts_with("The bridge refused \"git push\", \"rm -rf\": this is a READ-ONLY job;"));

        let fallback = agy_refusal_message(&[], true);
        assert!(fallback.starts_with(
            "The bridge refused a tool: these commands are not allowed in worker jobs."
        ));
    }

    #[test]
    fn agy_denied_names_and_record_refused_deduplicate() {
        let a = json!({ "display_name": "git push", "action": "command" });
        let b = json!({ "display_name": "", "action": "write_file" });
        let c = json!({ "display_name": "git push" });
        let names = agy_denied_names(&[&a, &b, &c]);
        assert_eq!(names, vec!["git push", "write_file", "git push"]);

        let mut refused = Vec::new();
        record_refused(&mut refused, &names);
        record_refused(&mut refused, &[]);
        record_refused(&mut refused, &[]);
        assert_eq!(refused, vec!["git push", "write_file", "a tool"]);
    }

    #[test]
    fn agy_default_effort_covers_table_suffix_and_settings() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        assert_eq!(
            agy_default_effort_at(home, "gemini-4-neon"),
            (Some("high".into()), Some(true))
        );
        assert_eq!(
            agy_default_effort_at(home, "gemini-4-hydrogen"),
            (Some("medium".into()), Some(true))
        );
        assert_eq!(
            agy_default_effort_at(home, "gemini-4-carbon"),
            (Some("medium".into()), Some(true))
        );
        assert_eq!(
            agy_default_effort_at(home, "claude-sonnet-5-5"),
            (Some("medium".into()), Some(true))
        );
        assert_eq!(
            agy_default_effort_at(home, "gemini-4-neon-high"),
            (Some("high".into()), None)
        );
        assert_eq!(
            agy_default_effort_at(home, "gemini-4-neon-low"),
            (Some("low".into()), None)
        );
        assert_eq!(
            agy_default_effort_at(home, "gemini-4-hydrogen-xhigh"),
            (Some("xhigh".into()), None)
        );

        // No settings.json -> unknown for antigravity/default
        assert_eq!(agy_default_effort_at(home, ""), (None, None));

        // settings.json with display label carrying effort
        let settings = home
            .join(".gemini")
            .join("antigravity-cli")
            .join("settings.json");
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(&settings, r#"{"model":"Gemini 4 Neon (Medium)"}"#).unwrap();
        assert_eq!(
            agy_default_effort_at(home, ""),
            (Some("medium".into()), Some(true))
        );

        // Non-effort parenthetical label is not misparsed as an effort
        fs::write(&settings, r#"{"model":"Orchestrator (Carbon)"}"#).unwrap();
        assert_eq!(agy_default_effort_at(home, ""), (None, None));

        // Model id in settings.json
        fs::write(&settings, r#"{"model":"gemini-4-neon"}"#).unwrap();
        assert_eq!(
            agy_default_effort_at(home, ""),
            (Some("high".into()), Some(true))
        );
        fs::write(&settings, r#"{"model":"gemini-4-neon-low"}"#).unwrap();
        assert_eq!(
            agy_default_effort_at(home, ""),
            (Some("low".into()), Some(true))
        );
    }
}
