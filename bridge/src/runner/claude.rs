mod terminal;

use crate::{
    config::{compute_context_cap, effective_max_context, js_num, resolve_path, CLAUDE_PROVIDER},
    job::{finish_job, JobArgs, JobCancel, SteerRequest},
    mcp::ServerState,
    runner::agy::{scan_message_relays, READ_ONLY_NOTE},
    state::{
        attach_child_job, cap, clean_text, flight_phrase, idle_reason, idle_verdict, kill_job_tree,
        now_ms, random_uuid, resume_note, secs, stats_line, strip_ansi, tool_label, InFlight,
        JobMessage, JobState, LAST_TEXT_MAX,
    },
};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    env,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{mpsc, Mutex},
};
use workers_core::{identity::process_birth, paths::home_path, quota::parse_claude_quota};

pub const CLAUDE_LONG_COMMANDS: &str = "You run as a headless background job: nobody reads your messages until you give your final report. Start a command that may take longer than 10 minutes (a cold build, a full test suite) with run_in_background and a timeout long enough for it, not in the foreground. While it runs, go on with other work or end your turn: the job stays open, and you are told when the command ends. Do not poll it with sleep or start a second copy. Give the final report only when the work is done.";

pub const CLAUDE_READ_TOOLS: &[&str] = &[
    "Read",
    "Grep",
    "Glob",
    "WebFetch",
    "WebSearch",
    "Bash(git status*)",
    "Bash(git diff*)",
    "Bash(git log*)",
    "Bash(git show*)",
];

pub const CLAUDE_WRITE_TOOLS: &[&str] = &[
    "Edit",
    "Write",
    "MultiEdit",
    "NotebookEdit",
    "Bash(git diff*--output*)",
    "Bash(git log*--output*)",
    "Bash(git show*--output*)",
];

const CLAUDE_QUOTA_MARKER: &str = "rate_limit_event";

/// Ports `server.mjs:claudeArgs`.
pub fn claude_args(
    allow_edits: bool,
    model: &str,
    effort: &str,
    session: &str,
    instructions: &str,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-p".into(),
        "--output-format".into(),
        "stream-json".into(),
        "--input-format".into(),
        "stream-json".into(),
        "--verbose".into(),
    ];
    args.extend(common_args(
        allow_edits,
        model,
        effort,
        session,
        instructions,
    ));
    args
}

fn common_args(
    allow_edits: bool,
    model: &str,
    effort: &str,
    session: &str,
    instructions: &str,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "--strict-mcp-config".into(),
        "--permission-mode".into(),
        if allow_edits { "auto" } else { "dontAsk" }.into(),
    ];
    if !model.is_empty() {
        let stripped = model
            .get(CLAUDE_PROVIDER.len() + 1..)
            .unwrap_or(model)
            .to_string();
        args.push("--model".into());
        args.push(stripped);
    }
    if !effort.is_empty() {
        args.push("--effort".into());
        args.push(effort.to_string());
    }
    if !session.is_empty() {
        args.push("--resume".into());
        args.push(session.to_string());
    }
    let note_parts: Vec<&str> = [
        if allow_edits {
            CLAUDE_LONG_COMMANDS
        } else {
            ""
        },
        instructions,
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect();
    if !note_parts.is_empty() {
        args.push("--append-system-prompt".into());
        args.push(note_parts.join("\n\n"));
    }
    if !allow_edits {
        args.push("--disallowedTools".into());
        args.extend(CLAUDE_WRITE_TOOLS.iter().map(|s| (*s).to_string()));
        args.push("--allowedTools".into());
        args.extend(CLAUDE_READ_TOOLS.iter().map(|s| (*s).to_string()));
    }
    args
}

fn same_dir(a: &Path, b: &Path) -> bool {
    resolve_path(a)
        .to_string_lossy()
        .eq_ignore_ascii_case(&resolve_path(b).to_string_lossy())
}

/// Ports `server.mjs:workerConfigDir`.
pub fn worker_config_dir(
    accounts: &[String],
    use_account: &str,
    host_dir: &str,
    host_uuid: &str,
    uuid_of: impl Fn(&str) -> String,
    home: &Path,
) -> String {
    let standard = home.join(".claude");
    let out = |dir: &str| -> String {
        if dir.is_empty() || same_dir(Path::new(dir), &standard) {
            String::new()
        } else {
            dir.to_string()
        }
    };
    let standard_str = standard.to_string_lossy().into_owned();
    let host = if host_dir.is_empty() {
        standard_str.as_str()
    } else {
        host_dir
    };
    if accounts.is_empty() {
        return out(host);
    }
    let by_uuid = if !host_uuid.is_empty() {
        accounts.iter().find(|d| uuid_of(d) == host_uuid)
    } else {
        None
    };
    if use_account == "same" {
        return out(by_uuid.map(String::as_str).unwrap_or(host));
    }
    if use_account != "other" {
        return if accounts
            .iter()
            .any(|d| same_dir(Path::new(d), Path::new(use_account)))
        {
            out(use_account)
        } else {
            out(host)
        };
    }
    let mine = by_uuid.or_else(|| {
        accounts
            .iter()
            .find(|d| same_dir(Path::new(d), Path::new(host)))
    });
    let other = accounts.iter().find(|d| {
        let is_mine = mine.is_some_and(|m| same_dir(Path::new(d), Path::new(m)));
        let is_host_uuid = !host_uuid.is_empty() && uuid_of(d) == host_uuid;
        !is_mine && !is_host_uuid
    });
    out(other.map(String::as_str).unwrap_or(host))
}

fn account_uuid_of(dir: &str, home: &Path) -> String {
    let standard = home.join(".claude");
    let file = if same_dir(Path::new(dir), &standard) {
        home.join(".claude.json")
    } else {
        Path::new(dir).join(".claude.json")
    };
    fs::read_to_string(file)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| {
            v.get("oauthAccount")
                .and_then(|o| o.get("accountUuid"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default()
}

/// Ports `server.mjs:claudeEnv`.
/// Scrubs host `CLAUDE*`, `OPENCODE_PASSWORD`, `OPENCODE_SERVER_PASSWORD`, and sets `PWD`,
/// optional `CLAUDE_CONFIG_DIR` (multi-account), and `WORKERS_INSIDE_WORKER`.
/// Intentionally does NOT set `CLAUDE_CODE_ENTRYPOINT`.
pub fn claude_env(
    cwd: &Path,
    accounts: &[String],
    use_account: &str,
    job_id: &str,
    extra: &[(String, String)],
) -> Vec<(String, String)> {
    let host_dir = env::var("CLAUDE_CONFIG_DIR").unwrap_or_default();
    let host_uuid = env::var("CLAUDE_CODE_ACCOUNT_UUID").unwrap_or_default();
    let home = home_path();
    let chosen_dir = worker_config_dir(
        accounts,
        use_account,
        &host_dir,
        &host_uuid,
        |d| account_uuid_of(d, &home),
        &home,
    );

    let mut out: Vec<(String, String)> = Vec::new();
    for (k, v) in env::vars() {
        let upper = k.to_ascii_uppercase();
        if upper.starts_with("CLAUDE")
            || upper == "OPENCODE_PASSWORD"
            || upper == "OPENCODE_SERVER_PASSWORD"
            || upper == "PWD"
            || upper == "WORKERS_INSIDE_WORKER"
        {
            continue;
        }
        out.push((k, v));
    }
    out.push(("PWD".into(), cwd.to_string_lossy().into_owned()));
    if !chosen_dir.is_empty() {
        out.push(("CLAUDE_CONFIG_DIR".into(), chosen_dir));
    }
    for (k, v) in extra {
        out.push((k.clone(), v.clone()));
    }
    out.push(("WORKERS_INSIDE_WORKER".into(), job_id.to_string()));
    out
}

pub fn stdin_for_claude(text: &str, allow_edits: bool) -> String {
    if allow_edits {
        text.to_string()
    } else {
        format!("{READ_ONLY_NOTE}\n\n{text}")
    }
}

/// Ports `server.mjs:backgroundUpdate`.
/// Returns `None` if `ev` is not a background-status event; `Some(None)` if background work
/// ended; `Some(Some(InFlight))` if background work is active.
pub fn background_update(
    ev: &Value,
    prev: Option<&InFlight>,
    now: u64,
) -> Option<Option<InFlight>> {
    let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
    let list = if ev_type == "background_wait" {
        ev.get("jobs").and_then(Value::as_array)?
    } else if ev_type == "system"
        && ev.get("subtype").and_then(Value::as_str) == Some("background_tasks_changed")
    {
        ev.get("tasks").and_then(Value::as_array)?
    } else {
        return None;
    };

    let jobs: Vec<&serde_json::Map<String, Value>> =
        list.iter().filter_map(Value::as_object).collect();
    if jobs.is_empty() {
        return Some(None);
    }
    let j = jobs[0];
    let kind = j
        .get("kind")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            j.get("task_type")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|t| if t == "local_bash" { "shell" } else { t })
        })
        .unwrap_or("job");
    let what = j
        .get("title")
        .and_then(Value::as_str)
        .or_else(|| j.get("description").and_then(Value::as_str))
        .filter(|s| !s.is_empty());
    let more = if jobs.len() > 1 {
        format!(" and {} more", jobs.len() - 1)
    } else {
        String::new()
    };
    Some(Some(InFlight {
        label: format!("background {}{more}", tool_label(kind, what)),
        since: prev.map(|p| p.since).unwrap_or(now),
        background: Some(true),
        unknown: None,
        count: Some(jobs.len()),
    }))
}

fn tool_input_hint(input: Option<&Value>) -> Option<&str> {
    let obj = input?.as_object()?;
    [
        "command",
        "cmd",
        "description",
        "filePath",
        "file_path",
        "path",
        "pattern",
    ]
    .iter()
    .find_map(|k| {
        obj.get(*k)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
    })
}

struct ClaudeAcc {
    texts: Vec<String>,
    turn_texts: Vec<String>,
    answers: Vec<String>,
    errors: Vec<String>,
    claude_error: String,
    cost: f64,
    stderr: String,
    tools: usize,
    peak_idle: u64,
    flights: HashMap<String, InFlight>,
    background: Option<InFlight>,
}

impl ClaudeAcc {
    fn new() -> Self {
        Self {
            texts: Vec::new(),
            turn_texts: Vec::new(),
            answers: Vec::new(),
            errors: Vec::new(),
            claude_error: String::new(),
            cost: 0.0,
            stderr: String::new(),
            tools: 0,
            peak_idle: 0,
            flights: HashMap::new(),
            background: None,
        }
    }

    fn flight_now(&self) -> Option<&InFlight> {
        self.flights.values().next().or(self.background.as_ref())
    }
}

/// Ports `server.mjs:absorbClaude`.
fn absorb_claude(state: &mut JobState, acc: &mut ClaudeAcc, ev: &Value) {
    if let Some(sid) = ev
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if state.session.is_empty() {
            state.session = sid.to_string();
        }
    }
    let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
    if ev_type == "assistant" {
        if let Some(content) = ev
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
        {
            for c in content {
                let Some(obj) = c.as_object() else { continue };
                let ctype = obj.get("type").and_then(Value::as_str).unwrap_or("");
                if ctype == "text" {
                    if let Some(t) = obj
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        acc.texts.push(t.to_string());
                        acc.turn_texts.push(t.to_string());
                    }
                } else if ctype == "tool_use" {
                    let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
                    state.last_tool = name.to_string();
                    acc.tools += 1;
                    if let Some(id) = obj
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        let hint = tool_input_hint(obj.get("input"));
                        acc.flights.insert(
                            id.to_string(),
                            InFlight {
                                label: tool_label(name, hint),
                                since: now_ms(),
                                background: None,
                                unknown: None,
                                count: None,
                            },
                        );
                    }
                    let file = obj.get("input").and_then(|i| {
                        i.get("file_path")
                            .or_else(|| i.get("notebook_path"))
                            .and_then(Value::as_str)
                    });
                    if let Some(f) = file {
                        if matches!(name, "Edit" | "Write" | "MultiEdit" | "NotebookEdit")
                            && !state.files.iter().any(|x| x == f)
                        {
                            state.files.push(f.to_string());
                        }
                    }
                }
            }
        }
    }
    if ev_type == "user" {
        if let Some(content) = ev
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
        {
            for c in content {
                if c.get("type").and_then(Value::as_str) == Some("tool_result") {
                    if let Some(id) = c.get("tool_use_id").and_then(Value::as_str) {
                        acc.flights.remove(id);
                    }
                }
            }
        }
    }
    if ev_type == "result" {
        acc.flights.clear();
    }
    if let Some(bg) = background_update(ev, acc.background.as_ref(), now_ms()) {
        acc.background = bg;
    }
    if ev_type == "system" && ev.get("subtype").and_then(Value::as_str) == Some("api_retry") {
        let attempt = ev.get("attempt").map(|v| v.to_string()).unwrap_or_default();
        let err_str: String = ev
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(160)
            .collect();
        state.retry = Some(format!("attempt {attempt}: {err_str}"));
    } else if ev_type == "assistant" {
        state.retry = None;
    }
    if ev_type == "result" {
        let res_str = ev
            .get("result")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let answer = res_str
            .map(str::to_string)
            .unwrap_or_else(|| acc.turn_texts.join("\n\n"));
        if !answer.is_empty() {
            acc.answers.push(answer);
        }
        acc.turn_texts.clear();
        acc.cost = ev
            .get("total_cost_usd")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        if ev.get("is_error").and_then(Value::as_bool) == Some(true) {
            let err_text = res_str
                .or_else(|| {
                    ev.get("subtype")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("error");
            acc.claude_error = err_text.chars().take(1000).collect();
        } else {
            acc.claude_error.clear();
        }
    }
}

fn build_stats(s: &mut JobState, acc: &ClaudeAcc, now: u64) -> String {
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
    acc: &ClaudeAcc,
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

fn user_frame(id: &str, text: &str) -> String {
    let frame = json!({
        "type": "user",
        "uuid": id,
        "message": { "role": "user", "content": text },
        "parent_tool_use_id": null,
        "priority": "next",
        "client_composed": true,
    });
    format!("{frame}\n")
}

// Keep the file in place: unlinking it on release can split contenders across
// two different inodes. The OS releases the lock if the bridge crashes.
fn claim_resume(dir: &Path, sid: &str) -> std::io::Result<fs::File> {
    if !crate::config::is_uuid(sid) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(format!("claude-resume-{}.lock", sid.to_ascii_lowercase())))?;
    file.try_lock()?;
    Ok(file)
}

/// Both transports share admission, permissions, account selection and result formatting.
pub async fn run_claude(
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

    let _resume_claim;
    let (
        exe,
        allow_edits,
        model_ref,
        effort,
        worker,
        accounts,
        use_account,
        claude_mode,
        cwd,
        log_path,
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
            workers_core::workers::WorkerRuns::Claude,
            args.allow_edits,
            None,
        );
        if !blocked.is_empty() {
            finish_job(&mut st, &job_id, "failed", blocked, false);
            return;
        }
        let ws = st.cfg.worker_set();
        let w = args
            .worker
            .clone()
            .or_else(|| args.agent.as_deref().and_then(|a| st.cfg.claude_worker(a)));
        let allow_edits = args.allow_edits && !w.as_ref().is_some_and(|x| x.read_only);
        let model_ref = args
            .model
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let m = w
                    .as_ref()
                    .map(|x| x.model.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("sonnet");
                format!("{CLAUDE_PROVIDER}/{m}")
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
        let resume = args.session.as_deref().filter(|s| !s.is_empty());
        _resume_claim = match resume
            .map(|sid| claim_resume(&st.store.state_dir, sid))
            .transpose()
        {
            Ok(claim) => claim,
            Err(_) => {
                finish_job(&mut st, &job_id, "failed",
                    "Claude session is already resuming or could not be locked. Check the session and try again.".into(), false);
                return;
            }
        };
        let previous = resume.and_then(|sid| st.previous_session(sid));
        {
            let Ok(actual) = fs::canonicalize(&cwd) else {
                finish_job(
                    &mut st,
                    &job_id,
                    "failed",
                    "Cannot resolve the Claude working directory".into(),
                    false,
                );
                return;
            };
            let owner = json!({"mode":ws.claude_mode,"directory":actual,"allowEdits":allow_edits,"worker":w.as_ref().map(|worker| &worker.name)});
            if args
                .directory
                .as_deref()
                .is_some_and(|dir| !Path::new(dir).is_dir())
            {
                finish_job(
                    &mut st,
                    &job_id,
                    "failed",
                    "The requested Claude working directory does not exist or is not a directory."
                        .into(),
                    false,
                );
                return;
            }
            if resume.is_some()
                && !previous.is_some_and(|prior| {
                    !prior.is_pending() && prior.extra.get("claudeSessionOwner") == Some(&owner)
                })
            {
                finish_job(&mut st, &job_id, "failed",
                    "Claude resume requires a known, finished session with the same mode, worker, directory and edit permission. Start a new session.".into(), false);
                return;
            }
            if let Some(job) = st.jobs.get_mut(&job_id) {
                job.state.extra.insert("claudeSessionOwner".into(), owner);
            }
        }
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
            st.cfg.claude_exe.clone(),
            allow_edits,
            model_ref,
            effort,
            w,
            ws.accounts,
            ws.use_account,
            ws.claude_mode,
            cwd,
            log_path,
            st.cfg.max_reply,
            timeout_ms,
            idle_ms,
            tool_idle_ms,
            ws.max_context,
        )
    };

    let session = args.session.as_deref().unwrap_or("");
    let instructions = worker
        .as_ref()
        .map(|w| w.instructions.as_str())
        .unwrap_or("");

    let mut prompt = args.prompt.clone();
    if !args.files.is_empty() {
        prompt = format!(
            "{prompt}\n\nFiles to read first:\n{}",
            args.files.join("\n")
        );
    }
    let initial_text = stdin_for_claude(&prompt, allow_edits);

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

    let claude_model_id = worker
        .as_ref()
        .map(|w| w.model.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            model_ref
                .strip_prefix(&format!("{CLAUDE_PROVIDER}/"))
                .unwrap_or(&model_ref)
        });
    let claude_cap = effective_max_context(worker.as_ref(), default_max_context);
    let claude_cap_env = compute_context_cap(
        workers_core::workers::WorkerRuns::Claude,
        claude_model_id,
        None,
        claude_cap,
        false,
    )
    .env;
    let env_vars = claude_env(&cwd, &accounts, &use_account, &job_id, &claude_cap_env);
    match claude_mode.as_str() {
        "cli" => {
            let spec = terminal::Launch {
                exe,
                cwd,
                env_vars,
                log_file,
                initial_text,
                args: common_args(allow_edits, &model_ref, &effort, session, instructions),
                session: session.to_owned(),
                timeout_ms,
                idle_ms,
                tool_idle_ms,
                max_reply,
            };
            terminal::run(state, job_id, spec, cancel_rx, steer_rx).await;
            return;
        }
        "json" => {}
        _ => {
            let mut st = state.lock().await;
            finish_job(
                &mut st,
                &job_id,
                "failed",
                "workers.json: claudeMode must be cli or json".into(),
                false,
            );
            return;
        }
    }
    let cli_args = claude_args(allow_edits, &model_ref, &effort, session, instructions);
    let mut cmd = Command::new(&exe);
    // Test hook: when node.exe is hard-linked as claude.exe, prepend "--" so node passes "-p" through.
    if env::var("FAKE_CLAUDE_NODE").ok().as_deref() == Some(exe.as_str()) {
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
            drop(log_file);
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

    let transitioned = mark_running(&state, &job_id, child_pid, child_birth, true).await;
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

    let mut acc = ClaudeAcc::new();
    let initial_uuid = random_uuid();
    let mut pending: HashSet<String> = HashSet::new();
    let delivered_ids: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let mut has_result = false;
    let mut stdin_closed = raw_stdin.is_none();
    let mut stdin_broken = false;
    let mut settle_deadline: Option<tokio::time::Instant> = None;
    let mut dirty = false;
    let mut stdout_done = false;
    let mut stderr_done = false;
    let mut exit_code: Option<i32> = None;
    type ClaudeRelayReceipts = Arc<Mutex<HashMap<String, (u64, (String, bool))>>>;
    let relay_receipts: ClaudeRelayReceipts = Arc::new(Mutex::new(HashMap::new()));
    let relay_in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));

    struct ClaudeStdinItem {
        is_initial: bool,
        bytes: Vec<u8>,
        ack: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    }

    // Dedicated async stdin writer task so blocked writes never stall cancellation or deadlines,
    // while steering callers still await actual pipe write+flush before reporting "written".
    let (stdin_err_tx, mut stdin_err_rx) = mpsc::channel::<(bool, String)>(4);
    let (mut stdin_tx, stdin_task) = if let Some(mut stdin) = raw_stdin {
        let (tx, mut rx) = mpsc::channel::<ClaudeStdinItem>(32);
        let handle = tokio::spawn(async move {
            while let Some(item) = rx.recv().await {
                match stdin.write_all(&item.bytes).await {
                    Ok(()) => {
                        let res = stdin.flush().await.map_err(|e| e.to_string());
                        if let Some(ack) = item.ack {
                            let _ = ack.send(res.clone());
                        }
                        if let Err(e) = res {
                            let _ = stdin_err_tx.send((item.is_initial, e)).await;
                            return;
                        }
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if let Some(ack) = item.ack {
                            let _ = ack.send(Err(msg.clone()));
                        }
                        let _ = stdin_err_tx.send((item.is_initial, msg)).await;
                        return;
                    }
                }
            }
            let _ = stdin.shutdown().await;
        });
        (Some(tx), Some(handle))
    } else {
        (None, None)
    };

    // Enqueue initial prompt frame without blocking before entering the select! loop.
    if let Some(ref tx) = stdin_tx {
        let line = user_frame(&initial_uuid, &initial_text);
        pending.insert(initial_uuid.clone());
        if tx
            .try_send(ClaudeStdinItem {
                is_initial: true,
                bytes: line.into_bytes(),
                ack: None,
            })
            .is_err()
        {
            pending.remove(&initial_uuid);
            stdin_closed = true;
            stdin_broken = true;
            stdin_tx = None;
        }
    }

    let mut stdout_buf = Vec::new();
    let mut stderr_buf = [0u8; 4096];

    let settle_grace_ms = (idle_ms / 2).min(15_000);

    let abort_reason: Option<(&'static str, String)> = loop {
        if stdout_done && stderr_done && exit_code.is_some() {
            break None;
        }
        let settle_fut = async {
            match settle_deadline {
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
                break Some(("cancelled", reason.to_string()));
            }

            Some((is_initial, err)) = stdin_err_rx.recv(), if !stdin_broken => {
                stdin_broken = true;
                stdin_closed = true;
                stdin_tx = None;
                if is_initial {
                    pending.remove(&initial_uuid);
                    acc.errors.push(format!("could not send the prompt: {err}"));
                    break Some(("failed", "could not send the prompt".to_string()));
                }
            }

            _ = settle_fut => {
                settle_deadline = None;
                if !pending.is_empty() {
                    let mut st = state.lock().await;
                    if let Some(job) = st.jobs.get_mut(&job_id) {
                        if let Some(msgs) = job.state.messages.as_mut() {
                            for m in msgs.iter_mut() {
                                if pending.contains(&m.id) {
                                    m.unconfirmed = Some(true);
                                }
                            }
                        }
                        let snap = job.state.clone();
                        st.store.save_state(&snap);
                    }
                    pending.clear();
                }
                if has_result && acc.background.is_none() && acc.flights.is_empty() && !stdin_closed {
                    stdin_closed = true;
                    stdin_tx = None;
                }
            }

            Some(req) = steer_rx.recv() => {
                match stdin_tx.as_ref().filter(|_| !stdin_closed && !stdin_broken) {
                    None => {
                        let _ = req.reply.send(Err(
                            "Claude Code has stopped accepting input for this job.".to_string(),
                        ));
                    }
                    Some(tx) => {
                        let line = user_frame(&req.id, &req.text);
                        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                        match tx.try_send(ClaudeStdinItem {
                            is_initial: false,
                            bytes: line.into_bytes(),
                            ack: Some(ack_tx),
                        }) {
                            Ok(()) => {
                                pending.insert(req.id.clone());
                                if has_result && acc.background.is_none() && acc.flights.is_empty() && !stdin_closed {
                                    settle_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(settle_grace_ms));
                                }
                                let state_s = state.clone();
                                let job_id_s = job_id.clone();
                                let delivered_s = delivered_ids.clone();
                                tokio::spawn(async move {
                                    match ack_rx.await {
                                        Ok(Ok(())) => {
                                            let already_delivered =
                                                delivered_s.lock().await.contains(&req.id);
                                            {
                                                let mut st = state_s.lock().await;
                                                if let Some(job) = st.jobs.get_mut(&job_id_s) {
                                                    job.state
                                                        .messages
                                                        .get_or_insert_with(Vec::new)
                                                        .push(JobMessage {
                                                            id: req.id,
                                                            delivered: already_delivered,
                                                            withdrawn: None,
                                                            unconfirmed: None,
                                                        });
                                                    let snap = job.state.clone();
                                                    st.store.save_state(&snap);
                                                }
                                            }
                                            let _ = req.reply.send(Ok("written".to_string()));
                                        }
                                        Ok(Err(_)) | Err(_) => {
                                            let _ = req.reply.send(Err(
                                                "Claude Code has stopped accepting input for this job."
                                                    .to_string(),
                                            ));
                                        }
                                    }
                                });
                            }
                            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                                let _ = req
                                    .reply
                                    .send(Err("Claude Code input queue is full.".to_string()));
                            }
                            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                                stdin_closed = true;
                                stdin_broken = true;
                                stdin_tx = None;
                                let _ = req.reply.send(Err(
                                    "Claude Code has stopped accepting input for this job."
                                        .to_string(),
                                ));
                            }
                        }
                    }
                }
            }

            _ = tokio::time::sleep_until(wall_deadline) => {
                let now = now_ms();
                let flight = acc.flight_now();
                let tail = match flight {
                    Some(f) if f.unknown != Some(true) => format!("; {}", flight_phrase(f, now)),
                    _ => String::new(),
                };
                break Some((
                    "timeout",
                    format!("wall-clock limit {}s{tail}", js_num(timeout_ms as f64 / 1000.0)),
                ));
            }

            status = child.wait(), if exit_code.is_none() => {
                exit_code = Some(status.ok().and_then(|s| s.code()).unwrap_or(1));
            }

            res = stdout_reader.read_until(b'\n', &mut stdout_buf), if !stdout_done => {
                match res {
                    // A cancelled read_until may already have appended the last
                    // unterminated frame. Zero means no *new* bytes this time.
                    Ok(0) if stdout_buf.is_empty() => {
                        stdout_done = true;
                    }
                    Ok(_) => {
                        let raw_line = String::from_utf8_lossy(&stdout_buf).into_owned();
                        let line_no_nl = raw_line.trim_end_matches(&['\r', '\n'][..]);
                        let newline = if raw_line.ends_with('\n') { "\n" } else { "" };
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

                        let trimmed = line_no_nl.trim();
                        let parsed: Option<Value> = if trimmed.starts_with('{') {
                            match workers_core::json_compat::parse_node_json_value(trimmed) {
                                Ok(event)=>Some(event),
                                Err(e)=>break Some(("failed",format!("Invalid Claude stream event: {e}"))),
                            }
                        } else {
                            None
                        };

                        let is_quota = parsed.as_ref().is_some_and(|ev| {
                            ev.get("type").and_then(Value::as_str) == Some(CLAUDE_QUOTA_MARKER)
                                || ev.get("method").and_then(Value::as_str) == Some(CLAUDE_QUOTA_MARKER)
                        });
                        if is_quota {
                            if let Some(ev) = parsed.as_ref() {
                                if let Some(entry) = parse_claude_quota(ev) {
                                    quota_writer.record(vec![entry]);
                                }
                            }
                            continue;
                        }
                        if let Some(ref mut f) = log_file {
                            if parsed.is_some() || !line_no_nl.contains(CLAUDE_QUOTA_MARKER) {
                                let _ = f.write_all(line_no_nl.as_bytes());
                                let _ = f.write_all(newline.as_bytes());
                            }
                        }
                        let Some(event) = parsed else {
                            continue;
                        };

                        {
                            let mut st = state.lock().await;
                            if let Some(job) = st.jobs.get_mut(&job_id) {
                                absorb_claude(&mut job.state, &mut acc, &event);
                            }
                        }

                        let ev_type = event.get("type").and_then(Value::as_str).unwrap_or("");
                        if ev_type == "result" {
                            if !has_result {
                                pending.remove(&initial_uuid);
                            }
                            has_result = true;
                            let mut answered: Vec<String> = Vec::new();
                            if let Some(arr) = event.get("user_message_uuids").and_then(Value::as_array) {
                                for v in arr {
                                    if let Some(s) = v.as_str() {
                                        answered.push(s.to_string());
                                    }
                                }
                            } else if let Some(s) = event.get("user_message_uuid").and_then(Value::as_str) {
                                answered.push(s.to_string());
                            }
                            {
                                let mut del = delivered_ids.lock().await;
                                for id in &answered {
                                    del.insert(id.clone());
                                }
                            }
                            let mut st = state.lock().await;
                            if let Some(job) = st.jobs.get_mut(&job_id) {
                                for id in &answered {
                                    if let Some(msgs) = job.state.messages.as_mut() {
                                        if let Some(m) = msgs.iter_mut().find(|m| m.id == *id) {
                                            m.delivered = true;
                                            m.unconfirmed = None;
                                        }
                                    }
                                    pending.remove(id);
                                }
                                let snap = job.state.clone();
                                st.store.save_state(&snap);
                            }
                        }

                        let subtype = event.get("subtype").and_then(Value::as_str).unwrap_or("");
                        let should_check_settle = matches!(
                            ev_type,
                            "result" | "assistant" | "user" | "stream_event"
                        ) || (ev_type == "system"
                            && matches!(subtype, "background_tasks_changed" | "api_retry"));
                        if should_check_settle {
                            settle_deadline = None;
                            if has_result
                                && acc.background.is_none()
                                && acc.flights.is_empty()
                                && !stdin_closed
                            {
                                if pending.is_empty() {
                                    stdin_closed = true;
                                    stdin_tx = None;
                                } else {
                                    settle_deadline = Some(
                                        tokio::time::Instant::now()
                                            + Duration::from_millis(settle_grace_ms),
                                    );
                                }
                            }
                        }
                    }
                    Err(e) => break Some(("failed",format!("Could not read worker stdout: {e}"))),
                }
            }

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

            _ = idle_tick.tick() => {
                let now = now_ms();
                let flight = acc.flight_now().cloned();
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

                // Process cross-instance `.message` relay files without blocking the main loop
                // and only writing "written" after the pipe write + flush actually complete.
                relay_receipts.lock().await.retain(|_, (dl, _)| *dl > now);
                for (req_id, path, deadline, req_text) in pending_relays {
                    if let Some((_, (cached_text, cached_err))) =
                        relay_receipts.lock().await.get(&req_id).cloned()
                    {
                        let st = state.lock().await;
                        st.store.write_message_reply(&path, &cached_text, cached_err);
                        continue;
                    }
                    if relay_in_flight.lock().await.contains(&req_id) {
                        continue;
                    }
                    if deadline.saturating_sub(now) < 1000 {
                        let reply_text =
                            "The message was not sent because its relay deadline was too close."
                                .to_string();
                        relay_receipts
                            .lock()
                            .await
                            .insert(req_id, (deadline, (reply_text.clone(), true)));
                        if deadline > now_ms() {
                            let st = state.lock().await;
                            st.store.write_message_reply(&path, &reply_text, true);
                        }
                        continue;
                    }
                    if stdin_closed || stdin_broken || stdin_tx.is_none() || !path.exists() {
                        let reply_text =
                            format!("{job_id}: The job or message request has ended.");
                        relay_receipts
                            .lock()
                            .await
                            .insert(req_id, (deadline, (reply_text.clone(), true)));
                        if deadline > now_ms() {
                            let st = state.lock().await;
                            st.store.write_message_reply(&path, &reply_text, true);
                        }
                        continue;
                    }
                    let line = user_frame(&req_id, &req_text);
                    let tx = stdin_tx.as_ref().unwrap();
                    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                    match tx.try_send(ClaudeStdinItem {
                        is_initial: false,
                        bytes: line.into_bytes(),
                        ack: Some(ack_tx),
                    }) {
                        Ok(()) => {
                            pending.insert(req_id.clone());
                            if has_result && acc.background.is_none() && acc.flights.is_empty() && !stdin_closed {
                                settle_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(settle_grace_ms));
                            }
                            relay_in_flight.lock().await.insert(req_id.clone());
                            let state_s = state.clone();
                            let job_id_s = job_id.clone();
                            let delivered_s = delivered_ids.clone();
                            let receipts_s = relay_receipts.clone();
                            let inflight_s = relay_in_flight.clone();
                            tokio::spawn(async move {
                                let rem = deadline.saturating_sub(now_ms());
                                let wait_res =
                                    tokio::time::timeout(Duration::from_millis(rem), ack_rx).await;
                                let (reply_text, reply_err) = match wait_res {
                                    Ok(Ok(Ok(()))) => {
                                        let already_delivered =
                                            delivered_s.lock().await.contains(&req_id);
                                        {
                                            let mut st = state_s.lock().await;
                                            if let Some(job) = st.jobs.get_mut(&job_id_s) {
                                                job.state
                                                    .messages
                                                    .get_or_insert_with(Vec::new)
                                                    .push(JobMessage {
                                                        id: req_id.clone(),
                                                        delivered: already_delivered,
                                                        withdrawn: None,
                                                        unconfirmed: None,
                                                    });
                                                let snap = job.state.clone();
                                                st.store.save_state(&snap);
                                            }
                                        }
                                        ("written".to_string(), false)
                                    }
                                    _ => (
                                        format!("{job_id_s}: The job or message request has ended."),
                                        true,
                                    ),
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
                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                            let reply_text = format!("{job_id}: input queue is full");
                            relay_receipts
                                .lock()
                                .await
                                .insert(req_id, (deadline, (reply_text.clone(), true)));
                            if deadline > now_ms() {
                                let st = state.lock().await;
                                st.store.write_message_reply(&path, &reply_text, true);
                            }
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                            stdin_closed = true;
                            stdin_broken = true;
                            stdin_tx = None;
                            let reply_text =
                                format!("{job_id}: The job or message request has ended.");
                            relay_receipts
                                .lock()
                                .await
                                .insert(req_id, (deadline, (reply_text.clone(), true)));
                            if deadline > now_ms() {
                                let st = state.lock().await;
                                st.store.write_message_reply(&path, &reply_text, true);
                            }
                        }
                    }
                }

                let (limit_ms, expired) = idle_verdict(quiet_ms, idle_ms, tool_idle_ms, flight.is_some());
                if expired {
                    break Some(("timeout", idle_reason(limit_ms, flight.as_ref(), now)));
                }
            }
        }
    };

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
        quota_writer.flush().await;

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

    drop(stdin_tx);
    if let Some(handle) = stdin_task {
        handle.abort();
    }
    let exit_code = exit_code.unwrap_or(1);
    drop(log_file);
    quota_writer.flush().await;

    if !acc.claude_error.is_empty() {
        acc.errors.push(acc.claude_error.clone());
    }
    if !has_result && exit_code == 0 {
        acc.errors
            .push("Claude Code closed without a final result.".into());
    }
    if pending.iter().any(|id| id != &initial_uuid) {
        acc.errors.push(
            "Claude Code closed before reporting a result for all follow-up messages.".into(),
        );
    }

    let raw_reply = if !acc.answers.is_empty() {
        acc.answers.join("\n\n## Follow-up answer\n\n")
    } else {
        acc.texts.join("\n\n")
    };
    let text = clean_text(&raw_reply);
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
            format!("claude exited {exit_code}")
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

    complete(&mut st, &job_id, &acc, &text, max_reply, Some(acc.cost));
}

async fn mark_running(
    state: &Mutex<ServerState>,
    job_id: &str,
    pid: u32,
    birth: Option<String>,
    relay: bool,
) -> bool {
    let mut st = state.lock().await;
    if !st
        .jobs
        .get(job_id)
        .is_some_and(|j| j.state.is_pending() && !j.cancelled)
        || st.store.cancel_asked(job_id)
        || !st.store.holds_slot_for(job_id)
    {
        finish_job(
            &mut st,
            job_id,
            "cancelled",
            "cancelled before it started".into(),
            false,
        );
        return false;
    }
    let now = now_ms();
    let s = &mut st.jobs.get_mut(job_id).expect("pending job").state;
    s.status = "running".into();
    s.child_pid = (pid > 0).then_some(pid);
    s.child_birth = birth;
    s.running = Some(now);
    s.last_event = Some(now);
    s.message_relay = Some(relay);
    let snap = s.clone();
    st.store.save_state(&snap);
    true
}

fn complete(
    st: &mut ServerState,
    job_id: &str,
    acc: &ClaudeAcc,
    text: &str,
    max_reply: usize,
    cost: Option<f64>,
) {
    let reply = if let Some(job) = st.jobs.get_mut(job_id) {
        job.state.in_flight = None;
        let stats_str = build_stats(&mut job.state, acc, now_ms());
        let session_line = if job.state.session.is_empty() {
            String::new()
        } else {
            let cost = cost.map(|n| format!(" · cost ${n:.4}")).unwrap_or_default();
            format!(
                "session: {} (pass as `session` to continue this conversation){cost}\n",
                job.state.session
            )
        };
        let footer = format!("\n\n---\n{session_line}stats: {stats_str}");
        let body_max = max_reply.saturating_sub(footer.chars().count());
        format!("{}{footer}", cap(text, body_max, &job.state.log))
    } else {
        return;
    };
    finish_job(st, job_id, "done", reply, true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_claim_excludes_other_handles_until_drop() {
        let root = tempfile::tempdir().unwrap();
        let sid = "ba000000-0000-4000-8000-000000000000";
        let first = claim_resume(root.path(), sid).unwrap();
        assert!(claim_resume(root.path(), &sid.to_uppercase()).is_err());
        assert!(claim_resume(root.path(), "../other").is_err());
        let other = claim_resume(root.path(), "bb000000-0000-4000-8000-000000000000").unwrap();
        drop(first);
        assert!(claim_resume(root.path(), sid).is_ok());
        drop(other);
    }

    #[test]
    fn claude_args_enforces_read_only_and_edit_modes() {
        let ro = claude_args(false, "claude-code/sonnet", "low", "", "Report bugs only.");
        let joined = ro.join(" ");
        assert!(joined.contains("--permission-mode dontAsk"));
        assert!(joined.contains("--model sonnet"));
        assert!(joined.contains("--effort low"));
        assert!(joined.contains("--strict-mcp-config"));
        assert!(joined.contains("--disallowedTools"));
        assert!(joined.contains("Edit"));
        assert!(joined.contains("Bash(git diff*--output*)"));
        assert!(joined.contains("--allowedTools"));
        assert!(joined.contains("Read"));
        assert!(!joined.contains("run_in_background"));

        let edit = claude_args(
            true,
            "claude-code/opus",
            "high",
            "0b7e0000-0000-4000-8000-000000000000",
            "Be concise.",
        );
        let edit_joined = edit.join(" ");
        assert!(edit_joined.contains("--permission-mode auto"));
        assert!(edit_joined.contains("--resume 0b7e0000-0000-4000-8000-000000000000"));
        assert!(edit_joined.contains("run_in_background and a timeout long enough"));
        assert!(edit_joined.contains("Be concise."));
        assert!(!edit_joined.contains("--disallowedTools"));
    }

    #[test]
    fn worker_config_dir_selects_accounts_like_node() {
        let home = PathBuf::from(if cfg!(windows) {
            r"C:\Users\me"
        } else {
            "/home/me"
        });
        let std_dir = home.join(".claude").to_string_lossy().into_owned();
        let alt_dir = home.join(".claude-alt").to_string_lossy().into_owned();
        let accounts = vec![std_dir.clone(), alt_dir.clone()];
        let uuids = |d: &str| {
            if d == std_dir {
                "uuid-1".to_string()
            } else if d == alt_dir {
                "uuid-2".to_string()
            } else {
                String::new()
            }
        };

        assert_eq!(
            worker_config_dir(&accounts, "same", "", "", uuids, &home),
            ""
        );
        assert_eq!(
            worker_config_dir(&accounts, "other", "", "", uuids, &home),
            alt_dir
        );
        assert_eq!(
            worker_config_dir(&accounts, "other", &alt_dir, "", uuids, &home),
            ""
        );
        // Desktop session uses standard dir but passes hostUuid of alt account
        assert_eq!(
            worker_config_dir(&accounts, "same", "", "uuid-2", uuids, &home),
            alt_dir
        );
        assert_eq!(
            worker_config_dir(&accounts, "other", "", "uuid-2", uuids, &home),
            ""
        );
        assert_eq!(
            worker_config_dir(&accounts, &alt_dir, "", "", uuids, &home),
            alt_dir
        );
    }

    #[test]
    fn claude_env_scrubs_claude_vars_and_omits_entrypoint() {
        let cwd = PathBuf::from(".");
        let env_list = claude_env(&cwd, &[], "same", "job_1_1", &[]);
        assert!(env_list.iter().all(|(k, _)| k != "CLAUDE_CODE_ENTRYPOINT"));
        assert!(env_list
            .iter()
            .any(|(k, v)| k == "WORKERS_INSIDE_WORKER" && v == "job_1_1"));
    }

    #[test]
    fn background_update_tracks_claude_and_opencode_events() {
        let ev = json!({
            "type": "system",
            "subtype": "background_tasks_changed",
            "tasks": [{ "task_id": "t1", "task_type": "local_bash", "description": "cargo test" }]
        });
        let bg = background_update(&ev, None, 1000).unwrap().unwrap();
        assert_eq!(bg.label, r#"background shell "cargo test""#);
        assert_eq!(bg.since, 1000);
        assert_eq!(bg.background, Some(true));

        let cleared = background_update(
            &json!({ "type": "system", "subtype": "background_tasks_changed", "tasks": [] }),
            Some(&bg),
            2000,
        )
        .unwrap();
        assert!(cleared.is_none());
    }
}
