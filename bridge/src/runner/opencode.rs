use crate::{
    catalog::{
        guarded_agent, missing_sign_in, oc_cli, owner_endpoint, session_busy, session_messages,
        stop_session, OcMode,
    },
    config::{effective_max_context, env_number, resolve_path},
    job::{finish_job, JobArgs, JobCancel, SteerRequest},
    mcp::ServerState,
    runner::agy::{scan_message_relays, READ_ONLY_NOTE},
    service::{
        http::{percent_encode, service_api, ServiceEndpoint},
        AcquireOptions, ConfigJob, Profile, ServiceLease,
    },
    state::{
        cap, clean_text, flight_phrase, idle_reason, idle_verdict, kill_job_tree, now_ms,
        parse_node_json_value, resume_note, stats_line, strip_ansi, tool_label, InFlight,
        JobMessage, JobState, LAST_TEXT_MAX,
    },
};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    env,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{mpsc, Mutex},
};
use workers_core::identity::process_birth;

const RESUME_PROMPT: &str = "The connection to OpenCode's service was lost while you were working on this task, and it is back now. A command that was running at that moment did not finish: check what it left behind before relying on it. Then carry on with the task from where you stopped, and reply as the task asked.";

fn tool_input_hint(input: &Value) -> Option<&str> {
    let obj = input.as_object()?;
    for k in [
        "command",
        "cmd",
        "description",
        "filePath",
        "file_path",
        "path",
        "pattern",
    ] {
        if let Some(s) = obj
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return Some(s);
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct BgFlight {
    pub label: String,
    pub since: u64,
    pub count: usize,
}

/// Parses OpenCode `background_wait` or Claude `background_tasks_changed` events.
/// Returns `None` for any other event, `Some(None)` when nothing runs in background,
/// or `Some(Some(BgFlight))` keeping the original start time.
/// Matches `server.mjs:backgroundUpdate`.
pub fn background_update(
    ev: &Value,
    prev: Option<&BgFlight>,
    now: u64,
) -> Option<Option<BgFlight>> {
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
    let jobs: Vec<&Value> = list.iter().filter(|j| j.is_object()).collect();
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
        .unwrap_or("");
    let more = if jobs.len() > 1 {
        format!(" and {} more", jobs.len() - 1)
    } else {
        String::new()
    };
    let label = format!(
        "background {}{more}",
        tool_label(kind, (!what.is_empty()).then_some(what))
    );
    Some(Some(BgFlight {
        label,
        since: prev.map(|p| p.since).unwrap_or(now),
        count: jobs.len(),
    }))
}

/// Searches the newest assistant messages of an OpenCode session for a running tool call.
/// Matches `server.mjs:findRunningTool`.
pub fn find_running_tool(data: &Value, now: u64) -> Option<InFlight> {
    fn when(v: Option<&Value>) -> u64 {
        let Some(v) = v else {
            return 0;
        };
        if let Some(n) = v.as_u64() {
            if n > 100_000_000_000 {
                return n;
            }
        }
        if let Some(n) = v.as_f64() {
            if n > 1e11 {
                return n as u64;
            }
        }
        0
    }
    fn walk(v: &Value, depth: usize, now: u64) -> Option<InFlight> {
        if depth > 8 {
            return None;
        }
        match v {
            Value::Object(map) => {
                if map.get("type").and_then(Value::as_str) == Some("tool") {
                    if let Some(name) = map.get("name").and_then(Value::as_str) {
                        if map
                            .get("state")
                            .and_then(|s| s.get("status"))
                            .and_then(Value::as_str)
                            == Some("running")
                        {
                            let input = map
                                .get("state")
                                .and_then(|s| s.get("input"))
                                .unwrap_or(&Value::Null);
                            let time = map.get("time");
                            let ran = when(time.and_then(|t| t.get("ran")));
                            let created = when(time.and_then(|t| t.get("created")));
                            let since = if ran > 0 {
                                ran
                            } else if created > 0 {
                                created
                            } else {
                                now
                            };
                            return Some(InFlight {
                                label: tool_label(name, tool_input_hint(input)),
                                since,
                                unknown: None,
                                background: None,
                                count: None,
                            });
                        }
                    }
                }
                for val in map.values() {
                    if let Some(found) = walk(val, depth + 1, now) {
                        return Some(found);
                    }
                }
                None
            }
            Value::Array(arr) => {
                for val in arr {
                    if let Some(found) = walk(val, depth + 1, now) {
                        return Some(found);
                    }
                }
                None
            }
            _ => None,
        }
    }
    walk(data, 0, now)
}

pub const MAX_STREAM_LINE_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_STDOUT_QUEUE_BYTES: usize = 32 * 1024 * 1024;
const MAX_STREAM_LINE_UPPER_BOUND: usize = 256 * 1024 * 1024;
const MAX_ACC_ERRORS: usize = 128;
const MAX_ACC_TEXT_BYTES: usize = 32 * 1024 * 1024;

fn effective_max_stream_line_bytes() -> usize {
    env::var("WORKERS_OPENCODE_MAX_LINE_BYTES")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n >= 256)
        .map(|n| n.min(MAX_STREAM_LINE_UPPER_BOUND))
        .unwrap_or(MAX_STREAM_LINE_BYTES)
}

/// Returns true when a stdout line looks like a JSON protocol object (starts with `{` followed
/// by optional whitespace and `"`, `}` or EOF), distinguishing potentially meaningful protocol events
/// from incidental plain-text CLI diagnostics.
fn looks_like_json_protocol_event(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix('{') else {
        return false;
    };
    let rest = rest.trim_start();
    rest.is_empty() || rest.starts_with('"') || rest.starts_with('}')
}

/// Reads a single `\n`-terminated line into `out`, retaining at most `max_bytes` bytes
/// and discarding overflow bytes up to `\n` so an unbounded line cannot exhaust memory.
/// Returns `(total_bytes_consumed, truncated)` (with `total == 0` on EOF).
pub async fn read_capped_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<(usize, bool)> {
    out.clear();
    let mut total = 0usize;
    let mut truncated = false;
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok((total, truncated));
        }
        let (consume, found_nl) = match chunk.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (chunk.len(), false),
        };
        if out.len() < max_bytes {
            let take = consume.min(max_bytes - out.len());
            out.extend_from_slice(&chunk[..take]);
            if take < consume {
                truncated = true;
            }
        } else {
            truncated = true;
        }
        reader.consume(consume);
        total = total.saturating_add(consume);
        if found_nl {
            return Ok((total, truncated));
        }
    }
}

/// Checks whether OpenCode's errors/stderr indicate a background service drop.
/// Matches `server.mjs:serviceDropped`.
pub fn service_dropped(errors: &[String]) -> bool {
    errors.iter().any(|e| {
        let lower = e.to_ascii_lowercase();
        lower.contains("transport: ")
            || lower.contains("econnreset")
            || lower.contains("econnrefused")
            || lower.contains("socket connection was closed")
            || lower.contains("background service")
    })
}

pub fn has_opencode_pending(s: &JobState) -> bool {
    let Some(mode) = s.service_mode.as_deref() else {
        return false;
    };
    if mode == "standalone" {
        return false;
    }
    s.messages.as_ref().is_some_and(|msgs| {
        msgs.iter()
            .any(|m| !m.delivered && m.withdrawn != Some(true))
    })
}

async fn withdraw_opencode_messages(
    state: &Arc<Mutex<ServerState>>,
    s: &mut JobState,
    svc: Option<&ServiceEndpoint>,
) -> bool {
    if !has_opencode_pending(s) {
        return true;
    }
    let Some(ep) = svc else {
        return false;
    };
    if s.session.is_empty() {
        return false;
    }
    // Bound the whole withdrawal pass, independently of inbox length.
    // Outstanding entries remain pending and block automatic resumption.
    let _ = tokio::time::timeout(Duration::from_secs(6), async {
        let base = format!("/api/session/{}", percent_encode(&s.session));
        if let Some(ref mut msgs) = s.messages {
            for m in msgs.iter_mut() {
                if m.delivered || m.withdrawn == Some(true) {
                    continue;
                }
                let id_enc = percent_encode(&m.id);
                let del = service_api(
                    ep,
                    &format!("{base}/inbox/{id_enc}"),
                    "DELETE",
                    None,
                    Duration::from_secs(3),
                )
                .await;
                if del.is_ok() {
                    match service_api(
                        ep,
                        &format!("{base}/message/{id_enc}"),
                        "GET",
                        None,
                        Duration::from_secs(2),
                    )
                    .await
                    {
                        Ok(resp) => {
                            let data = resp.get("data");
                            if data.and_then(|d| d.get("type")).and_then(Value::as_str)
                                == Some("user")
                                && data.and_then(|d| d.get("id")).and_then(Value::as_str)
                                    == Some(m.id.as_str())
                            {
                                m.delivered = true;
                                m.unconfirmed = None;
                            }
                        }
                        Err(err) => {
                            if m.unconfirmed != Some(true)
                                && err == "Worker OpenCode API returned HTTP 404."
                            {
                                m.withdrawn = Some(true);
                            }
                        }
                    }
                }
            }
        }
    })
    .await;
    let st = state.lock().await;
    st.store.save_state(s);
    !has_opencode_pending(s)
}

struct OcAcc {
    head_texts: Vec<String>,
    head_bytes: usize,
    tail_texts: VecDeque<String>,
    tail_bytes: usize,
    omitted_text_chunks: usize,
    omitted_text_chars: usize,
    text_cap_bytes: usize,
    errors: Vec<String>,
    /// Protocol-integrity failures (oversized lines, unparseable JSON protocol events, stdout read
    /// errors). Kept strictly separate from recoverable transport errors so automatic reconnect
    /// can never erase them.
    protocol_errors: Vec<String>,
    cost: f64,
    reasoning: u64,
    stderr: String,
    tools: u64,
    peak_idle: u64,
    step_open: bool,
    flights: Vec<(String, InFlight)>,
    background: Option<BgFlight>,
}

impl Default for OcAcc {
    fn default() -> Self {
        Self::with_text_cap(MAX_ACC_TEXT_BYTES)
    }
}

impl OcAcc {
    fn with_text_cap(text_cap_bytes: usize) -> Self {
        Self {
            head_texts: Vec::new(),
            head_bytes: 0,
            tail_texts: VecDeque::new(),
            tail_bytes: 0,
            omitted_text_chunks: 0,
            omitted_text_chars: 0,
            text_cap_bytes,
            errors: Vec::new(),
            protocol_errors: Vec::new(),
            cost: 0.0,
            reasoning: 0,
            stderr: String::new(),
            tools: 0,
            peak_idle: 0,
            step_open: false,
            flights: Vec::new(),
            background: None,
        }
    }

    /// Resets all per-attempt accounting when reconnecting after a recoverable transport drop.
    /// Intentionally preserves `protocol_errors` (though reconnect is already blocked whenever
    /// `protocol_errors` is non-empty) and cumulative stats (`cost`, `reasoning`, `tools`, `peak_idle`).
    fn reset_for_reconnect(&mut self) {
        self.errors.clear();
        self.head_texts.clear();
        self.head_bytes = 0;
        self.tail_texts.clear();
        self.tail_bytes = 0;
        self.omitted_text_chunks = 0;
        self.omitted_text_chars = 0;
        self.flights.clear();
        self.background = None;
        self.step_open = false;
    }

    fn push_text(&mut self, t: String) {
        let cap = self.text_cap_bytes;
        let half = cap / 2;
        if self.omitted_text_chunks == 0
            && self
                .head_bytes
                .saturating_add(self.tail_bytes)
                .saturating_add(t.len())
                <= cap
        {
            if self.tail_texts.is_empty()
                && (self.head_texts.is_empty() || self.head_bytes.saturating_add(t.len()) <= half)
            {
                self.head_bytes = self.head_bytes.saturating_add(t.len());
                self.head_texts.push(t);
            } else {
                self.tail_bytes = self.tail_bytes.saturating_add(t.len());
                self.tail_texts.push_back(t);
            }
            return;
        }

        // Over budget: keep head chunks and latest tail chunks in O(1) amortized time, and track
        // omitted middle events explicitly so they are never silently dropped.
        self.tail_bytes = self.tail_bytes.saturating_add(t.len());
        self.tail_texts.push_back(t);
        while self.head_bytes.saturating_add(self.tail_bytes) > cap && self.tail_texts.len() > 1 {
            if let Some(removed) = self.tail_texts.pop_front() {
                self.tail_bytes = self.tail_bytes.saturating_sub(removed.len());
                self.omitted_text_chunks += 1;
                self.omitted_text_chars = self
                    .omitted_text_chars
                    .saturating_add(removed.chars().count());
            }
        }
        while self.head_bytes.saturating_add(self.tail_bytes) > cap && self.head_texts.len() > 1 {
            if let Some(removed) = self.head_texts.pop() {
                self.head_bytes = self.head_bytes.saturating_sub(removed.len());
                self.omitted_text_chunks += 1;
                self.omitted_text_chars = self
                    .omitted_text_chars
                    .saturating_add(removed.chars().count());
            }
        }
    }

    fn joined_text(&self) -> String {
        let mut parts: Vec<std::borrow::Cow<'_, str>> = Vec::with_capacity(
            self.head_texts.len()
                + self.tail_texts.len()
                + usize::from(self.omitted_text_chunks > 0),
        );
        for s in &self.head_texts {
            parts.push(std::borrow::Cow::Borrowed(s.as_str()));
        }
        if self.omitted_text_chunks > 0 {
            parts.push(std::borrow::Cow::Owned(format!(
                "[... {} chars ({} middle events) omitted due to stream text cap ...]",
                self.omitted_text_chars, self.omitted_text_chunks
            )));
        }
        for s in &self.tail_texts {
            parts.push(std::borrow::Cow::Borrowed(s.as_str()));
        }
        parts.join("\n\n")
    }

    fn push_error(&mut self, e: String) {
        if self.errors.len() >= MAX_ACC_ERRORS {
            self.errors.remove(0);
        }
        self.errors.push(e);
    }

    fn push_protocol_error(&mut self, e: String) {
        if self.protocol_errors.len() < MAX_ACC_ERRORS {
            self.protocol_errors.push(e);
        }
    }

    fn has_protocol_errors(&self) -> bool {
        !self.protocol_errors.is_empty()
    }

    fn all_errors(&self) -> Vec<&str> {
        self.errors
            .iter()
            .chain(self.protocol_errors.iter())
            .map(String::as_str)
            .collect()
    }
    fn flight_now(&self, probe: Option<&InFlight>) -> Option<InFlight> {
        if let Some((_, f)) = self.flights.first() {
            return Some(f.clone());
        }
        if let Some(p) = probe {
            return Some(p.clone());
        }
        self.background.as_ref().map(|b| InFlight {
            label: b.label.clone(),
            since: b.since,
            unknown: None,
            background: Some(true),
            count: Some(b.count),
        })
    }

    fn absorb(&mut self, s: &mut JobState, ev: &Value) {
        if let Some(sid) = ev.get("sessionID").and_then(Value::as_str) {
            if !sid.is_empty() && s.session.is_empty() {
                s.session = sid.to_string();
            }
        }
        let part = ev
            .get("part")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
        if ev_type == "text" {
            if let Some(t) = part.get("text").and_then(Value::as_str) {
                if !t.is_empty() {
                    self.push_text(t.to_string());
                }
            }
            s.retry = None;
        }
        if ev_type == "step_start" {
            self.step_open = true;
        }
        if ev_type == "step_finish" {
            self.step_open = false;
            if let Some(c) = part.get("cost").and_then(Value::as_f64) {
                self.cost += c;
            }
            if let Some(r) = part
                .get("tokens")
                .and_then(|t| t.get("reasoning"))
                .and_then(Value::as_u64)
            {
                self.reasoning += r;
            }
            s.retry = None;
        }
        if ev_type == "retry" {
            let attempt = ev
                .get("attempt")
                .and_then(|v| match v {
                    Value::Number(n) => Some(n.to_string()),
                    Value::String(s) => Some(s.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            let msg: String = ev
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(160)
                .collect();
            s.retry = Some(format!("attempt {attempt}: {msg}"));
        }
        if ev_type == "error" {
            let raw = ev.get("error").or_else(|| ev.get("part")).unwrap_or(ev);
            let txt = serde_json::to_string(raw).unwrap_or_default();
            self.push_error(cap(&txt, 1000, &s.log));
        }
        if let Some(bg) = background_update(ev, self.background.as_ref(), now_ms()) {
            self.background = bg;
        }
        let tool = part
            .get("tool")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .or_else(|| {
                if ev_type == "tool_use" {
                    ev.get("tool")
                        .and_then(Value::as_str)
                        .filter(|t| !t.is_empty())
                } else {
                    None
                }
            });
        if let Some(tool) = tool {
            s.last_tool = tool.to_string();
            let input = part
                .get("state")
                .and_then(|st| st.get("input"))
                .or_else(|| part.get("input"))
                .cloned()
                .unwrap_or(Value::Null);
            let key = part
                .get("id")
                .or_else(|| part.get("callID"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("{tool}#{}", self.tools));
            let status = part
                .get("state")
                .and_then(|st| st.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if status == "running" || status == "pending" {
                let entry = InFlight {
                    label: tool_label(tool, tool_input_hint(&input)),
                    since: now_ms(),
                    unknown: None,
                    background: None,
                    count: None,
                };
                if let Some(existing) = self.flights.iter_mut().find(|(k, _)| k == &key) {
                    existing.1 = entry;
                } else {
                    self.flights.push((key, entry));
                }
            } else {
                self.flights.retain(|(k, _)| k != &key);
                self.tools += 1;
            }
            let file = input
                .get("filePath")
                .or_else(|| input.get("file_path"))
                .or_else(|| input.get("path"))
                .and_then(Value::as_str);
            if let Some(f) = file {
                let is_edit = tool.eq_ignore_ascii_case("edit")
                    || tool.eq_ignore_ascii_case("write")
                    || tool.eq_ignore_ascii_case("patch")
                    || tool.eq_ignore_ascii_case("multiedit")
                    || tool.eq_ignore_ascii_case("apply_patch");
                if is_edit && !s.files.iter().any(|x| x == f) {
                    s.files.push(f.to_string());
                }
            }
        }
    }
}

fn build_summary(s: &mut JobState, acc: &OcAcc, status: &str, reason: &str, note: &str) -> String {
    let now = now_ms();
    let total_ms = now.saturating_sub(s.running.unwrap_or(s.started));
    let peak = acc
        .peak_idle
        .max(now.saturating_sub(s.last_event.unwrap_or(s.started)));
    s.extra.insert("tools".into(), json!(acc.tools));
    s.extra.insert("peakIdleMs".into(), json!(peak));
    let waited = s.running.unwrap_or(now).saturating_sub(s.started);
    let mut stats_str = stats_line(
        acc.tools as usize,
        total_ms as i64,
        peak as i64,
        &s.last_tool,
    );
    if waited >= 1000 {
        stats_str.push_str(&format!(
            " · queued {} first",
            crate::state::secs(waited as i64)
        ));
    }

    let last = clean_text(&acc.joined_text());
    let last_display = if last.is_empty() {
        "(none)".to_string()
    } else if last.chars().count() > LAST_TEXT_MAX {
        let tail: String = last
            .chars()
            .rev()
            .take(LAST_TEXT_MAX)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        format!("…{tail}")
    } else {
        last
    };

    let mut lines = vec![
        format!("status: {status} ({reason})"),
        format!("stats: {stats_str}"),
        format!(
            "session: {}{}",
            if s.session.is_empty() {
                "(none)"
            } else {
                &s.session
            },
            if s.session.is_empty() {
                ""
            } else {
                " (pass as `session` to continue or ask what it got done)"
            }
        ),
    ];
    if !note.is_empty() {
        lines.push(note.to_string());
    }
    lines.push(format!(
        "files edited: {}",
        if s.files.is_empty() {
            "(none reported)".to_string()
        } else {
            s.files.join(", ")
        }
    ));
    if let Some(ref sn) = s.note {
        if !sn.is_empty() {
            lines.push(format!("note: {sn}"));
        }
    }
    let all_errs = acc.all_errors();
    if !all_errs.is_empty() {
        let tail: Vec<&str> = all_errs.iter().rev().take(3).rev().copied().collect();
        lines.push(format!("errors: {}", tail.join("\n")));
    }
    if let Some(ref r) = s.retry {
        if !r.is_empty() {
            lines.push(format!("provider retrying ({r})"));
        }
    }
    let stderr_clean = strip_ansi(&acc.stderr).trim().to_string();
    if !stderr_clean.is_empty() {
        let tail: String = stderr_clean
            .chars()
            .rev()
            .take(800)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        lines.push(format!("stderr (tail): {tail}"));
    }
    lines.push(format!("last text: {last_display}"));
    lines.push(format!("log: {}", s.log));
    lines.join("\n")
}

fn spawn_opencode_child(
    exe: &str,
    oc_args: &[String],
    cwd: &Path,
    lease: Option<&ServiceLease>,
    profile: &Profile,
    job_id: &str,
) -> Result<Child, String> {
    let mut env_map = match lease {
        Some(l) => profile.environment(l.svc.as_ref(), cwd, l.svc.is_none()),
        None => {
            let mut m: HashMap<String, String> = env::vars().collect();
            m.insert("PWD".into(), cwd.to_string_lossy().into_owned());
            m
        }
    };
    env_map.insert("WORKERS_INSIDE_WORKER".into(), job_id.to_string());

    let mut cmd = Command::new(exe);
    cmd.args(oc_args)
        .current_dir(cwd)
        .env_clear()
        .envs(&env_map)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    cmd.spawn().map_err(|e| e.to_string())
}

/// Runs an OpenCode job (worker shared-service, standalone fallback, or personal/owner mode).
/// Ports `server.mjs:runAgent` + `runClient` for OpenCode.
pub async fn run_opencode(
    state: Arc<Mutex<ServerState>>,
    job_id: String,
    mut args: JobArgs,
    mut cancel_rx: mpsc::UnboundedReceiver<JobCancel>,
    mut steer_rx: mpsc::UnboundedReceiver<SteerRequest>,
) {
    let (
        exe,
        profile,
        personal,
        default_agent,
        readonly_agent,
        probe_ms,
        max_reply,
        started,
        timeout_ms,
        idle_ms,
        tool_idle_ms,
        log_path,
        store_dir,
        _instance_id,
    ) = {
        let mut st = state.lock().await;
        let personal = st.cfg.worker_set().magic;
        let js = match st.jobs.get(&job_id) {
            Some(j) => j.state.clone(),
            None => return,
        };
        (
            st.cfg.opencode_exe.clone(),
            st.profile.clone(),
            personal,
            st.cfg.default_agent.clone(),
            st.cfg.readonly_agent.clone(),
            st.cfg.probe_ms,
            st.cfg.max_reply,
            js.started,
            js.timeout_ms,
            js.idle_ms,
            js.tool_idle_ms.unwrap_or(js.idle_ms),
            js.log.clone(),
            st.store.state_dir.clone(),
            st.store.instance.clone(),
        )
    };

    let cwd = args
        .directory
        .as_deref()
        .filter(|d| Path::new(d).exists())
        .map(|d| resolve_path(Path::new(d)))
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    // 1. Check prior session DB ownership (worker vs personal).
    let mut check_session = false;
    if let Some(ref ses) = args.session {
        let earlier = {
            let st = state.lock().await;
            let mut best = st.store.previous_session(ses);
            for (k, j) in &st.jobs {
                if k == &job_id {
                    continue;
                }
                let s = &j.state;
                if s.session == *ses
                    && s.status != "queued"
                    && (s.running.is_some()
                        || s.service_mode.is_some()
                        || s.magic_context.is_some())
                    && best.as_ref().is_none_or(|b| s.started > b.started)
                {
                    best = Some(s.clone());
                }
            }
            best
        };
        if let Some(ref e) = earlier {
            let was_owner = e.service_mode.as_deref().unwrap_or("owner") == "owner";
            if was_owner != personal {
                let db_name = if !was_owner { "worker" } else { "personal" };
                let mut st = state.lock().await;
                finish_job(
                    &mut st,
                    &job_id,
                    "failed",
                    format!(
                        "This session belongs to the {db_name} database. Switch the Workers Context setting back to continue it, or start a new session."
                    ),
                    false,
                );
                return;
            }
        }
        check_session = earlier.is_none();
    }

    // 2. Acquire worker profile lease (when not in personal/magic mode).
    let cancelled_flag = Arc::new(AtomicBool::new(false));
    let mut lease: Option<ServiceLease> = None;
    let mut selected_agent: Option<String> = None;

    if !personal {
        let mut default_model_for_pass = {
            let mut st = state.lock().await;
            st.cfg.resolve_model(
                args.worker.as_ref(),
                args.model.as_deref(),
                args.agent.as_deref(),
                args.session.as_deref(),
                args.allow_edits,
                |_| None,
            )
        };

        // Run up to two passes: initial acquisition, and (if `missing_sign_in` just discovered a
        // larger model context window requiring a config cap refresh) one refresh acquisition.
        // Reusing the same loop guarantees cancellation awareness, timeout classification, and full
        // agent/model/sign-in policy re-validation whenever the effective generation changes.
        for cap_pass in 0..2 {
            selected_agent = None;
            let cancel_check_flag = cancelled_flag.clone();
            let cancel_store_dir = store_dir.clone();
            let cancel_job_id = job_id.clone();

            let pick_agent_arg = args.agent.clone();
            let pick_allow_edits = args.allow_edits;
            let pick_def = default_agent.clone();
            let pick_ro = readonly_agent.clone();

            let (wait_tx, mut wait_rx) = mpsc::unbounded_channel::<String>();

            let acquire_fut = profile.acquire(AcquireOptions {
                cancelled: Some(Box::new(move || {
                    cancel_check_flag.load(Ordering::Relaxed)
                        || cancel_store_dir
                            .join(format!("{cancel_job_id}.cancel"))
                            .exists()
                })),
                waiting: Some(Box::new(move |text: &str| {
                    let _ = wait_tx.send(text.to_string());
                })),
                wait_for_config: true,
                continuing: false,
                config_job: Some(ConfigJob {
                    cwd: cwd.clone(),
                    pick_agent: Box::new(move |agents: &[Value]| {
                        if let Some(ref a) = pick_agent_arg {
                            return a.clone();
                        }
                        if pick_allow_edits {
                            return pick_def.clone();
                        }
                        let has_ro = agents
                            .iter()
                            .any(|a| a.get("id").and_then(Value::as_str) == Some(pick_ro.as_str()));
                        if has_ro {
                            pick_ro.clone()
                        } else {
                            pick_def.clone()
                        }
                    }),
                    model: args.model.clone(),
                    default_model: default_model_for_pass.clone(),
                    deadline: started.saturating_add(timeout_ms),
                }),
            });
            tokio::pin!(acquire_fut);

            let acquired = loop {
                tokio::select! {
                    res = &mut acquire_fut => break res,
                    Some(msg) = wait_rx.recv() => {
                        let mut st = state.lock().await;
                        if let Some(j) = st.jobs.get_mut(&job_id) {
                            j.state.profile_note = (!msg.is_empty()).then_some(msg);
                            let snap = j.state.clone();
                            st.store.save_state(&snap);
                        }
                    }
                    Some(_) = cancel_rx.recv() => {
                        cancelled_flag.store(true, Ordering::Relaxed);
                        let mut st = state.lock().await;
                        finish_job(&mut st, &job_id, "cancelled", "cancelled before it started".into(), false);
                        return;
                    }
                }
            };

            let l = match acquired {
                Ok(l) => l,
                Err(e) => {
                    let mut st = state.lock().await;
                    if st.jobs.get(&job_id).is_none_or(|j| j.cancelled)
                        || st.store.cancel_asked(&job_id)
                    {
                        finish_job(
                            &mut st,
                            &job_id,
                            "cancelled",
                            "cancelled before it started".into(),
                            false,
                        );
                    } else if e.code == Some("WORKER_CONFIG_TIMEOUT") {
                        finish_job(
                            &mut st,
                            &job_id,
                            "timeout",
                            format!(
                                "Timed out waiting for the OpenCode config refresh. {}",
                                e.message
                            ),
                            false,
                        );
                    } else {
                        let first = e.message.lines().next().unwrap_or(&e.message);
                        finish_job(
                            &mut st,
                            &job_id,
                            "failed",
                            format!("Could not prepare OpenCode worker: {first}"),
                            false,
                        );
                    }
                    return;
                }
            };

            {
                let mut st = state.lock().await;
                if let Some(j) = st.jobs.get_mut(&job_id) {
                    j.state.profile_note = (!l.note.is_empty()).then(|| l.note.clone());
                    if l.previous_config {
                        j.state.extra.insert("previousConfig".into(), json!(true));
                    } else {
                        j.state.extra.remove("previousConfig");
                    }
                }
            }

            let mut model_ref = args.model.clone().unwrap_or_default();
            if !args.allow_edits || l.svc.is_some() || cap_pass > 0 {
                let prep_res = async {
                    let data = if let Some(ref ep) = l.svc {
                        profile.warm(ep, &cwd).await?;
                        let mut response = service_api(
                            ep,
                            &format!(
                                "/api/agent?directory={}",
                                percent_encode(&cwd.to_string_lossy())
                            ),
                            "GET",
                            None,
                            Duration::from_secs(8),
                        )
                        .await?;
                        response
                            .get_mut("data")
                            .ok_or("Missing OpenCode agent list")?
                            .take()
                    } else {
                        // Standalone must check the project permissions even on its first pass.
                        let helper = l.fork_private_child().map_err(|e| e.message)?;
                        oc_cli(
                            &exe,
                            "agent.list",
                            &[format!("directory={}", cwd.display())],
                            Duration::from_secs(8),
                            Some(None),
                            Some(&helper),
                            &profile,
                        )
                        .await?
                    };
                    let agents = data.as_array().ok_or("Invalid OpenCode agent list")?;
                    let name = if let Some(ref a) = args.agent {
                        a.clone()
                    } else if args.allow_edits {
                        default_agent.clone()
                    } else if agents.iter().any(|a| {
                        a.get("id").and_then(Value::as_str) == Some(readonly_agent.as_str())
                    }) {
                        readonly_agent.clone()
                    } else {
                        default_agent.clone()
                    };
                    let agent = agents
                        .iter()
                        .find(|a| a.get("id").and_then(Value::as_str) == Some(name.as_str()))
                        .cloned();
                    Ok::<_, String>((name, agent))
                }
                .await;

                match prep_res {
                    Ok((name, Some(agent))) => {
                        if !args.allow_edits && !guarded_agent(&agent) {
                            l.release();
                            let mut st = state.lock().await;
                            finish_job(
                                &mut st,
                                &job_id,
                                "failed",
                                format!(
                                    "Agent \"{name}\" can edit without asking in {}; it cannot run a read-only job.",
                                    cwd.display()
                                ),
                                false,
                            );
                            return;
                        }
                        selected_agent = Some(name);
                        if model_ref.is_empty() {
                            model_ref = crate::service::model_ref_string(agent.get("model"));
                        }
                    }
                    Ok((name, None)) => {
                        l.release();
                        let mut st = state.lock().await;
                        finish_job(
                            &mut st,
                            &job_id,
                            "failed",
                            format!("Unknown worker agent \"{name}\" in {}.", cwd.display()),
                            false,
                        );
                        return;
                    }
                    Err(err) => {
                        l.release();
                        let mut st = state.lock().await;
                        let first = err.lines().next().unwrap_or(&err);
                        finish_job(
                            &mut st,
                            &job_id,
                            "failed",
                            format!("Could not prepare OpenCode worker: {first}"),
                            false,
                        );
                        return;
                    }
                }
            }

            if model_ref.is_empty() {
                let chosen_name = selected_agent.clone().unwrap_or_else(|| {
                    args.agent.clone().unwrap_or_else(|| {
                        if args.allow_edits {
                            default_agent.clone()
                        } else {
                            readonly_agent.clone()
                        }
                    })
                });
                let cm = profile.config_model(&chosen_name);
                model_ref = if !cm.is_empty() {
                    cm
                } else {
                    default_model_for_pass.clone()
                };
            }

            let (off_msg, cached_free) = {
                let mut st = state.lock().await;
                let off = if !st.cfg.off_reason(&model_ref).is_empty() {
                    st.cfg.switched_off(&model_ref)
                } else {
                    String::new()
                };
                let cf = st.cfg.find_model(&model_ref).map(|m| m.free);
                (off, cf)
            };
            if !off_msg.is_empty() {
                l.release();
                let mut st = state.lock().await;
                finish_job(&mut st, &job_id, "failed", off_msg, false);
                return;
            }

            match missing_sign_in(
                &profile,
                l.svc.as_ref(),
                &model_ref,
                &cwd,
                args.effort.as_deref(),
                cached_free,
                Some(&l),
            )
            .await
            {
                Ok(msg) if !msg.is_empty() => {
                    l.release();
                    let mut st = state.lock().await;
                    finish_job(&mut st, &job_id, "failed", msg, false);
                    return;
                }
                Err(err) => {
                    l.release();
                    let mut st = state.lock().await;
                    let first = err.lines().next().unwrap_or(&err);
                    finish_job(
                        &mut st,
                        &job_id,
                        "failed",
                        format!("Could not prepare OpenCode worker: {first}"),
                        false,
                    );
                    return;
                }
                Ok(_) => {}
            }

            // If `missing_sign_in` just discovered a model context window larger than the active cap
            // and the worker service doesn't have this cap installed yet, refresh the service lease
            // on pass 1 (repeating cancellation-aware acquisition and all policy checks).
            let cap = {
                let mut st = state.lock().await;
                effective_max_context(args.worker.as_ref(), st.cfg.worker_set().max_context)
            };
            if profile.needs_cap_refresh(&model_ref, cap) {
                l.release();
                if cap_pass > 0 {
                    let mut st = state.lock().await;
                    finish_job(&mut st,&job_id,"failed",format!("OpenCode could not apply the {cap}-token limit to {model_ref} after refresh."),false);
                    return;
                }
                default_model_for_pass = model_ref;
                continue;
            }

            if args.effort.is_some() && args.model.is_none() {
                args.model = Some(model_ref);
            }
            lease = Some(l);
            break;
        }
    }

    if personal && !args.allow_edits {
        let agents = oc_cli(
            &exe,
            "agent.list",
            &[format!("directory={}", cwd.display())],
            Duration::from_secs(8),
            None,
            None,
            &profile,
        )
        .await
        .and_then(|value| {
            let rows = value.as_array().ok_or("Invalid OpenCode agent list")?;
            let name = args
                .agent
                .as_ref()
                .filter(|a| !a.is_empty())
                .unwrap_or_else(|| {
                    if rows.iter().any(|agent| agent["id"] == readonly_agent) {
                        &readonly_agent
                    } else {
                        &default_agent
                    }
                });
            let agent = rows
                .iter()
                .find(|agent| agent["id"] == *name)
                .ok_or_else(|| format!("Unknown agent \"{name}\""))?;
            if !guarded_agent(agent) {
                return Err(format!(
                    "Agent \"{name}\" can edit without asking or lacks permission rules"
                ));
            }
            Ok(name.clone())
        });
        match agents {
            Ok(name) => selected_agent = Some(name),
            Err(reason) => {
                let mut st = state.lock().await;
                finish_job(
                    &mut st,
                    &job_id,
                    "failed",
                    format!(
                        "Cannot verify read-only permissions in {}: {reason}.",
                        cwd.display()
                    ),
                    false,
                );
                return;
            }
        }
    }
    // Automatic resumption must not silently cross a policy change.
    let prepared_hash = lease
        .as_ref()
        .and_then(|l| l.svc.as_ref())
        .and_then(|_| profile.read_manifest().ok().flatten())
        .map(|m| m.hash);
    // Helper to release lease on early exit.
    let release_lease = |l: &mut Option<ServiceLease>| {
        if let Some(lease) = l.take() {
            lease.release();
        }
    };

    // 3. Verify unknown session exists in the selected OpenCode database.
    if check_session {
        if let Some(ref ses) = args.session {
            let verified = match lease.as_ref().and_then(|l| l.svc.as_ref()) {
                Some(ep) => service_api(
                    ep,
                    &format!("/api/session/{}", percent_encode(ses)),
                    "GET",
                    None,
                    Duration::from_secs(8),
                )
                .await
                .ok()
                .and_then(|v| v.get("data").cloned())
                .and_then(|d| d.get("id").and_then(Value::as_str).map(|id| id == ses))
                .unwrap_or(false),
                None => {
                    let svc_opt = lease.as_ref().map(|l| l.svc.as_ref());
                    let helper_lease = match lease.as_ref() {
                        Some(l) if l.svc.is_none() => match l.fork_private_child() {
                            Ok(child) => Some(child),
                            Err(e) => {
                                release_lease(&mut lease);
                                let mut st = state.lock().await;
                                finish_job(
                                    &mut st,
                                    &job_id,
                                    "failed",
                                    format!("Could not protect session lookup: {}", e.message),
                                    false,
                                );
                                return;
                            }
                        },
                        _ => None,
                    };
                    let ok = oc_cli(
                        &exe,
                        "session.get",
                        &[format!("sessionID={ses}")],
                        Duration::from_secs(8),
                        svc_opt,
                        helper_lease.as_ref(),
                        &profile,
                    )
                    .await
                    .ok()
                    .and_then(|d| d.get("id").and_then(Value::as_str).map(|id| id == ses))
                    .unwrap_or(false);
                    if let Some(hl) = helper_lease {
                        hl.release();
                    }
                    ok
                }
            };
            if !verified {
                release_lease(&mut lease);
                let mut st = state.lock().await;
                finish_job(
                    &mut st,
                    &job_id,
                    "failed",
                    "Could not verify this session in the selected OpenCode database. Check the Workers Context setting or start a new session.".into(),
                    false,
                );
                return;
            }
        }
    }

    // 4. Refuse duplicate concurrent runs on the same OpenCode session, and clear uncleared messages.
    if let Some(ref ses) = args.session {
        let (dup_running, mut uncleared) = {
            let st = state.lock().await;
            let mut prev: Vec<JobState> = st
                .store
                .shared_states(now_ms())
                .into_iter()
                .filter(|x| !st.jobs.contains_key(&x.id))
                .collect();
            prev.extend(st.jobs.values().map(|j| j.state.clone()));
            let matching: Vec<JobState> = prev
                .into_iter()
                .filter(|x| x.id != job_id && x.session == *ses)
                .collect();
            let dup = matching.iter().any(|x| x.status == "running");
            let uncl: Vec<JobState> = matching.into_iter().filter(has_opencode_pending).collect();
            (dup, uncl)
        };
        if dup_running {
            release_lease(&mut lease);
            let mut st = state.lock().await;
            finish_job(
                &mut st,
                &job_id,
                "failed",
                "Another bridge job is already running this OpenCode session.".into(),
                false,
            );
            return;
        }
        if !uncleared.is_empty() {
            let ep = match lease.as_ref() {
                Some(l) => l.svc.clone(),
                None => owner_endpoint(),
            };
            let mut all_ok = true;
            for prev_state in &mut uncleared {
                if !withdraw_opencode_messages(&state, prev_state, ep.as_ref()).await {
                    all_ok = false;
                }
            }
            if !all_ok {
                release_lease(&mut lease);
                let mut st = state.lock().await;
                finish_job(
                    &mut st,
                    &job_id,
                    "failed",
                    "Could not clear an earlier job's undelivered OpenCode messages. This session was left idle.".into(),
                    false,
                );
                return;
            }
        }
    }

    // Check cancelled before spawning.
    if cancel_rx.try_recv().is_ok() || {
        let st = state.lock().await;
        st.jobs.get(&job_id).is_none_or(|j| j.cancelled) || st.store.cancel_asked(&job_id)
    } {
        release_lease(&mut lease);
        let mut st = state.lock().await;
        finish_job(
            &mut st,
            &job_id,
            "cancelled",
            "cancelled before it started".into(),
            false,
        );
        return;
    }

    if Path::new(&exe).is_absolute() && !Path::new(&exe).exists() {
        release_lease(&mut lease);
        let mut st = state.lock().await;
        finish_job(
            &mut st,
            &job_id,
            "failed",
            format!("opencode executable not found: {exe} (set OPENCODE_EXE)"),
            false,
        );
        return;
    }

    // 5. Build OpenCode CLI args & spawn.
    let chosen_agent = selected_agent.unwrap_or_else(|| {
        let st_opt = state.try_lock();
        if let Ok(st) = st_opt {
            st.cfg.pick_agent(args.agent.as_deref(), args.allow_edits)
        } else if let Some(ref a) = args.agent {
            a.clone()
        } else if args.allow_edits {
            default_agent.clone()
        } else {
            readonly_agent.clone()
        }
    });
    let model_for_cli = if let Some(ref m) = args.model {
        m.clone()
    } else if args.effort.is_some() {
        let mut st = state.lock().await;
        st.cfg.resolve_model(
            args.worker.as_ref(),
            None,
            args.agent.as_deref(),
            args.session.as_deref(),
            args.allow_edits,
            |_| None,
        )
    } else {
        String::new()
    };

    let service_mode = match &lease {
        Some(l) if l.svc.is_some() => "worker",
        Some(_) => "standalone",
        None => "owner",
    };
    let title = if lease.as_ref().and_then(|l| l.svc.as_ref()).is_some() {
        format!("claude-delegate {job_id}")
    } else {
        "claude-delegate".to_string()
    };
    if let Some(ref l) = lease {
        if let Err(e) = l.starting(&title, args.session.as_deref()) {
            release_lease(&mut lease);
            let mut st = state.lock().await;
            finish_job(
                &mut st,
                &job_id,
                "failed",
                format!("Failed to record worker service lease: {}", e.message),
                false,
            );
            return;
        }
    }

    let build_oc_args = |ses: Option<&str>, attach: &[String], lease_ref: Option<&ServiceLease>| {
        let mut a = vec![
            "run".to_string(),
            "--format".into(),
            "json".into(),
            "--archived".into(),
            "--agent".into(),
            chosen_agent.clone(),
        ];
        if let Some(l) = lease_ref {
            a.extend(Profile::target_args(l.svc.as_ref()));
        }
        if let Some(s) = ses.filter(|s| !s.is_empty()) {
            a.push("--session".into());
            a.push(s.to_string());
        } else {
            a.push("--title".into());
            a.push(title.clone());
        }
        if !model_for_cli.is_empty() {
            let m = match args.effort.as_deref().filter(|e| !e.is_empty()) {
                Some(eff) => format!("{model_for_cli}#{eff}"),
                None => model_for_cli.clone(),
            };
            a.push("--model".into());
            a.push(m);
        }
        if args.allow_edits {
            a.push("--auto".into());
        }
        for f in attach {
            a.push("--file".into());
            a.push(f.clone());
        }
        a
    };

    let stdin_for = |text: &str| {
        if args.allow_edits {
            text.to_string()
        } else {
            format!("{READ_ONLY_NOTE}\n\n{text}")
        }
    };

    let _ = fs::create_dir_all(&store_dir);
    let mut log_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)
        .ok();

    let initial_args = build_oc_args(args.session.as_deref(), &args.files, lease.as_ref());
    let mut child =
        match spawn_opencode_child(&exe, &initial_args, &cwd, lease.as_ref(), &profile, &job_id) {
            Ok(c) => c,
            Err(e) => {
                release_lease(&mut lease);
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

    let mut child_pid = child.id().unwrap_or(0);
    let child_birth = process_birth(child_pid).ok().flatten();
    if let Some(ref l) = lease {
        if let Err(e) = l.bind_client(child_pid) {
            if let Some(ref b) = child_birth {
                workers_core::identity::kill_verified_tree(child_pid, b);
            }
            let _ = child.start_kill();
            let mut ec = None;
            confirm_child_exit_or_abandon(&mut child, &mut ec, &lease, Duration::from_secs(2))
                .await;
            drop(log_file);
            release_lease(&mut lease);
            let mut st = state.lock().await;
            finish_job(
                &mut st,
                &job_id,
                "failed",
                format!(
                    "Failed to bind worker client to service lease: {}",
                    e.message
                ),
                false,
            );
            return;
        }
    }

    let mut owner_ep: Option<ServiceEndpoint> = if lease.is_none() {
        owner_endpoint()
    } else {
        None
    };

    let can_steer = service_mode != "standalone";
    let transitioned = {
        let mut st = state.lock().await;
        let can_run = st
            .jobs
            .get(&job_id)
            .is_some_and(|j| j.state.is_pending() && !j.cancelled)
            && !st.store.cancel_asked(&job_id)
            && st.store.holds_slot_for(&job_id);
        if can_run {
            if let Some(j) = st.jobs.get_mut(&job_id) {
                j.state.status = "running".into();
                j.state.child_pid = Some(child_pid);
                j.state.child_birth = child_birth.clone();
                j.state.running = Some(now_ms());
                j.state.last_event = Some(now_ms());
                j.state.service_mode = Some(service_mode.into());
                j.state.magic_context = Some(lease.is_none());
                if can_steer {
                    j.state.message_relay = Some(true);
                }
                let snap = j.state.clone();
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
        if let Some(ref b) = child_birth {
            workers_core::identity::kill_verified_tree(child_pid, b);
        }
        let _ = child.start_kill();
        let mut ec = None;
        confirm_child_exit_or_abandon(&mut child, &mut ec, &lease, Duration::from_secs(2)).await;
        drop(log_file);
        release_lease(&mut lease);
        return;
    }

    // Warn if resuming a session that is still busy in OpenCode.
    if let Some(ref ses) = args.session {
        let busy_exe = exe.clone();
        let busy_ses = ses.clone();
        let busy_profile = profile.clone();
        let busy_mode = match lease.as_ref().and_then(|l| l.svc.clone()) {
            Some(ep) => OcMode::Endpoint(ep),
            None => OcMode::from_service_mode(Some(service_mode)),
        };
        let busy_state = state.clone();
        let busy_jid = job_id.clone();
        tokio::spawn(async move {
            if session_busy(&busy_exe, &busy_ses, &busy_mode, &busy_profile).await == Some(true) {
                let mut st = busy_state.lock().await;
                if let Some(j) = st.jobs.get_mut(&busy_jid) {
                    if j.state.status == "running" {
                        j.state.note = Some(
                            "its session was still busy with an earlier run when this job started; `cancel` on the earlier job interrupts that run".into(),
                        );
                        let snap = j.state.clone();
                        st.store.save_state(&snap);
                    }
                }
            }
        });
    }

    let max_resumes = env_number(
        env::var("WORKERS_OPENCODE_RESUMES").ok().as_deref(),
        2.0,
        0.0,
    ) as u32;
    let resume_wait_ms = env_number(
        env::var("WORKERS_OPENCODE_RESUME_WAIT_MS").ok().as_deref(),
        5000.0,
        0.0,
    ) as u64;
    let probe_every = probe_ms.min((idle_ms / 2).max(250));

    let mut acc = OcAcc::default();
    let mut oc_session_ready = false;
    let mut resumed_count: u32 = 0;
    let mut dirty = false;

    let mut probe_busy = false;
    let mut probe_at: u64 = 0;
    let mut probe_flight: Option<InFlight> = None;
    let mut probe_answered: u64 = 0;
    let (probe_tx, mut probe_rx) = mpsc::channel::<(u64, Option<InFlight>)>(8);
    let mut msg_poll_busy = false;
    let (msg_poll_tx, mut msg_poll_rx) = mpsc::channel::<Vec<String>>(4);

    type OcRelayReceipts = Arc<Mutex<HashMap<String, (u64, Result<String, String>)>>>;
    let relay_receipts: OcRelayReceipts = Arc::new(Mutex::new(HashMap::new()));
    let relay_in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let mut next_prompt = stdin_for(&args.prompt);

    let wall_deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.tick().await;

    // Outer loop supports service-drop auto-resume (re-spawning child in the same session).
    let mut admission_handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    let mut msg_poll_handle: Option<tokio::task::JoinHandle<()>> = None;
    'attempt: loop {
        let attempt_ended = Arc::new(AtomicBool::new(false));
        // Write prompt to stdin and close, tracking the task handle for explicit cleanup on abort.
        let stdin_task = child.stdin.take().map(|mut stdin| {
            let text_bytes = next_prompt.as_bytes().to_vec();
            let state_w = state.clone();
            let job_id_w = job_id.clone();
            let ended_w = attempt_ended.clone();
            tokio::spawn(async move {
                // Guard the actual prompt write boundary against last-moment cancellation.
                if ended_w.load(Ordering::SeqCst) {
                    return;
                }
                let still_active = {
                    let st = state_w.lock().await;
                    st.jobs
                        .get(&job_id_w)
                        .is_some_and(|j| j.state.is_pending() && !j.cancelled)
                        && !st.store.cancel_asked(&job_id_w)
                };
                if !still_active || ended_w.load(Ordering::SeqCst) {
                    return;
                }
                let _ = stdin.write_all(&text_bytes).await;
                let _ = stdin.shutdown().await;
            })
        });

        struct StreamLine {
            text: String,
            total_bytes: usize,
            truncated: bool,
            _permit: tokio::sync::OwnedSemaphorePermit,
        }

        enum StreamEvent {
            Line(StreamLine),
            ReadError(String),
        }

        let max_line_bytes = effective_max_stream_line_bytes();
        let queue_byte_budget = MAX_STDOUT_QUEUE_BYTES.max(max_line_bytes);
        let queue_sem = Arc::new(tokio::sync::Semaphore::new(queue_byte_budget));

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (line_tx, mut line_rx) = mpsc::channel::<StreamEvent>(64);
        let (err_tx, mut err_rx) = mpsc::channel::<String>(32);

        let stdout_task = stdout.map(|out| {
            let ltx = line_tx.clone();
            let sem = queue_sem.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(out);
                let mut buf = Vec::new();
                loop {
                    match read_capped_line(&mut reader, &mut buf, max_line_bytes).await {
                        Ok((0, _)) => break,
                        Err(e) => {
                            let _ = ltx.send(StreamEvent::ReadError(e.to_string())).await;
                            break;
                        }
                        Ok((total_bytes, truncated)) => {
                            let s = String::from_utf8_lossy(&buf).into_owned();
                            let weight = s.len().clamp(1, queue_byte_budget) as u32;
                            let Ok(permit) = sem.clone().acquire_many_owned(weight).await else {
                                break;
                            };
                            if ltx
                                .send(StreamEvent::Line(StreamLine {
                                    text: s,
                                    total_bytes,
                                    truncated,
                                    _permit: permit,
                                }))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
            })
        });
        drop(line_tx);

        let stderr_task = stderr.map(|mut err_stream| {
            let etx = err_tx.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    match err_stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let s = String::from_utf8_lossy(&buf[..n]).into_owned();
                            if etx.send(s).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            })
        });
        drop(err_tx);

        let mut stdout_done = false;
        let mut stderr_done = false;
        let mut exit_code: Option<i32> = None;

        // Helper closure to end the job cleanly on cancel / timeout / failure.
        let mut abort_reason: Option<(&'static str, String, bool)> = None;

        loop {
            if stdout_done && stderr_done && exit_code.is_some() {
                break;
            }

            tokio::select! {
                _ = tokio::time::sleep_until(wall_deadline) => {
                    let flight = acc.flight_now(probe_flight.as_ref());
                    let detail = match &flight {
                        Some(f) if f.unknown != Some(true) => format!("; {}", flight_phrase(f, now_ms())),
                        _ => String::new(),
                    };
                    abort_reason = Some((
                        "timeout",
                        format!("wall-clock limit {}s{detail}", timeout_ms as f64 / 1000.0),
                        false,
                    ));
                    break;
                }
                Some(kind) = cancel_rx.recv() => {
                    let (reason, fast) = match kind {
                        JobCancel::User => ("stopped by `cancel`".to_string(), false),
                        JobCancel::Shutdown => ("its Claude session closed".to_string(), true),
                    };
                    abort_reason = Some(("cancelled", reason, fast));
                    break;
                }
                maybe_line = line_rx.recv(), if !stdout_done => {
                    match maybe_line {
                        Some(StreamEvent::ReadError(err)) => {
                            acc.push_protocol_error(format!(
                                "OpenCode stdout read failed: {err}; output stream is incomplete."
                            ));
                            stdout_done = true;
                        }
                        Some(StreamEvent::Line(stream_line)) => {
                            let raw_line = stream_line.text;
                            if let Some(ref mut lf) = log_file {
                                let _ = lf.write_all(raw_line.as_bytes());
                                // Preserve line boundaries in the raw log when an oversized line
                                // was truncated before its trailing newline.
                                if stream_line.truncated && !raw_line.ends_with('\n') {
                                    let _ = lf.write_all(b"\n");
                                }
                            }
                            let now = now_ms();
                            probe_flight = None;
                            let event = if stream_line.truncated {
                                // Never silently drop an oversized event and return a partial or
                                // preliminary answer as success: record an explicit protocol failure.
                                acc.push_protocol_error(format!(
                                    "OpenCode emitted an oversized stdout event ({} bytes, exceeding the {} byte stream line cap); output could not be safely parsed.",
                                    stream_line.total_bytes, max_line_bytes
                                ));
                                None
                            } else {
                                let trimmed = raw_line.trim();
                                if looks_like_json_protocol_event(trimmed) {
                                    match parse_node_json_value(trimmed) {
                                        Ok(ev) => Some(ev),
                                        Err(err) => {
                                            acc.push_protocol_error(format!(
                                                "OpenCode emitted an unparseable JSON protocol event ({err}); output could not be safely interpreted."
                                            ));
                                            None
                                        }
                                    }
                                } else {
                                    None
                                }
                            };
                            let mut lease_track_err: Option<String> = None;
                            {
                                let mut st = state.lock().await;
                                if let Some(j) = st.jobs.get_mut(&job_id) {
                                    let prev_ev = j.state.last_event.unwrap_or(j.state.started);
                                    acc.peak_idle = acc.peak_idle.max(now.saturating_sub(prev_ev));
                                    j.state.last_event = Some(now);
                                    if let Some(ref ev) = event {
                                        acc.absorb(&mut j.state, ev);
                                        if !j.state.session.is_empty() {
                                            if ev.get("sessionID").and_then(Value::as_str) == Some(j.state.session.as_str()) {
                                                oc_session_ready = true;
                                            }
                                            if let Some(ref l) = lease {
                                                if let Err(e) = l.track(&j.state.session) {
                                                    lease_track_err = Some(e.message);
                                                }
                                            } else if owner_ep.is_none() {
                                                owner_ep = owner_endpoint();
                                            }
                                        }
                                    }
                                }
                            }
                            if let Some(err) = lease_track_err {
                                abort_reason = Some((
                                    "failed",
                                    format!("Failed to persist worker session lease: {err}"),
                                    false,
                                ));
                                break;
                            }
                            dirty = true;
                        }
                        None => {
                            stdout_done = true;
                        }
                    }
                }
                maybe_err = err_rx.recv(), if !stderr_done => {
                    match maybe_err {
                        Some(chunk) => {
                            acc.stderr.push_str(&chunk);
                            if acc.stderr.len() > 4000 {
                                let cut = acc.stderr.len() - 4000;
                                // Ensure UTF-8 char boundary
                                let mut idx = cut;
                                while idx < acc.stderr.len() && !acc.stderr.is_char_boundary(idx) {
                                    idx += 1;
                                }
                                acc.stderr.drain(..idx);
                            }
                            let now = now_ms();
                            probe_flight = None;
                            let mut st = state.lock().await;
                            if let Some(j) = st.jobs.get_mut(&job_id) {
                                let prev_ev = j.state.last_event.unwrap_or(j.state.started);
                                acc.peak_idle = acc.peak_idle.max(now.saturating_sub(prev_ev));
                                j.state.last_event = Some(now);
                            }
                        }
                        None => {
                            stderr_done = true;
                        }
                    }
                }
                status_res = child.wait(), if exit_code.is_none() => {
                    match status_res {
                        Ok(st) => exit_code = Some(st.code().unwrap_or(1)),
                        Err(e) => {
                            abort_reason = Some(("failed", format!("Could not wait for OpenCode: {e}"), false));
                            break;
                        }
                    }
                }
                Some(delivered_ids) = msg_poll_rx.recv() => {
                    msg_poll_busy = false;
                    msg_poll_handle = None;
                    apply_delivered_opencode_messages(&state, &job_id, &delivered_ids).await;
                }
                Some((asked, found)) = probe_rx.recv() => {
                    probe_busy = false;
                    probe_at = now_ms();
                    let cur_last = {
                        let st = state.lock().await;
                        st.jobs.get(&job_id).and_then(|j| j.state.last_event).unwrap_or(0)
                    };
                    if asked == cur_last {
                        probe_flight = found;
                        probe_answered = asked;
                    }
                }
                Some(req) = steer_rx.recv() => {
                    let ready = oc_session_ready && exit_code.is_none();
                    let ep = lease
                        .as_ref()
                        .and_then(|l| l.svc.clone())
                        .or_else(|| owner_ep.clone());
                    let state_s = state.clone();
                    let job_id_s = job_id.clone();
                    let ended_s = attempt_ended.clone();
                    admission_handles.retain(|h| !h.is_finished());
                    admission_handles.push(tokio::spawn(async move {
                        let res = handle_opencode_steer(
                            &state_s,
                            &job_id_s,
                            &req.id,
                            &req.text,
                            ready,
                            ep.as_ref(),
                            &ended_s,
                        )
                        .await;
                        let _ = req.reply.send(res);
                    }));
                }
                _ = tick.tick() => {
                    let now = now_ms();
                    let (last_ev, cur_session, cancel_requested, has_pending_msgs) = {
                        let mut st = state.lock().await;
                        let cancel_req = st.store.cancel_asked(&job_id);
                        let (le, ses, pend, snap_to_save) = if let Some(j) = st.jobs.get_mut(&job_id) {
                            let flight = acc.flight_now(probe_flight.as_ref());
                            let cur_label = j.state.in_flight.as_ref().map(|f| f.label.as_str()).unwrap_or("");
                            let new_label = flight.as_ref().map(|f| f.label.as_str()).unwrap_or("");
                            if cur_label != new_label {
                                j.state.in_flight = flight;
                                dirty = true;
                            }
                            let snap = dirty.then(|| j.state.clone());
                            (
                                j.state.last_event.unwrap_or(j.state.started),
                                j.state.session.clone(),
                                has_opencode_pending(&j.state),
                                snap,
                            )
                        } else {
                            (now, String::new(), false, None)
                        };
                        if let Some(snap) = snap_to_save {
                            if st.store.save_state(&snap) {
                                dirty = false;
                            }
                        }
                        (le, ses, cancel_req, pend)
                    };

                    if cancel_requested {
                        abort_reason = Some((
                            "cancelled",
                            "stopped by `cancel` from another session".into(),
                            false,
                        ));
                        break;
                    }

                    // Poll cross-instance message relays off the main loop so slow HTTP
                    // admission never stalls cancellation, stdout draining, or deadlines.
                    if can_steer {
                        let relayed = {
                            let st = state.lock().await;
                            scan_message_relays(&st, &job_id, now)
                        };
                        relay_receipts.lock().await.retain(|_, (dl, _)| *dl > now);
                        for (req_id, relay_path, deadline, text) in relayed {
                            if let Some((_, cached)) =
                                relay_receipts.lock().await.get(&req_id).cloned()
                            {
                                let reply_val = match cached {
                                    Ok(msg) => json!({ "reply": [msg] }),
                                    Err(err) => json!({ "reply": [format!("{job_id}: {err}"), true] }),
                                };
                                if now_ms() < deadline && relay_path.exists() {
                                    let _ = workers_core::lock::atomic_write_retry(
                                        &relay_path,
                                        format!("{reply_val}\n").as_bytes(),
                                    );
                                }
                                continue;
                            }
                            if relay_in_flight.lock().await.contains(&req_id) {
                                continue;
                            }
                            if deadline.saturating_sub(now_ms()) < 10_500 {
                                let res: Result<String, String> = Err(
                                    "The message was not sent because its relay deadline was too close."
                                        .into(),
                                );
                                let reply_val =
                                    json!({ "reply": [format!("{job_id}: {}", res.as_ref().unwrap_err()), true] });
                                relay_receipts.lock().await.insert(req_id, (deadline, res));
                                if now_ms() < deadline && relay_path.exists() {
                                    let _ = workers_core::lock::atomic_write_retry(
                                        &relay_path,
                                        format!("{reply_val}\n").as_bytes(),
                                    );
                                }
                                continue;
                            }
                            relay_in_flight.lock().await.insert(req_id.clone());
                            let ready = oc_session_ready && exit_code.is_none();
                            let ep = lease
                                .as_ref()
                                .and_then(|l| l.svc.clone())
                                .or_else(|| owner_ep.clone());
                            let state_s = state.clone();
                            let job_id_s = job_id.clone();
                            let ended_s = attempt_ended.clone();
                            let receipts_s = relay_receipts.clone();
                            let inflight_s = relay_in_flight.clone();
                            admission_handles.retain(|h| !h.is_finished());
                            admission_handles.push(tokio::spawn(async move {
                                let res = handle_opencode_steer(
                                    &state_s,
                                    &job_id_s,
                                    &req_id,
                                    &text,
                                    ready,
                                    ep.as_ref(),
                                    &ended_s,
                                )
                                .await;
                                let reply_val = match &res {
                                    Ok(msg) => json!({ "reply": [msg] }),
                                    Err(err) => {
                                        json!({ "reply": [format!("{job_id_s}: {err}"), true] })
                                    }
                                };
                                receipts_s.lock().await.insert(req_id.clone(), (deadline, res));
                                inflight_s.lock().await.remove(&req_id);
                                if now_ms() < deadline && relay_path.exists() {
                                    let _ = workers_core::lock::atomic_write_retry(
                                        &relay_path,
                                        format!("{reply_val}\n").as_bytes(),
                                    );
                                }
                            }));
                        }
                    }

                    // Poll pending OpenCode messages for delivery in background so slow service
                    // responses never stall stdout draining, cancellation or deadlines.
                    if oc_session_ready && has_pending_msgs && !cur_session.is_empty() && !msg_poll_busy {
                        if let Some(ep) = lease.as_ref().and_then(|l| l.svc.clone()).or_else(|| owner_ep.clone()) {
                            let msgs_snapshot: Vec<String> = {
                                let st = state.lock().await;
                                st.jobs
                                    .get(&job_id)
                                    .and_then(|j| j.state.messages.as_ref())
                                    .map(|ms| {
                                        ms.iter()
                                            .filter(|m| !m.delivered && m.withdrawn != Some(true))
                                            .map(|m| m.id.clone())
                                            .collect()
                                    })
                                    .unwrap_or_default()
                            };
                            if !msgs_snapshot.is_empty() {
                                msg_poll_busy = true;
                                let m_tx = msg_poll_tx.clone();
                                let base = format!("/api/session/{}", percent_encode(&cur_session));
                                msg_poll_handle = Some(tokio::spawn(async move {
                                    let mut delivered_ids = Vec::new();
                                    for mid in msgs_snapshot {
                                        if let Ok(resp) = service_api(
                                            &ep,
                                            &format!("{base}/message/{}", percent_encode(&mid)),
                                            "GET",
                                            None,
                                            Duration::from_secs(2),
                                        )
                                        .await
                                        {
                                            let data = resp.get("data");
                                            if data.and_then(|d| d.get("type")).and_then(Value::as_str) == Some("user")
                                                && data.and_then(|d| d.get("id")).and_then(Value::as_str) == Some(mid.as_str())
                                            {
                                                delivered_ids.push(mid);
                                            }
                                        }
                                    }
                                    let _ = m_tx.send(delivered_ids).await;
                                }));
                            }
                        }
                    }

                    // Silent step probe.
                    let quiet_ms = now.saturating_sub(last_ev);
                    if !cur_session.is_empty()
                        && acc.step_open
                        && acc.flights.is_empty()
                        && !probe_busy
                        && quiet_ms >= probe_every
                        && now.saturating_sub(probe_at) >= probe_every
                    {
                        probe_busy = true;
                        let p_exe = exe.clone();
                        let p_ses = cur_session.clone();
                        let p_profile = profile.clone();
                        let p_mode = match lease.as_ref().and_then(|l| l.svc.clone()) {
                            Some(ep) => OcMode::Endpoint(ep),
                            None => OcMode::from_service_mode(Some(service_mode)),
                        };
                        let p_tx = probe_tx.clone();
                        tokio::spawn(async move {
                            let found = match session_messages(&p_exe, &p_ses, &p_mode, &p_profile).await {
                                Ok(data) => find_running_tool(&data, now_ms()),
                                Err(_) => Some(InFlight {
                                    label: "a tool call (OpenCode could not say which)".into(),
                                    since: last_ev,
                                    unknown: Some(true),
                                    background: None,
                                    count: None,
                                }),
                            };
                            let _ = p_tx.send((last_ev, found)).await;
                        });
                    }

                    // Idle check.
                    let flight = acc.flight_now(probe_flight.as_ref());
                    let (limit_ms, expired) = idle_verdict(quiet_ms, idle_ms, tool_idle_ms, flight.is_some());
                    if expired && !(probe_busy && probe_answered != last_ev) {
                        let reason = idle_reason(limit_ms, flight.as_ref(), now);
                        abort_reason = Some(("timeout", reason, false));
                        break;
                    }
                }
            }
        }

        // Mark attempt ended, stop accepting new steering, and clean up spawned I/O tasks so
        // nothing leaks across attempts or abort.
        attempt_ended.store(true, Ordering::SeqCst);
        oc_session_ready = false;
        if let Some(h) = stdin_task {
            h.abort();
        }
        if let Some(h) = stdout_task {
            h.abort();
        }
        if let Some(h) = stderr_task {
            h.abort();
        }

        // Handle abort (cancel or timeout).
        if let Some((status, reason, fast)) = abort_reason {
            let mut killed = false;
            {
                let mut st = state.lock().await;
                if let Some(j) = st.jobs.get_mut(&job_id) {
                    j.steer_tx = None;
                    killed = kill_job_tree(&j.state);
                }
            }
            if !killed && exit_code.is_none() {
                let _ = child.start_kill();
            }
            // Confirm standalone child termination before releasing the private lease; if exit
            // cannot be confirmed in time, abandon the lease so the child's PID stays on disk.
            let exit_wait = if fast {
                Duration::from_millis(500)
            } else {
                Duration::from_secs(3)
            };
            confirm_child_exit_or_abandon(&mut child, &mut exit_code, &lease, exit_wait).await;
            // Settle all in-flight steering admissions and delivery polls BEFORE withdrawing
            // pending messages or inspecting the transcript (matches Node's clearOpenCodeMessages).
            settle_steering_admissions(
                &mut admission_handles,
                &mut msg_poll_handle,
                &mut msg_poll_rx,
                &mut msg_poll_busy,
                &mut steer_rx,
                &state,
                &job_id,
            )
            .await;
            {
                let mut st = state.lock().await;
                if let Some(j) = st.jobs.get_mut(&job_id) {
                    j.tree_kill_requested = killed;
                    j.state.in_flight = None;
                }
            }
            let cur_ses = {
                let st = state.lock().await;
                st.jobs
                    .get(&job_id)
                    .map(|j| j.state.session.clone())
                    .unwrap_or_default()
            };

            let note = if fast {
                if let Some(ref l) = lease {
                    l.abandon();
                }
                if !cur_ses.is_empty() {
                    if let Some(ref ep) = lease
                        .as_ref()
                        .and_then(|l| l.svc.clone())
                        .or_else(|| owner_ep.clone())
                    {
                        let _ = Profile::interrupt(ep, &cur_ses).await;
                    }
                }
                clear_job_messages(
                    &state,
                    &job_id,
                    lease
                        .as_ref()
                        .and_then(|l| l.svc.as_ref())
                        .or(owner_ep.as_ref()),
                )
                .await;
                resume_note(false, &cur_ses, None, None)
            } else if cur_ses.is_empty() {
                if let Some(ref l) = lease {
                    if l.svc.is_some() {
                        l.abandon();
                    }
                }
                resume_note(false, "", None, None)
            } else {
                let mode = match lease.as_ref().and_then(|l| l.svc.clone()) {
                    Some(ep) => OcMode::Endpoint(ep),
                    None => OcMode::from_service_mode(Some(service_mode)),
                };
                let (interrupted, busy) = stop_session(&exe, &cur_ses, &mode, &profile).await;
                clear_job_messages(
                    &state,
                    &job_id,
                    lease
                        .as_ref()
                        .and_then(|l| l.svc.as_ref())
                        .or(owner_ep.as_ref()),
                )
                .await;
                resume_note(false, &cur_ses, interrupted, busy)
            };

            let reply = {
                let mut st = state.lock().await;
                let mut js = st
                    .jobs
                    .get(&job_id)
                    .map(|j| j.state.clone())
                    .unwrap_or_default();
                let s = build_summary(&mut js, &acc, status, &reason, &note);
                if let Some(j) = st.jobs.get_mut(&job_id) {
                    j.state = js;
                }
                s
            };
            release_lease(&mut lease);
            let mut st = state.lock().await;
            finish_job(&mut st, &job_id, status, reply, false);
            return;
        }

        // Settle all in-flight steering admissions and delivery polls BEFORE reconnect, failure,
        // or success cleanup withdraws pending messages and inspects the transcript.
        settle_steering_admissions(
            &mut admission_handles,
            &mut msg_poll_handle,
            &mut msg_poll_rx,
            &mut msg_poll_busy,
            &mut steer_rx,
            &state,
            &job_id,
        )
        .await;

        // Normal child exit: evaluate result or auto-resume on service drop.
        let code = exit_code.unwrap_or(1);
        let text = clean_text(&acc.joined_text());
        let ok =
            code == 0 && !text.is_empty() && acc.errors.is_empty() && !acc.has_protocol_errors();

        let (cur_ses, running_at) = {
            let st = state.lock().await;
            let js = st.jobs.get(&job_id).map(|j| &j.state);
            (
                js.map(|s| s.session.clone()).unwrap_or_default(),
                js.and_then(|s| s.running).unwrap_or(started),
            )
        };
        let left_ms = timeout_ms.saturating_sub(now_ms().saturating_sub(running_at));
        let mut drop_check = acc.errors.clone();
        drop_check.push(acc.stderr.clone());

        if !ok
            && !acc.has_protocol_errors()
            && !cur_ses.is_empty()
            && resumed_count < max_resumes
            && left_ms > resume_wait_ms + 30_000
            && service_dropped(&drop_check)
        {
            resumed_count += 1;
            let note_str = format!(
                "OpenCode's service dropped this job's connection {}; it went on in the same session each time",
                if resumed_count == 1 {
                    "once".to_string()
                } else {
                    format!("{resumed_count} times")
                }
            );
            if let Some(ref mut lf) = log_file {
                let last_two: Vec<&String> = acc.errors.iter().rev().take(2).rev().collect();
                let entry = json!({
                    "type": "bridge",
                    "note": "connection to the service lost; resuming the session",
                    "errors": last_two,
                });
                let _ = writeln!(lf, "{entry}");
            }
            acc.reset_for_reconnect();
            probe_flight = None;

            {
                let mut st = state.lock().await;
                if let Some(j) = st.jobs.get_mut(&job_id) {
                    j.state.extra.insert("resumed".into(), json!(resumed_count));
                    j.state.note = Some(note_str);
                    j.state.last_event = Some(now_ms());
                    let snap = j.state.clone();
                    st.store.save_state(&snap);
                }
            }

            let reconnect_abort = |status: &'static str,
                                   reason: String,
                                   fast: bool,
                                   lease_opt: Option<ServiceLease>,
                                   owner_ep_opt: Option<ServiceEndpoint>,
                                   cur_ses_str: String,
                                   acc_snap: OcAcc,
                                   state_arc: Arc<tokio::sync::Mutex<ServerState>>,
                                   job_id_str: String,
                                   exe_str: String,
                                   service_mode_str: &'static str,
                                   profile_val: Profile| async move {
                let mut lease_local = lease_opt;
                let note = if fast {
                    if let Some(ref l) = lease_local {
                        l.abandon();
                    }
                    if !cur_ses_str.is_empty() {
                        if let Some(ref ep) = lease_local
                            .as_ref()
                            .and_then(|l| l.svc.clone())
                            .or_else(|| owner_ep_opt.clone())
                        {
                            let _ = Profile::interrupt(ep, &cur_ses_str).await;
                        }
                    }
                    clear_job_messages(
                        &state_arc,
                        &job_id_str,
                        lease_local
                            .as_ref()
                            .and_then(|l| l.svc.as_ref())
                            .or(owner_ep_opt.as_ref()),
                    )
                    .await;
                    resume_note(false, &cur_ses_str, None, None)
                } else if cur_ses_str.is_empty() {
                    if let Some(ref l) = lease_local {
                        if l.svc.is_some() {
                            l.abandon();
                        }
                    }
                    resume_note(false, "", None, None)
                } else {
                    let mode = match lease_local.as_ref().and_then(|l| l.svc.clone()) {
                        Some(ep) => OcMode::Endpoint(ep),
                        None => OcMode::from_service_mode(Some(service_mode_str)),
                    };
                    let (interrupted, busy) =
                        stop_session(&exe_str, &cur_ses_str, &mode, &profile_val).await;
                    clear_job_messages(
                        &state_arc,
                        &job_id_str,
                        lease_local
                            .as_ref()
                            .and_then(|l| l.svc.as_ref())
                            .or(owner_ep_opt.as_ref()),
                    )
                    .await;
                    resume_note(false, &cur_ses_str, interrupted, busy)
                };
                let reply = {
                    let mut st = state_arc.lock().await;
                    let mut js = st
                        .jobs
                        .get(&job_id_str)
                        .map(|j| j.state.clone())
                        .unwrap_or_default();
                    let s = build_summary(&mut js, &acc_snap, status, &reason, &note);
                    if let Some(j) = st.jobs.get_mut(&job_id_str) {
                        j.state = js;
                    }
                    s
                };
                release_lease(&mut lease_local);
                let mut st = state_arc.lock().await;
                finish_job(&mut st, &job_id_str, status, reply, false);
            };

            // Compute the active idle deadline so idle timeout remains enforced through every
            // reconnect phase (matching Node where the idle timer stays armed during reconnect).
            let (idle_deadline, idle_limit_ms, idle_flight_snap) = {
                let now = now_ms();
                let last_ev = {
                    let st = state.lock().await;
                    st.jobs
                        .get(&job_id)
                        .and_then(|j| j.state.last_event)
                        .unwrap_or(now)
                };
                let flight = acc.flight_now(probe_flight.as_ref());
                let quiet_ms = now.saturating_sub(last_ev);
                let (limit_ms, _) = idle_verdict(quiet_ms, idle_ms, tool_idle_ms, flight.is_some());
                let rem_ms = limit_ms.saturating_sub(quiet_ms);
                (
                    tokio::time::Instant::now() + Duration::from_millis(rem_ms),
                    limit_ms,
                    flight,
                )
            };

            let check_abort_now =
                |cancel_rx: &mut mpsc::UnboundedReceiver<JobCancel>,
                 state: &Arc<tokio::sync::Mutex<ServerState>>| {
                    let job_id = job_id.clone();
                    let state = state.clone();
                    let rx_res = cancel_rx.try_recv().ok();
                    let idle_flight = idle_flight_snap.clone();
                    async move {
                        if let Some(kind) = rx_res {
                            let (reason, fast) = match kind {
                                JobCancel::User => ("stopped by `cancel`".to_string(), false),
                                JobCancel::Shutdown => {
                                    ("its Claude session closed".to_string(), true)
                                }
                            };
                            return Some(("cancelled", reason, fast));
                        }
                        if tokio::time::Instant::now() >= wall_deadline {
                            return Some((
                                "timeout",
                                format!("wall-clock limit {}s", timeout_ms as f64 / 1000.0),
                                false,
                            ));
                        }
                        if tokio::time::Instant::now() >= idle_deadline {
                            return Some((
                                "timeout",
                                idle_reason(idle_limit_ms, idle_flight.as_ref(), now_ms()),
                                false,
                            ));
                        }
                        let peer_cancelled = {
                            let st = state.lock().await;
                            st.jobs
                                .get(&job_id)
                                .is_none_or(|j| !j.state.is_pending() || j.cancelled)
                                || st.store.cancel_asked(&job_id)
                        };
                        if peer_cancelled {
                            return Some(("cancelled", "stopped by `cancel`".to_string(), false));
                        }
                        None
                    }
                };

            // Backoff wait: keep cancellation (local + peer), idle deadline and wall-clock deadline observable.
            let backoff_end = tokio::time::Instant::now() + Duration::from_millis(resume_wait_ms);
            let mut backoff_abort: Option<(&'static str, String, bool)> = None;
            loop {
                tokio::select! {
                    biased;
                    Some(kind) = cancel_rx.recv() => {
                        let (reason, fast) = match kind {
                            JobCancel::User => ("stopped by `cancel`".to_string(), false),
                            JobCancel::Shutdown => ("its Claude session closed".to_string(), true),
                        };
                        backoff_abort = Some(("cancelled", reason, fast));
                        break;
                    }
                    _ = tokio::time::sleep_until(wall_deadline) => {
                        backoff_abort = Some((
                            "timeout",
                            format!("wall-clock limit {}s", timeout_ms as f64 / 1000.0),
                            false,
                        ));
                        break;
                    }
                    _ = tokio::time::sleep_until(idle_deadline) => {
                        backoff_abort = Some((
                            "timeout",
                            idle_reason(idle_limit_ms, idle_flight_snap.as_ref(), now_ms()),
                            false,
                        ));
                        break;
                    }
                    _ = tokio::time::sleep_until(backoff_end) => {
                        break;
                    }
                    _ = tick.tick() => {
                        let peer_cancelled = {
                            let st = state.lock().await;
                            st.jobs.get(&job_id).is_some_and(|j| j.cancelled)
                                || st.store.cancel_asked(&job_id)
                        };
                        if peer_cancelled {
                            backoff_abort = Some(("cancelled", "stopped by `cancel`".to_string(), false));
                            break;
                        }
                    }
                }
            }
            if let Some((st_kind, reason, fast)) = backoff_abort {
                drop(log_file);
                reconnect_abort(
                    st_kind,
                    reason,
                    fast,
                    lease.take(),
                    owner_ep.take(),
                    cur_ses,
                    acc,
                    state,
                    job_id,
                    exe,
                    service_mode,
                    profile,
                )
                .await;
                return;
            }

            // Reconnect steps: race every async step against cancel_rx, peer cancel and wall_deadline.
            let reconn_cancelled = Arc::new(AtomicBool::new(false));
            let mut reconn_abort: Option<(&'static str, String, bool)> = None;
            let mut reconn_err: Option<String> = None;

            // Step 1: Acquire replacement lease if using worker service.
            if lease.as_ref().and_then(|l| l.svc.as_ref()).is_some() {
                let flag = reconn_cancelled.clone();
                let acq_fut = profile.acquire(AcquireOptions {
                    continuing: true,
                    cancelled: Some(Box::new(move || {
                        let now_i = tokio::time::Instant::now();
                        flag.load(Ordering::SeqCst)
                            || now_i >= wall_deadline
                            || now_i >= idle_deadline
                    })),
                    ..Default::default()
                });
                tokio::pin!(acq_fut);
                let acq_res = loop {
                    tokio::select! {
                        biased;
                        Some(kind) = cancel_rx.recv() => {
                            reconn_cancelled.store(true, Ordering::SeqCst);
                            let (reason, fast) = match kind {
                                JobCancel::User => ("stopped by `cancel`".to_string(), false),
                                JobCancel::Shutdown => ("its Claude session closed".to_string(), true),
                            };
                            reconn_abort = Some(("cancelled", reason, fast));
                            break None;
                        }
                        _ = tokio::time::sleep_until(wall_deadline) => {
                            reconn_cancelled.store(true, Ordering::SeqCst);
                            reconn_abort = Some((
                                "timeout",
                                format!("wall-clock limit {}s", timeout_ms as f64 / 1000.0),
                                false,
                            ));
                            break None;
                        }
                        _ = tokio::time::sleep_until(idle_deadline) => {
                            reconn_cancelled.store(true, Ordering::SeqCst);
                            reconn_abort = Some((
                                "timeout",
                                idle_reason(idle_limit_ms, idle_flight_snap.as_ref(), now_ms()),
                                false,
                            ));
                            break None;
                        }
                        res = &mut acq_fut => break Some(res),
                        _ = tick.tick() => {
                            let peer_cancelled = {
                                let st = state.lock().await;
                                st.jobs.get(&job_id).is_some_and(|j| j.cancelled)
                                    || st.store.cancel_asked(&job_id)
                            };
                            if peer_cancelled {
                                reconn_cancelled.store(true, Ordering::SeqCst);
                                reconn_abort = Some(("cancelled", "stopped by `cancel`".to_string(), false));
                                break None;
                            }
                        }
                    }
                };
                if let Some(res) = acq_res {
                    match res {
                        Ok(repl) => {
                            if repl.svc.is_none() {
                                repl.release();
                                reconn_err = Some(
                                    "No worker session service to verify the earlier run.".into(),
                                );
                            } else if prepared_hash.as_deref().is_none_or(|hash| {
                                profile
                                    .read_manifest()
                                    .ok()
                                    .flatten()
                                    .is_none_or(|m| m.hash != hash)
                            }) {
                                repl.release();
                                reconn_err = Some("Worker configuration changed. Start a new job to validate the new model and permissions.".into());
                            } else if let Some(ab) = check_abort_now(&mut cancel_rx, &state).await {
                                repl.release();
                                reconn_abort = Some(ab);
                            } else {
                                if let Some(old) = lease.take() {
                                    old.release();
                                }
                                if let Err(e) = repl.track(&cur_ses) {
                                    repl.release();
                                    reconn_err = Some(format!(
                                        "Failed to update replacement lease: {}",
                                        e.message
                                    ));
                                } else {
                                    lease = Some(repl);
                                }
                            }
                        }
                        Err(e) => {
                            reconn_err = Some(e.message);
                        }
                    }
                }
            }

            if let Some((st_kind, reason, fast)) = reconn_abort {
                drop(log_file);
                reconnect_abort(
                    st_kind,
                    reason,
                    fast,
                    lease.take(),
                    owner_ep.take(),
                    cur_ses,
                    acc,
                    state,
                    job_id,
                    exe,
                    service_mode,
                    profile,
                )
                .await;
                return;
            }

            // Step 2: Confirm previous session is idle (stopping it if still busy).
            if reconn_err.is_none() {
                let target_mode = match lease.as_ref().and_then(|l| l.svc.clone()) {
                    Some(ep) => OcMode::Endpoint(ep),
                    None => OcMode::from_service_mode(Some(service_mode)),
                };
                let check_idle_fut = async {
                    let busy = session_busy(&exe, &cur_ses, &target_mode, &profile).await;
                    if busy.is_none()
                        || (busy == Some(true)
                            && stop_session(&exe, &cur_ses, &target_mode, &profile).await.1
                                != Some(false))
                    {
                        Err("Previous run could not be confirmed idle.".to_string())
                    } else {
                        Ok(())
                    }
                };
                tokio::pin!(check_idle_fut);
                loop {
                    tokio::select! {
                        biased;
                        Some(kind) = cancel_rx.recv() => {
                            let (reason, fast) = match kind {
                                JobCancel::User => ("stopped by `cancel`".to_string(), false),
                                JobCancel::Shutdown => ("its Claude session closed".to_string(), true),
                            };
                            reconn_abort = Some(("cancelled", reason, fast));
                            break;
                        }
                        _ = tokio::time::sleep_until(wall_deadline) => {
                            reconn_abort = Some((
                                "timeout",
                                format!("wall-clock limit {}s", timeout_ms as f64 / 1000.0),
                                false,
                            ));
                            break;
                        }
                        _ = tokio::time::sleep_until(idle_deadline) => {
                            reconn_abort = Some((
                                "timeout",
                                idle_reason(idle_limit_ms, idle_flight_snap.as_ref(), now_ms()),
                                false,
                            ));
                            break;
                        }
                        res = &mut check_idle_fut => {
                            if let Err(e) = res {
                                reconn_err = Some(e);
                            }
                            break;
                        }
                        _ = tick.tick() => {
                            let peer_cancelled = {
                                let st = state.lock().await;
                                st.jobs.get(&job_id).is_some_and(|j| j.cancelled)
                                    || st.store.cancel_asked(&job_id)
                            };
                            if peer_cancelled {
                                reconn_abort = Some(("cancelled", "stopped by `cancel`".to_string(), false));
                                break;
                            }
                        }
                    }
                }
            }

            if reconn_abort.is_none() {
                reconn_abort = check_abort_now(&mut cancel_rx, &state).await;
            }
            if let Some((st_kind, reason, fast)) = reconn_abort {
                drop(log_file);
                reconnect_abort(
                    st_kind,
                    reason,
                    fast,
                    lease.take(),
                    owner_ep.take(),
                    cur_ses,
                    acc,
                    state,
                    job_id,
                    exe,
                    service_mode,
                    profile,
                )
                .await;
                return;
            }

            // Step 3: Clear pending messages before reconnecting.
            if reconn_err.is_none() {
                if lease.is_none() {
                    owner_ep = owner_endpoint();
                }
                let ep_for_clear = lease
                    .as_ref()
                    .and_then(|l| l.svc.clone())
                    .or_else(|| owner_ep.clone());
                let clear_fut = clear_job_messages(&state, &job_id, ep_for_clear.as_ref());
                tokio::pin!(clear_fut);
                loop {
                    tokio::select! {
                        biased;
                        Some(kind) = cancel_rx.recv() => {
                            let (reason, fast) = match kind {
                                JobCancel::User => ("stopped by `cancel`".to_string(), false),
                                JobCancel::Shutdown => ("its Claude session closed".to_string(), true),
                            };
                            reconn_abort = Some(("cancelled", reason, fast));
                            break;
                        }
                        _ = tokio::time::sleep_until(wall_deadline) => {
                            reconn_abort = Some((
                                "timeout",
                                format!("wall-clock limit {}s", timeout_ms as f64 / 1000.0),
                                false,
                            ));
                            break;
                        }
                        _ = tokio::time::sleep_until(idle_deadline) => {
                            reconn_abort = Some((
                                "timeout",
                                idle_reason(idle_limit_ms, idle_flight_snap.as_ref(), now_ms()),
                                false,
                            ));
                            break;
                        }
                        cleared = &mut clear_fut => {
                            if !cleared {
                                reconn_err = Some(
                                    "Could not clear this run's pending messages before reconnecting."
                                        .into(),
                                );
                            }
                            break;
                        }
                        _ = tick.tick() => {
                            let peer_cancelled = {
                                let st = state.lock().await;
                                st.jobs.get(&job_id).is_some_and(|j| j.cancelled)
                                    || st.store.cancel_asked(&job_id)
                            };
                            if peer_cancelled {
                                reconn_abort = Some(("cancelled", "stopped by `cancel`".to_string(), false));
                                break;
                            }
                        }
                    }
                }
            }

            // Final cancel / deadline check before spawning replacement child or sending RESUME_PROMPT.
            if reconn_abort.is_none() {
                reconn_abort = check_abort_now(&mut cancel_rx, &state).await;
            }
            if let Some((st_kind, reason, fast)) = reconn_abort {
                drop(log_file);
                reconnect_abort(
                    st_kind,
                    reason,
                    fast,
                    lease.take(),
                    owner_ep.take(),
                    cur_ses,
                    acc,
                    state,
                    job_id,
                    exe,
                    service_mode,
                    profile,
                )
                .await;
                return;
            }

            let reconnect_res: Result<Child, String> = match reconn_err {
                Some(e) => Err(e),
                None => {
                    let re_args = build_oc_args(Some(&cur_ses), &[], lease.as_ref());
                    spawn_opencode_child(&exe, &re_args, &cwd, lease.as_ref(), &profile, &job_id)
                }
            };

            match reconnect_res {
                Ok(new_child) => {
                    // Bind before the next await. The handoff cancellation check below
                    // can then use the same confirmed-exit path as the first attempt.
                    child = new_child;
                    child_pid = child.id().unwrap_or(0);
                    let new_birth = process_birth(child_pid).ok().flatten();
                    if let Some(ref l) = lease {
                        if let Err(e) = l.bind_client(child_pid) {
                            if let Some(ref b) = new_birth {
                                workers_core::identity::kill_verified_tree(child_pid, b);
                            }
                            let _ = child.start_kill();
                            let mut ec = None;
                            confirm_child_exit_or_abandon(
                                &mut child,
                                &mut ec,
                                &lease,
                                Duration::from_secs(2),
                            )
                            .await;
                            acc.errors.push(format!(
                                "Failed to bind reconnected worker client to lease: {}",
                                e.message
                            ));
                            let note = resume_note(false, &cur_ses, None, None);
                            let reply = {
                                let st = state.lock().await;
                                let mut js = st
                                    .jobs
                                    .get(&job_id)
                                    .map(|j| j.state.clone())
                                    .unwrap_or_default();
                                build_summary(
                                    &mut js,
                                    &acc,
                                    "failed",
                                    "could not bind reconnected opencode client to its service lease",
                                    &note,
                                )
                            };
                            drop(log_file);
                            release_lease(&mut lease);
                            let mut st = state.lock().await;
                            finish_job(&mut st, &job_id, "failed", reply, false);
                            return;
                        }
                    }
                    {
                        let mut st = state.lock().await;
                        if let Some(j) = st.jobs.get_mut(&job_id) {
                            j.state.child_pid = Some(child_pid);
                            j.state.child_birth = new_birth.clone();
                            j.state.last_event = Some(now_ms());
                            let snap = j.state.clone();
                            st.store.save_state(&snap);
                        }
                    }
                    // Final handoff guard right before submitting RESUME_PROMPT to stdin.
                    if let Some((st_kind, reason, fast)) =
                        check_abort_now(&mut cancel_rx, &state).await
                    {
                        if let Some(ref b) = new_birth {
                            workers_core::identity::kill_verified_tree(child_pid, b);
                        }
                        let _ = child.start_kill();
                        let mut ec = None;
                        confirm_child_exit_or_abandon(
                            &mut child,
                            &mut ec,
                            &lease,
                            Duration::from_secs(2),
                        )
                        .await;
                        drop(log_file);
                        reconnect_abort(
                            st_kind,
                            reason,
                            fast,
                            lease.take(),
                            owner_ep.take(),
                            cur_ses,
                            acc,
                            state,
                            job_id,
                            exe,
                            service_mode,
                            profile,
                        )
                        .await;
                        return;
                    }
                    // Each attempt owns a separate receiver. Late sends to the
                    // completed attempt must not be delivered after reconnect.
                    let (tx, rx) = mpsc::unbounded_channel();
                    if let Some(j) = state.lock().await.jobs.get_mut(&job_id) {
                        j.steer_tx = Some(tx);
                    }
                    steer_rx = rx;
                    next_prompt = stdin_for(RESUME_PROMPT);
                    continue 'attempt;
                }
                Err(err) => {
                    acc.errors.push(format!("spawn failed: {err}"));
                    let note = resume_note(false, &cur_ses, None, None);
                    let reply = {
                        let mut st = state.lock().await;
                        let mut js = st
                            .jobs
                            .get(&job_id)
                            .map(|j| j.state.clone())
                            .unwrap_or_default();
                        let s = build_summary(
                            &mut js,
                            &acc,
                            "failed",
                            "could not start opencode again after its service dropped the connection",
                            &note,
                        );
                        if let Some(j) = st.jobs.get_mut(&job_id) {
                            j.state = js;
                        }
                        s
                    };
                    release_lease(&mut lease);
                    let mut st = state.lock().await;
                    finish_job(&mut st, &job_id, "failed", reply, false);
                    return;
                }
            }
        }

        if !ok {
            let reason = if acc.has_protocol_errors() {
                "OpenCode stream protocol error".to_string()
            } else if code == 0 {
                if !text.is_empty() {
                    "the agent reported errors".to_string()
                } else {
                    "empty reply".to_string()
                }
            } else {
                format!("opencode exited {code}")
            };
            let note = if cur_ses.is_empty() {
                resume_note(false, "", None, None)
            } else {
                let mode = match lease.as_ref().and_then(|l| l.svc.clone()) {
                    Some(ep) => OcMode::Endpoint(ep),
                    None => OcMode::from_service_mode(Some(service_mode)),
                };
                let (interrupted, busy) = stop_session(&exe, &cur_ses, &mode, &profile).await;
                clear_job_messages(
                    &state,
                    &job_id,
                    lease
                        .as_ref()
                        .and_then(|l| l.svc.as_ref())
                        .or(owner_ep.as_ref()),
                )
                .await;
                resume_note(false, &cur_ses, interrupted, busy)
            };
            let reply = {
                let mut st = state.lock().await;
                let mut js = st
                    .jobs
                    .get(&job_id)
                    .map(|j| j.state.clone())
                    .unwrap_or_default();
                js.in_flight = None;
                let s = build_summary(&mut js, &acc, "failed", &reason, &note);
                if let Some(j) = st.jobs.get_mut(&job_id) {
                    j.state = js;
                }
                s
            };
            release_lease(&mut lease);
            let mut st = state.lock().await;
            finish_job(&mut st, &job_id, "failed", reply, false);
            return;
        }

        // Success!
        clear_job_messages(
            &state,
            &job_id,
            lease
                .as_ref()
                .and_then(|l| l.svc.as_ref())
                .or(owner_ep.as_ref()),
        )
        .await;

        let final_reply = {
            let mut st = state.lock().await;
            let now = now_ms();
            let mut js = st
                .jobs
                .get(&job_id)
                .map(|j| j.state.clone())
                .unwrap_or_default();
            js.in_flight = None;
            let total_ms = now.saturating_sub(js.running.unwrap_or(js.started));
            let peak = acc
                .peak_idle
                .max(now.saturating_sub(js.last_event.unwrap_or(js.started)));
            js.extra.insert("tools".into(), json!(acc.tools));
            js.extra.insert("peakIdleMs".into(), json!(peak));
            let stats_str = stats_line(
                acc.tools as usize,
                total_ms as i64,
                peak as i64,
                &js.last_tool,
            );

            let mut footer = String::from("\n\n---\n");
            if !js.session.is_empty() {
                footer.push_str(&format!(
                    "session: {} (pass as `session` to continue this conversation) · cost ${:.4} · reasoning {} tok\n",
                    js.session, acc.cost, acc.reasoning
                ));
            }
            footer.push_str(&format!("stats: {stats_str}"));
            if resumed_count > 0 {
                if let Some(ref n) = js.note {
                    footer.push_str(&format!("\nnote: {n}"));
                }
            }
            let prev_cfg = js
                .extra
                .get("previousConfig")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Some(ref pn) = js.profile_note {
                if !pn.is_empty() && !prev_cfg {
                    footer.push_str(&format!("\nworker service: {pn}"));
                }
            }
            let capped = cap(&text, max_reply.saturating_sub(footer.len()), &js.log);
            if let Some(j) = st.jobs.get_mut(&job_id) {
                j.state = js;
            }
            format!("{capped}{footer}")
        };

        release_lease(&mut lease);
        let mut st = state.lock().await;
        finish_job(&mut st, &job_id, "done", final_reply, true);
        return;
    }
}

/// Confirms child process exit within `wait_timeout`. If exit cannot be confirmed while
/// holding a standalone (private) lease, abandons the lease so the child's PID and birth stamp
/// remain on disk protecting `jobs.db` instead of deleting the lease.
async fn confirm_child_exit_or_abandon(
    child: &mut Child,
    exit_code: &mut Option<i32>,
    lease: &Option<ServiceLease>,
    wait_timeout: Duration,
) {
    if exit_code.is_none() {
        if let Ok(Some(st)) = child.try_wait() {
            *exit_code = Some(st.code().unwrap_or(1));
        } else if let Ok(Ok(st)) = tokio::time::timeout(wait_timeout, child.wait()).await {
            *exit_code = Some(st.code().unwrap_or(1));
        } else if let Ok(Some(st)) = child.try_wait() {
            *exit_code = Some(st.code().unwrap_or(1));
        }
    }
    if exit_code.is_none() {
        if let Some(ref l) = lease {
            if l.svc.is_none() {
                l.abandon();
            }
        }
    }
}

async fn apply_delivered_opencode_messages(
    state: &Arc<Mutex<ServerState>>,
    job_id: &str,
    delivered_ids: &[String],
) {
    if delivered_ids.is_empty() {
        return;
    }
    let mut st = state.lock().await;
    if let Some(j) = st.jobs.get_mut(job_id) {
        if let Some(ref mut ms) = j.state.messages {
            for m in ms.iter_mut() {
                if delivered_ids.contains(&m.id) {
                    m.delivered = true;
                    m.unconfirmed = None;
                }
            }
        }
        let snap = j.state.clone();
        st.store.save_state(&snap);
    }
}

/// Close the attempt before draining it. Polls only read the transcript and
/// can be cancelled. Admissions share a deadline covering the six-second POST.
async fn settle_steering_admissions(
    admission_handles: &mut Vec<tokio::task::JoinHandle<()>>,
    msg_poll_handle: &mut Option<tokio::task::JoinHandle<()>>,
    msg_poll_rx: &mut mpsc::Receiver<Vec<String>>,
    msg_poll_busy: &mut bool,
    steer_rx: &mut mpsc::UnboundedReceiver<SteerRequest>,
    state: &Arc<Mutex<ServerState>>,
    job_id: &str,
) {
    steer_rx.close();
    if let Some(handle) = msg_poll_handle.take() {
        handle.abort();
        let _ = handle.await;
    }
    while let Ok(req) = steer_rx.try_recv() {
        let _ = req.reply.send(Err(
            "OpenCode has no running session for this job yet or the run just ended.".into(),
        ));
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    for mut handle in admission_handles.drain(..) {
        if tokio::time::timeout_at(deadline, &mut handle)
            .await
            .is_err()
        {
            handle.abort();
            let _ = handle.await;
            eprintln!(
                "OpenCode steering admission timed out at job end. Checking recorded messages."
            );
        }
    }
    *msg_poll_busy = false;
    while let Ok(delivered_ids) = msg_poll_rx.try_recv() {
        apply_delivered_opencode_messages(state, job_id, &delivered_ids).await;
    }
}

async fn clear_job_messages(
    state: &Arc<Mutex<ServerState>>,
    job_id: &str,
    svc: Option<&ServiceEndpoint>,
) -> bool {
    let mut js = {
        let st = state.lock().await;
        let Some(j) = st.jobs.get(job_id) else {
            return true;
        };
        if !has_opencode_pending(&j.state) {
            return true;
        }
        j.state.clone()
    };
    let cleared = withdraw_opencode_messages(state, &mut js, svc).await;
    let mut st = state.lock().await;
    if let Some(j) = st.jobs.get_mut(job_id) {
        j.state.messages = js.messages;
        if !cleared {
            j.state.note = Some(
                "OpenCode could not verify removal of pending messages; the bridge will retry cleanup before resuming the session.".into(),
            );
        }
        let snap = j.state.clone();
        st.store.save_state(&snap);
    }
    cleared
}

async fn handle_opencode_steer(
    state: &Arc<Mutex<ServerState>>,
    job_id: &str,
    req_id: &str,
    text: &str,
    ready: bool,
    svc: Option<&ServiceEndpoint>,
    ended: &AtomicBool,
) -> Result<String, String> {
    if !ready || ended.load(Ordering::SeqCst) {
        return Err(
            "OpenCode has no running session for this job yet or the run just ended.".into(),
        );
    }
    let Some(ep) = svc else {
        return Err("The job's OpenCode service identity is unavailable.".into());
    };
    let session = {
        let st = state.lock().await;
        st.jobs
            .get(job_id)
            .filter(|j| j.state.is_pending() && !j.cancelled)
            .map(|j| j.state.session.clone())
            .unwrap_or_default()
    };
    if session.is_empty() || ended.load(Ordering::SeqCst) {
        return Err(
            "OpenCode has no running session for this job yet or the run just ended.".into(),
        );
    }
    let active_resp = service_api(
        ep,
        "/api/session/active",
        "GET",
        None,
        Duration::from_secs(4),
    )
    .await?;
    if ended.load(Ordering::SeqCst) {
        return Err(
            "OpenCode has no running session for this job yet or the run just ended.".into(),
        );
    }
    let data = active_resp.get("data");
    let is_active = match data {
        Some(Value::Array(arr)) => arr.iter().any(|e| {
            e.as_str()
                .or_else(|| e.get("sessionID").and_then(Value::as_str))
                .or_else(|| e.get("id").and_then(Value::as_str))
                == Some(session.as_str())
        }),
        Some(Value::Object(map)) => map.contains_key(&session),
        _ => false,
    };
    if !is_active {
        return Err("The job's OpenCode session is no longer active.".into());
    }

    let message_id = format!("msg_{req_id}");
    {
        let mut st = state.lock().await;
        if ended.load(Ordering::SeqCst)
            || st
                .jobs
                .get(job_id)
                .is_none_or(|j| !j.state.is_pending() || j.cancelled)
        {
            return Err(
                "OpenCode has no running session for this job yet or the run just ended.".into(),
            );
        }
        let snap_opt = if let Some(j) = st.jobs.get_mut(job_id) {
            j.state
                .messages
                .get_or_insert_with(Vec::new)
                .push(JobMessage {
                    id: message_id.clone(),
                    delivered: false,
                    withdrawn: None,
                    // Persist uncertainty before POST, including task cancellation.
                    unconfirmed: Some(true),
                });
            Some(j.state.clone())
        } else {
            None
        };
        let saved = match snap_opt {
            Some(snap) => {
                if !st.store.save_state(&snap) {
                    if let Some(j) = st.jobs.get_mut(job_id) {
                        if let Some(ref mut ms) = j.state.messages {
                            ms.pop();
                        }
                    }
                    false
                } else {
                    true
                }
            }
            None => false,
        };
        if !saved {
            return Err("Could not record the OpenCode message for cleanup.".into());
        }
    }

    if ended.load(Ordering::SeqCst) {
        let mut st = state.lock().await;
        if let Some(j) = st.jobs.get_mut(job_id) {
            if let Some(ref mut ms) = j.state.messages {
                ms.retain(|m| m.id != message_id);
            }
            let snap = j.state.clone();
            st.store.save_state(&snap);
        }
        return Err(
            "OpenCode has no running session for this job yet or the run just ended.".into(),
        );
    }

    let resp = service_api(
        ep,
        &format!("/api/session/{}/prompt", percent_encode(&session)),
        "POST",
        Some(&json!({
            "id": message_id,
            "text": text,
            "delivery": "steer",
            "resume": false,
        })),
        Duration::from_secs(6),
    )
    .await?;
    let admitted_id = resp
        .get("data")
        .and_then(|d| d.get("id"))
        .and_then(Value::as_str);
    if admitted_id != Some(message_id.as_str()) {
        return Err("OpenCode did not confirm admission of the message.".into());
    }
    let mut st = state.lock().await;
    if let Some(job) = st.jobs.get_mut(job_id) {
        if let Some(m) = job
            .state
            .messages
            .iter_mut()
            .flatten()
            .find(|m| m.id == message_id)
        {
            m.unconfirmed = None;
        }
        let snap = job.state.clone();
        st.store.save_state(&snap);
    }
    Ok("admitted".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guarded_agent_matches_shared_fixtures() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("test")
            .join("agent-permission-fixtures.json");
        let raw = fs::read_to_string(&path).expect("read agent-permission-fixtures.json");
        let v: Value = serde_json::from_str(&raw).unwrap();
        for case in v.as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let expected = case["guarded"].as_bool().unwrap();
            assert_eq!(
                guarded_agent(&case["agent"]),
                expected,
                "fixture {name} mismatch"
            );
        }
    }

    #[test]
    fn background_update_tracks_both_runtimes_and_keeps_start_time() {
        let oc = json!({
            "type": "background_wait",
            "jobs": [{ "id": "sh_1", "kind": "shell", "title": "cargo test" }]
        });
        let first = background_update(&oc, None, 1000).unwrap().unwrap();
        assert_eq!(first.label, "background shell \"cargo test\"");
        assert_eq!(first.since, 1000);
        assert_eq!(first.count, 1);

        let oc2 = json!({
            "type": "background_wait",
            "jobs": [
                { "id": "sh_1", "kind": "shell", "title": "cargo test" },
                { "id": "sh_2", "kind": "shell", "title": "npm test" }
            ]
        });
        let second = background_update(&oc2, Some(&first), 5000)
            .unwrap()
            .unwrap();
        assert_eq!(second.since, 1000);
        assert!(second.label.ends_with(" and 1 more"));

        let empty = json!({ "type": "background_wait", "jobs": [] });
        assert!(background_update(&empty, Some(&second), 6000)
            .unwrap()
            .is_none());

        let claude = json!({
            "type": "system",
            "subtype": "background_tasks_changed",
            "tasks": [{ "task_id": "t1", "task_type": "local_bash", "description": "cargo build" }]
        });
        let c = background_update(&claude, None, 2000).unwrap().unwrap();
        assert_eq!(c.label, "background shell \"cargo build\"");
        assert_eq!(c.since, 2000);
    }

    #[test]
    fn find_running_tool_extracts_active_tool_from_messages() {
        let data = json!([
            {
                "type": "assistant",
                "content": [
                    { "type": "text", "text": "building" },
                    {
                        "type": "tool",
                        "name": "shell",
                        "state": { "status": "running", "input": { "command": "cargo test" } },
                        "time": { "created": 1_700_000_000_000u64 }
                    }
                ]
            }
        ]);
        let found = find_running_tool(&data, 1_700_000_005_000).unwrap();
        assert_eq!(found.label, "shell \"cargo test\"");
        assert_eq!(found.since, 1_700_000_000_000);

        let done = json!([{
            "type": "assistant",
            "content": [{ "type": "tool", "name": "shell", "state": { "status": "completed" } }]
        }]);
        assert!(find_running_tool(&done, 1_700_000_005_000).is_none());
    }

    #[test]
    fn service_dropped_matches_transport_errors() {
        assert!(service_dropped(&["Transport: ECONNRESET".into()]));
        assert!(service_dropped(
            &["connect ECONNREFUSED 127.0.0.1:9".into()]
        ));
        assert!(service_dropped(&[
            "The socket connection was closed unexpectedly".into()
        ]));
        assert!(service_dropped(&["Background service exited".into()]));
        assert!(!service_dropped(&["model not found".into()]));
    }

    #[test]
    fn unicode_model_id_does_not_panic_is_free_model() {
        // "éabcd" is 6 UTF-8 bytes; byte index len()-5 == 1 splits 'é' and previously panicked.
        assert!(!crate::catalog::is_free_model(&json!({
            "providerID": "opencode",
            "id": "éabcd",
            "cost": [{ "input": 1.0, "output": 1.0 }]
        })));
        assert!(crate::catalog::is_free_model(&json!({
            "providerID": "opencode",
            "id": "é-FREE",
            "cost": [{ "input": 1.0, "output": 1.0 }]
        })));
    }

    #[tokio::test]
    async fn read_capped_line_caps_oversized_lines_and_advances_to_next() {
        let input = format!("{}\nsecond\n", "A".repeat(128));
        let mut reader = BufReader::new(input.as_bytes());
        let mut buf = Vec::new();

        let (n1, trunc1) = read_capped_line(&mut reader, &mut buf, 16).await.unwrap();
        assert_eq!(n1, 129);
        assert!(trunc1, "oversized line must report truncated=true");
        assert_eq!(buf.len(), 16);
        assert_eq!(&buf, b"AAAAAAAAAAAAAAAA");

        let (n2, trunc2) = read_capped_line(&mut reader, &mut buf, 16).await.unwrap();
        assert_eq!(n2, 7);
        assert!(!trunc2, "normal line must report truncated=false");
        assert_eq!(&buf, b"second\n");

        let (n3, trunc3) = read_capped_line(&mut reader, &mut buf, 16).await.unwrap();
        assert_eq!(n3, 0);
        assert!(!trunc3);
    }

    #[test]
    fn oc_acc_reset_clears_text_accounting_and_preserves_protocol_errors() {
        let mut acc = OcAcc::with_text_cap(100);
        acc.push_text("A".repeat(45));
        acc.push_text("B".repeat(45));
        acc.push_text("C".repeat(45));
        let before = acc.joined_text();
        assert!(before.contains("omitted due to stream text cap"));
        acc.push_error("transport: ECONNRESET".into());
        acc.push_protocol_error("oversized line".into());

        acc.reset_for_reconnect();
        assert!(acc.errors.is_empty());
        assert_eq!(acc.head_bytes, 0);
        assert_eq!(acc.tail_bytes, 0);
        assert_eq!(acc.omitted_text_chunks, 0);
        assert!(acc.has_protocol_errors());

        acc.push_text("PRELIM".into());
        acc.push_text("IMPORTANT".into());
        acc.push_text("DONE".into());
        assert_eq!(acc.joined_text(), "PRELIM\n\nIMPORTANT\n\nDONE");
    }

    #[test]
    fn oc_acc_push_text_marks_omitted_middle_events_without_silent_loss() {
        let mut acc = OcAcc::with_text_cap(60);
        acc.push_text("HEAD_12345".into());
        for i in 0..20 {
            acc.push_text(format!("MID_{i:02}_abcdefgh"));
        }
        acc.push_text("TAIL_99999".into());
        let joined = acc.joined_text();
        assert!(joined.starts_with("HEAD_12345"));
        assert!(joined.ends_with("TAIL_99999"));
        assert!(joined.contains("middle events) omitted due to stream text cap"));
    }

    #[test]
    fn looks_like_json_protocol_event_distinguishes_events_from_diagnostics() {
        assert!(looks_like_json_protocol_event(r#"{"type":"error"}"#));
        assert!(looks_like_json_protocol_event(
            r#"{ "type": "text", truncated"#
        ));
        assert!(looks_like_json_protocol_event("{}"));
        assert!(looks_like_json_protocol_event("{"));
        assert!(looks_like_json_protocol_event("{  "));
        assert!(!looks_like_json_protocol_event("INFO: starting up"));
        assert!(!looks_like_json_protocol_event("{debug: not json}"));
    }

    #[tokio::test]
    async fn settle_steering_admissions_awaits_inflight_admission_and_rejects_queued() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let mut cfg = crate::config::Config::from_env();
        cfg.state_dir = state_dir;
        let state = Arc::new(Mutex::new(ServerState::new(cfg)));

        let settled = Arc::new(AtomicBool::new(false));
        let settled_c = settled.clone();
        let mut handles = vec![tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            settled_c.store(true, Ordering::SeqCst);
        })];

        let (msg_tx, mut msg_rx) = mpsc::channel::<Vec<String>>(4);
        let mut msg_poll_handle = Some(tokio::spawn(async move {
            std::future::pending::<()>().await;
            let _ = msg_tx.send(vec![]).await;
        }));
        let mut msg_poll_busy = true;

        let (steer_tx, mut steer_rx) = mpsc::unbounded_channel::<SteerRequest>();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        steer_tx
            .send(SteerRequest {
                id: "req1".into(),
                text: "late".into(),
                reply: reply_tx,
            })
            .unwrap();

        tokio::time::timeout(
            Duration::from_secs(2),
            settle_steering_admissions(
                &mut handles,
                &mut msg_poll_handle,
                &mut msg_rx,
                &mut msg_poll_busy,
                &mut steer_rx,
                &state,
                "job_test_o",
            ),
        )
        .await
        .expect("stuck poll must not block completion");
        assert!(steer_tx.is_closed());

        assert!(
            settled.load(Ordering::SeqCst),
            "in-flight admission must finish before cleanup"
        );
        assert!(handles.is_empty());
        assert!(msg_poll_handle.is_none());
        assert!(!msg_poll_busy);
        let rejected = reply_rx.await.unwrap();
        assert!(
            rejected.is_err(),
            "queued steering request must be rejected"
        );
    }
}
