use crate::{
    catalog::{active_sessions, fetch_catalog, missing_sign_in, stop_session, OcMode},
    config::{
        check_args, is_short_job_id, is_valid_job_id, js_num, resolve_path, runner_from_model,
        use_worker, validate_args, Config, WorkerEntry, MAX_TIMEOUT_MS, MIN_MS, VERSION,
    },
    job::{finish_job, start_job, ActiveJob, JobArgs, JobCancel, SteerRequest},
    service::{AcquireOptions, Profile},
    state::{
        base36, free_memory_bytes, iso_utc, kill_job_tree, list_line, memory_wait, now_ms,
        oc_session, random_uuid, resume_line, resume_note, secs, JobState, QuotaWriter, StateStore,
        NO_NOTICE,
    },
};
use serde_json::{json, Map, Value};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch, Mutex, Notify};
use workers_core::{identity::ancestors, workers::WorkerRuns};

pub const TASKS_EXT: &str = "io.modelcontextprotocol/tasks";
pub const MODERN: &str = "2026-07-28";
pub const PV: &str = "io.modelcontextprotocol/protocolVersion";

pub const SERVER_INSTRUCTIONS: &str = "`run` hands a task to one of the user's workers (listed in its `worker` parameter; nothing else can be run) and returns a job id at once. Wait with `result`, one call that holds every job id: it waits as long as this client allows and returns when a job ends. While it comes back with jobs still running, call it again right away, with no status message in between. Never wait any other way: no sleep, Monitor, ScheduleWakeup, cron, background shell loop or subagent, and do not end the turn while a job you need is running. To change or add to what a running job is doing, send it a follow-up with `message { job, text }` instead of cancelling it; the worker sees it after its current step, and its answer comes back in the job's result.";

pub const TASK_INSTRUCTIONS: &str = "`run` hands a task to one of the user's workers (listed in its `worker` parameter; nothing else can be run). It runs as a background task: the call returns at once and the job's reply is delivered to you when the job ends. Start every job you need, then carry on with other work or end the turn. Do not wait for a job in any way: no `result` loop, sleep, Monitor, ScheduleWakeup or subagent. `result` with `wait_seconds: 0` only looks at what a job is doing. To change or add to what a running job is doing, send it a follow-up with `message { job, text }` instead of cancelling it; the worker sees it after its current step, and its answer comes back in the job's result.";

pub const TASK_WAIT: &str = "Its reply is delivered to you when it ends. Do not look again: carry on with other work, or end the turn if nothing else is left.";

pub fn task_description(d: &str) -> String {
    let marker = " as `jobs`. ";
    let replacement = "Hands a task to a worker (another model working on its own) as a background task: the call returns at once, and the job's reply, with its session id, is delivered to you when the job ends. Do not call `result` to wait for it. ";
    if let Some(idx) = d.find(marker) {
        format!("{replacement}{}", &d[idx + marker.len()..])
    } else {
        d.to_string()
    }
}

fn tool_tail(cfg: &Config) -> String {
    format!(
        "A new session starts with NO context: put everything it needs in `prompt` (paths, goal, constraints, output format). Pass `session` to continue an earlier one instead. Without `allow_edits` the job is read-only (enforced, not just asked): it can read, search and run read-only commands. At most {} jobs run at once on this machine and {} per local model; more queue (`list` shows them). A job stops after `timeout_seconds` (default {}), or `idle_seconds` without output (default {}; {} while a tool call such as a build is in flight, or a background command the worker started is still running). A worker may move a long build to the background and end its turn: the job stays open while that command runs, and its session goes on by itself when the command ends. Give a job whose builds can be silent for longer than that a larger `tool_idle_seconds` and `timeout_seconds`.",
        cfg.max_concurrent,
        cfg.local_concurrent,
        js_num(cfg.timeout_ms as f64 / 1000.0),
        js_num(cfg.idle_ms as f64 / 1000.0),
        js_num(cfg.tool_idle_ms as f64 / 1000.0),
    )
}

/// The `prompt` parameter's text. The markers matter only while routine reports are grouped.
fn prompt_text(cfg: &Config) -> String {
    let markers = if cfg.group_ms > 0 {
        " Tell the worker to start a line of its reply with `Question:`, `Blocked:` or `Blocker:` when it needs an answer or cannot go on: such a report is not held back to be grouped with others."
    } else {
        ""
    };
    format!("Full, self-contained task description.{markers}")
}

fn common_props(cfg: &Config) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert(
        "prompt".into(),
        json!({ "type": "string", "description": prompt_text(cfg) }),
    );
    m.insert(
        "directory".into(),
        json!({ "type": "string", "description": "Working directory for the worker (absolute path). Defaults to this server's cwd." }),
    );
    m.insert(
        "files".into(),
        json!({ "type": "array", "items": { "type": "string" }, "description": "Absolute paths of files to attach to the prompt (a Codex worker sees attached images)." }),
    );
    m.insert(
        "allow_edits".into(),
        json!({ "type": "boolean", "description": "Let the worker modify files and run commands (also approves its permission prompts). Default false: a read-only job." }),
    );
    m.insert(
        "session".into(),
        json!({ "type": "string", "description": "Session id returned by an earlier call (the `session:` line). Continues that conversation with all its context: send only the follow-up (review findings, next step), not the whole spec again." }),
    );
    m.insert(
        "timeout_seconds".into(),
        json!({ "type": "number", "description": format!("Wall-clock limit for this job. Default {}, max {}. Raise it for jobs that run long builds or test suites.", js_num(cfg.timeout_ms as f64 / 1000.0), js_num(MAX_TIMEOUT_MS as f64 / 1000.0)) }),
    );
    m.insert(
        "idle_seconds".into(),
        json!({ "type": "number", "description": format!("Stop the job when it prints nothing for this long while no tool call is in flight and no background command it started is running. Default {}, at most the wall-clock limit.", js_num(cfg.idle_ms as f64 / 1000.0)) }),
    );
    m.insert(
        "label".into(),
        json!({ "type": "string", "description": "A short name for this job, shown in the task list (a few words, e.g. \"card fixes\"). It becomes the tail of the job id: job_k3x_2-card-fixes." }),
    );
    m.insert(
        "tool_idle_seconds".into(),
        json!({ "type": "number", "description": format!("The idle limit while a tool call (a build, a test run) is in flight, or a background command the worker started is still running. Default {}, at least idle_seconds, at most the wall-clock limit.", js_num(cfg.tool_idle_ms as f64 / 1000.0)) }),
    );
    m
}

pub fn build_worker_tool(cfg: &mut Config) -> Value {
    let ws = cfg.worker_set();
    let names: Vec<String> = ws.workers.iter().map(|w| w.name.clone()).collect();
    let def_note = if ws.def.is_empty() {
        String::new()
    } else {
        format!(" (default {})", ws.def)
    };
    let lines = cfg.worker_lines(false, |_| true);
    let mode_note = if ws.claude_mode == "cli"
        && ws
            .workers
            .iter()
            .any(|w| w.runs == workers_core::workers::WorkerRuns::Claude)
    {
        " Claude Code workers use interactive CLI: avoid secrets in command-line prompts. `message` queues short follow-ups (512 bytes, 6 lines); check delivery with `list` or `result`. After completion reuse `session` with the same worker, directory and edit permission."
    } else {
        ""
    };
    let efforts = cfg.worker_efforts();

    let mut common = common_props(cfg);
    let prompt = common.shift_remove("prompt").expect("prompt");

    let mut props = Map::new();
    props.insert("prompt".into(), prompt);
    props.insert(
        "worker".into(),
        json!({
            "type": "string",
            "enum": names,
            "description": format!("Which worker does the job{def_note}. When the user names one, use it.{mode_note}\n{}", lines.join("\n")),
        }),
    );
    for (k, v) in common {
        props.insert(k, v);
    }
    props.insert(
        "effort".into(),
        json!({
            "type": "string",
            "enum": efforts,
            "description": "Reasoning effort, one of the worker's own levels. Omit for the worker's usual one. low: summaries, lookups, mechanical edits. max: hard bugs, a second attempt after a failed fix round.",
        }),
    );

    json!({
        "name": "run",
        "description": format!(
            "Hands a task to a worker (another model working on its own) and returns AT ONCE with a job id. Get the answer, and its session id, with ONE `result` call, which waits until the job ends; to run several, start them all, then pass every id to it as `jobs`. The workers are the ones the user set up, listed under `worker`: nothing else can be run, and each line says whether it uses the Claude plan. {}",
            tool_tail(cfg)
        ),
        "inputSchema": {
            "type": "object",
            "properties": Value::Object(props),
            "required": ["prompt"],
        }
    })
}

pub fn build_open_tool(cfg: &mut Config) -> Value {
    let wtext = cfg.workers_text();
    let mtext = cfg.models_text();
    let atext = cfg.agents_text();
    let efforts = cfg.effort_enum();
    let codex_note = if cfg.codex_exe.is_empty() {
        ""
    } else {
        " codex/<model> (codex/default: the one Codex is set to) runs the Codex CLI, which can also generate images."
    };
    let agy_note = if cfg.agy_exe.is_empty() {
        ""
    } else {
        " antigravity/<model> runs the Antigravity CLI."
    };
    json!({
        "name": "run",
        "description": format!(
            "{wtext}Starts a task on another model and returns AT ONCE with a job id. Not a Claude Code background task: no notification comes when it ends; wait for the answer (and its session id) by calling `result` until it is done. To run several, start them all, then pass every id to `result` as `jobs`. Models: OpenCode's (default DeepSeek Flash; any other via `model`, listed in its description), or Claude Code itself via `model` claude-code/fable, opus, sonnet or haiku (your Claude plan, Claude Code's tools and CLAUDE.md, no MCP servers). A new session starts with NO context: put everything it needs in `prompt` (paths, goal, constraints, output format). Pass `session` to continue an earlier one instead. Without `allow_edits` the job is read-only (enforced, not just asked): it can read, search and run read-only commands. At most {} jobs run at once on this machine and {} per local model; more queue (`list` shows them). A job stops after `timeout_seconds` (default {}), or `idle_seconds` without output (default {}; {} while a tool call such as a build is in flight, or a background command the worker started is still running). A worker may move a long build to the background and end its turn: the job stays open while that command runs, and its session goes on by itself when the command ends. Give a job whose builds can be silent for longer than that a larger `tool_idle_seconds` and `timeout_seconds`.",
            cfg.max_concurrent,
            cfg.local_concurrent,
            js_num(cfg.timeout_ms as f64 / 1000.0),
            js_num(cfg.idle_ms as f64 / 1000.0),
            js_num(cfg.tool_idle_ms as f64 / 1000.0),
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "prompt": { "type": "string", "description": prompt_text(cfg) },
                "directory": { "type": "string", "description": "Working directory for the agent (absolute path). Defaults to this server's cwd." },
                "files": { "type": "array", "items": { "type": "string" }, "description": "Absolute paths of files to attach to the prompt." },
                "allow_edits": { "type": "boolean", "description": "Let the agent modify files (also auto-approves permission prompts). Default false: runs the read-only agent, which can still read files and run commands such as tests." },
                "session": { "type": "string", "description": "Session id returned by an earlier call (the `session:` line). Continues that conversation with all its context: send only the follow-up (review findings, next step), not the whole spec again." },
                "model": { "type": "string", "description": format!("provider/id. Default: the agent's own model ({}#high for {}). claude-code/fable, opus, sonnet or haiku run Claude Code itself (efforts low-max; edit jobs in its auto permission mode).{codex_note}{agy_note}{mtext}", cfg.default_model, cfg.default_agent) },
                "effort": { "type": "string", "enum": efforts, "description": "Reasoning effort, one of the model's own levels (listed below). Omit for the agent's/model's default. low: summaries, lookups, mechanical edits. max: hard bugs, a second attempt after a failed fix round. none: trivial formatting/extraction." },
                "timeout_seconds": { "type": "number", "description": format!("Wall-clock limit for this job. Default {}, max {}. Raise it for jobs that run long builds or test suites.", js_num(cfg.timeout_ms as f64 / 1000.0), js_num(MAX_TIMEOUT_MS as f64 / 1000.0)) },
                "idle_seconds": { "type": "number", "description": format!("Stop the job when it prints nothing for this long while no tool call is in flight and no background command it started is running. Default {}, at most the wall-clock limit.", js_num(cfg.idle_ms as f64 / 1000.0)) },
                "tool_idle_seconds": { "type": "number", "description": format!("The idle limit while a tool call (a build, a test run) is in flight, or a background command the worker started is still running. Default {}, at least idle_seconds, at most the wall-clock limit.", js_num(cfg.tool_idle_ms as f64 / 1000.0)) },
                "label": { "type": "string", "description": "A short name for this job, shown in the task list (a few words). It becomes the tail of the job id." },
                "agent": { "type": "string", "description": format!("A named worker (listed in the tool description), or an OpenCode agent for its own instructions and permissions. Default {}. To pick a model, use `model`, not an agent.{atext}", cfg.default_agent) },
            },
            "required": ["prompt"],
        }
    })
}

pub fn build_run_tool(cfg: &mut Config) -> Value {
    if cfg.allow_any {
        build_open_tool(cfg)
    } else {
        build_worker_tool(cfg)
    }
}

pub fn result_tool(cfg: &Config) -> Value {
    let wait = js_num(cfg.wait_limit_secs());
    let grouping = if cfg.group_ms > 0 {
        "When a job finishes normally while others in `jobs` are still running, it pauses briefly to return nearby completions together; failures, timeouts, cancellations, lost jobs, and replies that ask a question or have a line starting with `Question:`, `Blocked:` or `Blocker:` return at once. "
    } else {
        ""
    };
    json!({
        "name": "result",
        "description": format!(
            "Waits for jobs started with `run` and returns their answers. Pass one `job`, or several as `jobs`: ONE call waits until any of them ends (up to {wait} s), then returns each finished one's reply and session id, and a one-line progress report for each still running. {grouping}Waiting costs nothing; calling again and again does, so make one call and let it wait. With `jobs`, a reply is returned once: call again only while it says jobs are still running; finished ones then show as one line. A timed-out, cancelled or failed job returns a short summary (session, files touched, last text, log path), never the raw log."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "job": { "type": "string", "description": "A job id `run` returned (e.g. job_k3x_2)." },
                "jobs": { "type": "array", "items": { "type": "string" }, "description": "Several job ids: wait until any of them ends." },
                "wait_seconds": { "type": "number", "description": format!("Leave it out to wait as long as allowed ({wait} s). 0 looks without waiting.") },
            }
        }
    })
}

pub fn message_tool() -> Value {
    json!({
        "name": "message",
        "description": "Send a follow-up user message to a running job. Returns what the worker transport confirmed. Read the job's progress or final reply with `result`; `list` also shows pending and delivered message counts.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "job": { "type": "string", "description": "The job id returned by `run`." },
                "text": { "type": "string", "description": "The follow-up instruction for the worker." },
            },
            "required": ["job", "text"],
        }
    })
}

pub fn cancel_tool() -> Value {
    json!({
        "name": "cancel",
        "description": "Stop a job from any session (any id `list` shows): kills its verified process tree and interrupts its OpenCode session, builds and tests it started included. The reply's `resume:` line says whether the session is idle or still busy. On a job that already timed out or failed it interrupts a session that is still busy. Edits already made stay on disk.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "job": { "type": "string", "description": "The job id to stop." },
            },
            "required": ["job"],
        }
    })
}

pub fn list_tool() -> Value {
    json!({
        "name": "list",
        "description": "Lists queued and running jobs from all sessions: id, owner, model, state, start time, running time, last tool, tool call in flight, queue place, pool holders and sessions an ended job left busy in OpenCode. Jobs whose owner exited are listed separately as lost. Any listed id can be passed to `cancel`.",
        "inputSchema": {
            "type": "object",
            "properties": {},
        }
    })
}

#[derive(Default)]
pub struct ClientInfo {
    pub name: String,
    pub protocol: String,
    pub version: String,
    pub methods: Vec<String>,
    pub tasks: bool,
    pub capabilities: Option<Value>,
}

pub struct ServerState {
    pub cfg: Config,
    pub profile: Profile,
    pub store: StateStore,
    pub quota_writer: QuotaWriter,
    pub jobs: HashMap<String, ActiveJob>,
    pub job_prefix: String,
    pub next_job: u64,
    pub agy_quota_until: u64,
    pub agy_quota_lock: Arc<Mutex<()>>,
    pub client: ClientInfo,
    pub client_ready: bool,
    pub cancelled_calls: HashSet<String>,
    pub wait_notify: Arc<Notify>,
    #[cfg(test)]
    pub clock_anchor: Option<(tokio::time::Instant, u64)>,
    pub worker_above_cache: Option<String>,
    pub catalog_mode: Option<bool>,
    pub catalog_refresh: Option<watch::Receiver<Option<bool>>>,
}

impl ServerState {
    pub fn new(cfg: Config) -> Self {
        let store = StateStore::new(cfg.state_dir.clone());
        let quota_writer = QuotaWriter::new(cfg.quota_file.clone());
        let job_prefix = format!("job_{}", base36(u64::from(store.pid)));
        let next_job = store.next_job_start(&job_prefix);
        Self {
            cfg,
            profile: Profile::from_env(),
            store,
            quota_writer,
            jobs: HashMap::new(),
            job_prefix,
            next_job,
            agy_quota_until: 0,
            agy_quota_lock: Arc::new(Mutex::new(())),
            client: ClientInfo::default(),
            client_ready: false,
            cancelled_calls: HashSet::new(),
            wait_notify: Arc::new(Notify::new()),
            #[cfg(test)]
            clock_anchor: None,
            worker_above_cache: None,
            catalog_mode: None,
            catalog_refresh: None,
        }
    }

    pub fn now_ms(&self) -> u64 {
        #[cfg(test)]
        if let Some((base_inst, base_wall)) = self.clock_anchor {
            return base_wall.saturating_add(
                tokio::time::Instant::now()
                    .saturating_duration_since(base_inst)
                    .as_millis() as u64,
            );
        }
        now_ms()
    }

    pub fn own_states_map(&self) -> HashMap<String, JobState> {
        self.jobs
            .iter()
            .map(|(k, v)| (k.clone(), v.state.clone()))
            .collect()
    }

    pub fn current_job_state(&self, id: &str) -> (Option<JobState>, bool) {
        if let Some(job) = self.jobs.get(id) {
            return (Some(job.state.clone()), true);
        }
        (self.store.shared_state(id, self.now_ms()), false)
    }

    pub fn full_id(&self, id: &str) -> String {
        if !is_short_job_id(id) || self.jobs.contains_key(id) || self.store.state_path(id).exists()
        {
            return id.to_string();
        }
        let prefix = format!("{id}-");
        let mut found: HashSet<String> = self
            .jobs
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        if let Ok(entries) = fs::read_dir(&self.store.state_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(s) = name.to_str() else {
                    continue;
                };
                if s.starts_with(&prefix) && s.ends_with(".json") {
                    let stem = &s[..s.len() - 5];
                    if is_valid_job_id(stem) {
                        found.insert(stem.to_string());
                    }
                }
            }
        }
        if found.len() == 1 {
            found.into_iter().next().unwrap_or_else(|| id.to_string())
        } else {
            id.to_string()
        }
    }

    pub fn previous_session(&self, session: &str) -> Option<JobState> {
        let mut best = self.store.previous_session(session);
        for job in self.jobs.values() {
            let s = &job.state;
            if s.session == session
                && s.status != "queued"
                && (s.running.is_some() || s.service_mode.is_some() || s.magic_context.is_some())
                && best.as_ref().is_none_or(|b| s.started > b.started)
            {
                best = Some(s.clone());
            }
        }
        best
    }

    pub fn session_runner(&self, session: &str) -> Option<WorkerRuns> {
        let prev = self.previous_session(session)?;
        if prev.model.is_empty() {
            None
        } else {
            Some(runner_from_model(&prev.model))
        }
    }

    pub fn note_client(&mut self, method: &str, params: Option<&Map<String, Value>>) {
        let mut changed = false;
        if !method.is_empty()
            && !self.client.methods.iter().any(|m| m == method)
            && self.client.methods.len() < 30
        {
            self.client.methods.push(method.to_string());
            if method == "initialize"
                || method.starts_with("server/")
                || method.starts_with("tasks/")
            {
                changed = true;
            }
        }
        let meta = params
            .and_then(|p| p.get("_meta"))
            .and_then(Value::as_object);
        let protocol = params
            .and_then(|p| p.get("protocolVersion"))
            .and_then(Value::as_str)
            .or_else(|| meta.and_then(|m| m.get(PV)).and_then(Value::as_str))
            .unwrap_or("");
        if !protocol.is_empty() && protocol != self.client.protocol {
            self.client.protocol = protocol.to_string();
            changed = true;
        }
        let caps_has_tasks = |v: Option<&Value>| -> bool {
            let Some(obj) = v.and_then(Value::as_object) else {
                return false;
            };
            obj.get("extensions")
                .and_then(Value::as_object)
                .and_then(|e| e.get(TASKS_EXT))
                .is_some_and(|x| !x.is_null() && x != &Value::Bool(false))
                || obj
                    .get("tasks")
                    .is_some_and(|x| !x.is_null() && x != &Value::Bool(false))
        };
        if !self.client.tasks
            && (caps_has_tasks(params.and_then(|p| p.get("capabilities")))
                || caps_has_tasks(
                    meta.and_then(|m| m.get("io.modelcontextprotocol/clientCapabilities")),
                ))
        {
            self.client.tasks = true;
            changed = true;
        }
        if let Some(ci) = params
            .and_then(|p| p.get("clientInfo"))
            .and_then(Value::as_object)
        {
            self.client.version = ci
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            self.client.capabilities = params.and_then(|p| p.get("capabilities")).cloned();
        }
        if !changed {
            return;
        }
        let name = params
            .and_then(|p| p.get("clientInfo"))
            .and_then(Value::as_object)
            .and_then(|ci| ci.get("name"))
            .and_then(Value::as_str)
            .unwrap_or(&self.client.name);
        let mut line = Map::new();
        line.insert("at".into(), Value::String(iso_utc(now_ms())));
        line.insert("pid".into(), json!(self.store.pid));
        line.insert("name".into(), Value::String(name.to_string()));
        line.insert(
            "protocol".into(),
            Value::String(self.client.protocol.clone()),
        );
        line.insert("version".into(), Value::String(self.client.version.clone()));
        line.insert("methods".into(), json!(self.client.methods));
        line.insert("tasks".into(), Value::Bool(self.client.tasks));
        if let Some(ref c) = self.client.capabilities {
            line.insert("capabilities".into(), c.clone());
        }
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.cfg.state_dir.join("clients.jsonl"))
        {
            let _ = writeln!(f, "{}", Value::Object(line));
        }
    }

    pub fn worker_above(&mut self) -> String {
        if self.cfg.allow_nested {
            return String::new();
        }
        if let Some(ref cached) = self.worker_above_cache {
            return cached.clone();
        }
        if !self.cfg.inside_worker_env.is_empty() {
            let v: String = self.cfg.inside_worker_env.chars().take(80).collect();
            self.worker_above_cache = Some(v.clone());
            return v;
        }
        let shared = self.store.shared_states(now_ms());
        let running: Vec<&JobState> = shared
            .iter()
            .filter(|s| {
                s.status == "running"
                    && s.child_pid.is_some_and(|p| p > 0)
                    && s.owner != self.store.pid
            })
            .collect();
        if running.is_empty() {
            self.worker_above_cache = Some(String::new());
            return String::new();
        }
        let line = ancestors(self.store.pid);
        let found = running
            .into_iter()
            .find(|s| s.child_pid.is_some_and(|cp| line.contains(&cp)))
            .map(|s| s.id.clone())
            .unwrap_or_default();
        self.worker_above_cache = Some(found.clone());
        found
    }

    pub fn task_of(&self, s: &JobState) -> Value {
        let done = !s.is_pending();
        let now = now_ms();
        let last_updated = if done {
            s.finished.unwrap_or(now)
        } else {
            s.last_event.unwrap_or(s.started)
        };
        let mut t = Map::new();
        t.insert("taskId".into(), Value::String(s.id.clone()));
        t.insert(
            "status".into(),
            Value::String(if done { "completed" } else { "working" }.into()),
        );
        t.insert(
            "createdAt".into(),
            Value::String(iso_utc(if s.started > 0 { s.started } else { now })),
        );
        t.insert(
            "lastUpdatedAt".into(),
            Value::String(iso_utc(if last_updated > 0 { last_updated } else { now })),
        );
        t.insert("ttlMs".into(), json!(s.timeout_ms + 60 * MIN_MS));
        t.insert("pollIntervalMs".into(), json!(self.cfg.task_poll_ms));
        if done {
            let text = if s.reply.is_empty() {
                format!("{} {}", s.id, s.status)
            } else {
                s.reply.clone()
            };
            t.insert(
                "result".into(),
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": !s.ok,
                }),
            );
        } else {
            let msg: String = self
                .store
                .progress_short(s, now)
                .chars()
                .take(300)
                .collect();
            t.insert("statusMessage".into(), Value::String(msg));
        }
        Value::Object(t)
    }

    pub fn list_text_with_busy(&mut self, busy_lines: Vec<String>) -> String {
        let now = now_ms();
        let shared: Vec<JobState> = self
            .store
            .shared_states(now)
            .into_iter()
            .filter(|s| !self.jobs.contains_key(&s.id))
            .collect();
        let mut combined: Vec<JobState> = shared.clone();
        combined.extend(self.jobs.values().map(|j| j.state.clone()));
        let states = self.store.pending_states(&combined);
        let queued: Vec<&JobState> = states.iter().filter(|s| s.status == "queued").collect();
        let lines: Vec<String> = if states.is_empty() {
            vec!["No job is queued or running.".into()]
        } else {
            states
                .iter()
                .map(|s| list_line(&self.cfg, s, &queued, now))
                .collect()
        };
        let lost: Vec<&JobState> = shared.iter().filter(|s| s.status == "lost").collect();
        let ended_uncollected: Vec<&JobState> = self
            .jobs
            .values()
            .map(|j| &j.state)
            .filter(|st| !st.is_pending() && !self.store.collected.contains(&st.id))
            .collect();
        let who: Vec<String> = if self.cfg.allow_any {
            let mut v = vec!["Workers: any OpenCode agent or model (WORKERS_ALLOW_ANY)".into()];
            v.extend(
                self.cfg
                    .worker_lines(true, |w| w.runs != WorkerRuns::OpenCode),
            );
            v
        } else {
            let mut v = vec!["Workers:".into()];
            v.extend(self.cfg.worker_lines(true, |_| true));
            v
        };
        let old = self.cfg.unmigrated();
        let mut out: Vec<String> = Vec::new();
        if !old.is_empty() {
            out.push(format!("NOT MIGRATED: {old}"));
            out.push(String::new());
        }
        out.extend(lines);
        if !lost.is_empty() {
            out.push(String::new());
            out.push("Lost jobs (owner exited):".into());
            for s in lost {
                out.push(list_line(&self.cfg, s, &queued, now));
            }
        }
        if !ended_uncollected.is_empty() {
            out.push(String::new());
            out.push("Ended, reply NOT collected yet (yours):".into());
            for st in ended_uncollected {
                out.push(format!(
                    "{} {}: call result {{ job: \"{}\" }} for its reply",
                    st.id, st.status, st.id
                ));
            }
        }
        out.push(String::new());
        out.push("Places:".into());
        out.extend(self.store.pool_lines(&self.cfg, now));
        out.push(String::new());
        if !busy_lines.is_empty() {
            out.extend(busy_lines);
            out.push(String::new());
        }
        out.extend(who);
        out.push(String::new());
        let cname = if self.client.name.is_empty() {
            "unknown"
        } else {
            &self.client.name
        };
        let cver = if self.client.version.is_empty() {
            String::new()
        } else {
            format!(" {}", self.client.version)
        };
        let proto = if self.client.protocol.is_empty() {
            "?"
        } else {
            &self.client.protocol
        };
        let tasks_str = if self.client.tasks {
            "offered"
        } else {
            "not offered"
        };
        out.push(format!(
            "This server: client \"{cname}\"{cver}, protocol {proto}, MCP tasks {tasks_str}; one `result` call waits up to {} s.",
            js_num(self.cfg.wait_limit_secs())
        ));
        out.join("\n")
    }
}

fn offers_tasks(params: Option<&Map<String, Value>>) -> bool {
    params
        .and_then(|p| p.get("_meta"))
        .and_then(Value::as_object)
        .and_then(|m| m.get("io.modelcontextprotocol/clientCapabilities"))
        .and_then(Value::as_object)
        .and_then(|c| c.get("extensions"))
        .and_then(Value::as_object)
        .and_then(|e| e.get(TASKS_EXT))
        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
}

fn id_key(id: &Value) -> String {
    id.to_string()
}

fn send_msg(tx: &mpsc::UnboundedSender<String>, msg: &Value) {
    if let Ok(line) = serde_json::to_string(msg) {
        let _ = tx.send(line);
    }
}

fn send_out(tx: &mpsc::UnboundedSender<String>, modern: bool, mut msg: Value) {
    if modern {
        if let Some(res) = msg.get_mut("result").and_then(Value::as_object_mut) {
            if !res.contains_key("resultType") {
                let mut wrapped = Map::new();
                wrapped.insert("resultType".into(), Value::String("complete".into()));
                for (k, v) in std::mem::take(res) {
                    wrapped.insert(k, v);
                }
                *res = wrapped;
            }
        }
    }
    send_msg(tx, &msg);
}

fn tool_reply(
    tx: &mpsc::UnboundedSender<String>,
    modern: bool,
    id: &Value,
    text: String,
    is_error: bool,
) {
    send_out(
        tx,
        modern,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{ "type": "text", "text": text }],
                "isError": is_error,
            }
        }),
    );
}

pub async fn handle_message(
    msg: Value,
    state: Arc<Mutex<ServerState>>,
    tx: mpsc::UnboundedSender<String>,
) {
    let Some(obj) = msg.as_object() else {
        return;
    };
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return;
    };
    let id = obj.get("id").cloned();
    let params = obj.get("params").and_then(Value::as_object);

    let (modern, tasks_offered) = {
        let mut st = state.lock().await;
        st.note_client(method, params);
        let pv_present = params
            .and_then(|p| p.get("_meta"))
            .and_then(Value::as_object)
            .is_some_and(|m| m.contains_key(PV));
        (st.cfg.tasks_on && pv_present, offers_tasks(params))
    };

    if modern {
        let req_pv = params
            .and_then(|p| p.get("_meta"))
            .and_then(Value::as_object)
            .and_then(|m| m.get(PV))
            .cloned()
            .unwrap_or(Value::Null);
        if req_pv.as_str() != Some(MODERN) {
            send_msg(
                &tx,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "error": {
                        "code": -32022,
                        "message": "Unsupported protocol version",
                        "data": { "supported": [MODERN], "requested": req_pv },
                    }
                }),
            );
            return;
        }
        if let Some(cname) = params
            .and_then(|p| p.get("_meta"))
            .and_then(Value::as_object)
            .and_then(|m| m.get("io.modelcontextprotocol/clientInfo"))
            .and_then(Value::as_object)
            .and_then(|ci| ci.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let mut st = state.lock().await;
            st.client.name = cname.to_string();
        }
        if method == "server/discover" {
            send_out(
                &tx,
                modern,
                json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": {
                        "supportedVersions": [MODERN],
                        "capabilities": { "tools": {}, "extensions": { TASKS_EXT: {} } },
                        "_meta": { "io.modelcontextprotocol/serverInfo": { "name": "claude-workers", "version": VERSION } },
                        "instructions": if tasks_offered { TASK_INSTRUCTIONS } else { SERVER_INSTRUCTIONS },
                    }
                }),
            );
            return;
        }
        if method == "tasks/get" || method == "tasks/cancel" {
            let raw_tid = params
                .and_then(|p| p.get("taskId"))
                .and_then(|v| match v {
                    Value::String(s) => Some(s.clone()),
                    Value::Null => None,
                    other => Some(other.to_string()),
                })
                .unwrap_or_default();
            let resolved = {
                let st = state.lock().await;
                let fid = st.full_id(&raw_tid);
                st.current_job_state(&fid).0
            };
            let Some(job_state) = resolved else {
                send_msg(
                    &tx,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap_or(Value::Null),
                        "error": { "code": -32602, "message": format!("unknown task {raw_tid}") }
                    }),
                );
                return;
            };
            if method == "tasks/cancel" {
                if job_state.is_pending() || job_state.status == "lost" {
                    let _ = cancel_job(state.clone(), job_state.id).await;
                }
                send_out(
                    &tx,
                    modern,
                    json!({ "jsonrpc": "2.0", "id": id.unwrap_or(Value::Null), "result": {} }),
                );
                return;
            }
            let task = {
                let mut st = state.lock().await;
                if !job_state.is_pending() {
                    st.store.delivered.insert(job_state.id.clone());
                    st.store.collected.insert(job_state.id.clone());
                }
                st.task_of(&job_state)
            };
            send_out(
                &tx,
                modern,
                json!({ "jsonrpc": "2.0", "id": id.unwrap_or(Value::Null), "result": task }),
            );
            return;
        }
    }

    match method {
        "initialize" => {
            let cname = params
                .and_then(|p| p.get("clientInfo"))
                .and_then(Value::as_object)
                .and_then(|ci| ci.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let pv = params
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("2025-06-18")
                .to_string();
            {
                let mut st = state.lock().await;
                st.client.name = cname;
            }
            send_msg(
                &tx,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": {
                        "protocolVersion": pv,
                        "capabilities": { "tools": { "listChanged": true } },
                        "serverInfo": { "name": "claude-workers", "version": VERSION },
                        "instructions": SERVER_INSTRUCTIONS,
                    }
                }),
            );
        }
        "notifications/initialized" => {
            let mut st = state.lock().await;
            st.client_ready = true;
        }
        "notifications/cancelled" => {
            if let Some(req_id) = params.and_then(|p| p.get("requestId")) {
                let mut st = state.lock().await;
                st.cancelled_calls.insert(id_key(req_id));
                st.wait_notify.notify_waiters();
            }
        }
        "tools/list" => {
            let rx_opt = demand_catalog(state.clone(), tx.clone(), false).await;
            let has_catalog = state.lock().await.cfg.catalog.is_some();
            if !has_catalog {
                if let Some(rx) = rx_opt {
                    let _ = tokio::time::timeout(Duration::from_secs(10), wait_refresh(rx)).await;
                }
            }
            let tools = {
                let mut st = state.lock().await;
                let mut run = build_run_tool(&mut st.cfg);
                if modern && tasks_offered {
                    if let Some(desc) = run.get("description").and_then(Value::as_str) {
                        let new_desc = task_description(desc);
                        run["description"] = Value::String(new_desc);
                    }
                }
                vec![
                    run,
                    result_tool(&st.cfg),
                    message_tool(),
                    cancel_tool(),
                    list_tool(),
                ]
            };
            send_out(
                &tx,
                modern,
                json!({
                    "jsonrpc": "2.0",
                    "id": id.unwrap_or(Value::Null),
                    "result": { "tools": tools }
                }),
            );
        }
        "tools/call" => {
            let req_id = id.unwrap_or(Value::Null);
            let tool_name = params
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut args = params
                .and_then(|p| p.get("arguments"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();

            match tool_name {
                "run" => {
                    let prob = run_problem_async(state.clone(), tx.clone(), &mut args, false).await;
                    let result = match prob {
                        Err(bad) => Err(bad),
                        Ok(worker) => {
                            let mut st = state.lock().await;
                            let job_args = JobArgs::from_map(&args, worker.clone());
                            let own_states = st.own_states_map();
                            let active = st.store.in_use("all", &own_states);
                            let mem_wait = if active > 0 {
                                memory_wait(
                                    free_memory_bytes(st.cfg.test_free_mb.as_deref()),
                                    st.cfg.min_free_mb,
                                    active,
                                )
                            } else {
                                String::new()
                            };
                            let waiting = if active >= st.cfg.max_concurrent {
                                format!(
                                    " (queued: {} jobs already running on this machine)",
                                    st.cfg.max_concurrent
                                )
                            } else if !mem_wait.is_empty() {
                                format!(" (queued: {mem_wait})")
                            } else {
                                String::new()
                            };
                            let (job_id, job_state, resolved_model) =
                                start_job(state.clone(), &mut st, job_args.clone());
                            let model_str = format!(
                                "{}{}",
                                job_args.model.as_deref().unwrap_or(&resolved_model),
                                job_args
                                    .effort
                                    .as_deref()
                                    .map(|e| format!("#{e}"))
                                    .unwrap_or_default()
                            );
                            let on = if let Some(ref w) = worker {
                                format!(" on worker {} ({model_str})", w.name)
                            } else if job_args.model.is_some() || job_args.effort.is_some() {
                                format!(" on {model_str}")
                            } else {
                                String::new()
                            };
                            if modern && tasks_offered {
                                let mut task_val = st.task_of(&job_state);
                                if let Some(obj) = task_val.as_object_mut() {
                                    let mut wrapped = Map::new();
                                    wrapped
                                        .insert("resultType".into(), Value::String("task".into()));
                                    for (k, v) in std::mem::take(obj) {
                                        wrapped.insert(k, v);
                                    }
                                    wrapped.insert(
                                        "statusMessage".into(),
                                        Value::String(format!(
                                            "started {job_id}{on}{waiting}; its reply is delivered when it ends"
                                        )),
                                    );
                                    *obj = wrapped;
                                }
                                Ok((Some(task_val), String::new()))
                            } else {
                                let follow_up = if runner_from_model(&resolved_model)
                                    == workers_core::workers::WorkerRuns::Claude
                                    && st.cfg.worker_set().claude_mode == "cli"
                                {
                                    format!(" Claude CLI mode: message {{ job: \"{job_id}\", text }} queues a follow-up; use session after completion.")
                                } else {
                                    format!(" To steer it meanwhile: message {{ job: \"{job_id}\", text }}.")
                                };
                                let msg = format!(
                                    "started {job_id}{on}{waiting}, limit {}s, idle {}s. Wait for it with one call: result {{ job: \"{job_id}\" }} (or several ids at once as `jobs`); it returns when the job ends. Nothing wakes you when a job ends: do not end your turn before you have its reply.{follow_up}",
                                    js_num(job_state.timeout_ms as f64 / 1000.0),
                                    js_num(job_state.idle_ms as f64 / 1000.0),
                                );
                                Ok((None, msg))
                            }
                        }
                    };
                    match result {
                        Err(bad) => tool_reply(&tx, modern, &req_id, bad, true),
                        Ok((Some(task_val), _)) => {
                            send_out(
                                &tx,
                                modern,
                                json!({ "jsonrpc": "2.0", "id": req_id, "result": task_val }),
                            );
                        }
                        Ok((None, msg)) => tool_reply(&tx, modern, &req_id, msg, false),
                    }
                }
                "result" => {
                    let progress_token = params
                        .and_then(|p| p.get("_meta"))
                        .and_then(Value::as_object)
                        .and_then(|m| m.get("progressToken"))
                        .cloned();
                    handle_result(
                        state.clone(),
                        &tx,
                        modern,
                        tasks_offered,
                        &req_id,
                        &args,
                        progress_token,
                    )
                    .await;
                }
                "message" => {
                    let job = args
                        .get("job")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let text = args
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let (msg, is_err) = message_job(state.clone(), &job, &text).await;
                    tool_reply(&tx, modern, &req_id, msg, is_err);
                }
                "cancel" => {
                    let raw_job = args
                        .get("job")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let fid = {
                        let st = state.lock().await;
                        st.full_id(&raw_job)
                    };
                    let (msg, is_err) = cancel_job(state.clone(), fid).await;
                    tool_reply(&tx, modern, &req_id, msg, is_err);
                }
                "list" => {
                    let text = list_text_async(state.clone()).await;
                    tool_reply(&tx, modern, &req_id, text, false);
                }
                other => {
                    send_msg(
                        &tx,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": { "code": -32602, "message": format!("unknown tool {other}") }
                        }),
                    );
                }
            }
        }
        "ping" => {
            send_out(
                &tx,
                modern,
                json!({ "jsonrpc": "2.0", "id": id.unwrap_or(Value::Null), "result": {} }),
            );
        }
        other => {
            if let Some(req_id) = id {
                send_msg(
                    &tx,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": { "code": -32601, "message": format!("method not found: {other}") }
                    }),
                );
            }
        }
    }
}

/// Routine successes may wait briefly for sibling completions. A transport can finish
/// successfully even though the worker needs an answer or cannot finish the requested work.
pub(crate) fn is_routine_success(s: &JobState) -> bool {
    s.status == "done" && s.ok && !needs_attention(&s.reply)
}

/// Stands in for removed inline code, so that the text around it does not run together.
const CODE: char = '\u{fffc}';

/// Whether a successful reply asks something or says the worker cannot go on. This only decides
/// how soon a reply is returned: a wording missed here waits for the grouping window at most.
/// Persisted replies also pass through here when a new bridge takes over the wait.
fn needs_attention(reply: &str) -> bool {
    let text = without_code(without_footer(reply));
    let lines: Vec<&str> = text.lines().collect();
    has_question(&text)
        || lines
            .iter()
            .enumerate()
            .any(|(i, line)| has_marker(line, &lines[i + 1..]))
}

/// The runners end a reply with their own session and stats lines; the last tool can hold a `?`.
fn without_footer(reply: &str) -> &str {
    match reply.rsplit_once("\n\n---\n") {
        Some((body, footer))
            if [
                "session: ",
                "stats: ",
                "Refused commands: ",
                "images generated (",
            ]
            .iter()
            .any(|start| footer.starts_with(start)) =>
        {
            body
        }
        _ => reply,
    }
}

/// Drops fenced blocks and inline code. A fence that is never closed is read as text.
fn without_code(text: &str) -> String {
    let fence = |line: &str| {
        let line = line.trim_start_matches([' ', '\t', '>']);
        let mark = line.chars().next().filter(|c| "`~".contains(*c))?;
        let rest = line.trim_start_matches(mark);
        let len = line.len() - rest.len();
        (len >= 3 && !rest.contains('`')).then(|| (mark, len, rest.trim().is_empty()))
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < lines.len() {
        let end = fence(lines[i]).and_then(|(mark, len, _)| {
            lines[i + 1..].iter().position(|line| {
                fence(line).is_some_and(|(m, l, bare)| m == mark && l >= len && bare)
            })
        });
        if let Some(n) = end {
            i += n + 2;
            continue;
        }
        push_without_inline_code(lines[i], &mut out);
        out.push('\n');
        i += 1;
    }
    out
}

fn push_without_inline_code(line: &str, out: &mut String) {
    let ticks = |s: &str| s.len() - s.trim_start_matches('`').len();
    let mut rest = line;
    while let Some(start) = rest.find('`') {
        let n = ticks(&rest[start..]);
        let (before, after) = (&rest[..start], &rest[start + n..]);
        out.push_str(before);
        // Code ends at the next run of as many backticks.
        let mut at = 0;
        let mut end = None;
        while let Some(next) = after[at..].find('`') {
            let len = ticks(&after[at + next..]);
            at += next + len;
            if len == n {
                end = Some(at);
                break;
            }
        }
        match end {
            Some(end) => {
                out.push(CODE);
                rest = &after[end..];
            }
            None => {
                out.push_str(&rest[start..start + n]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
}

/// A `?` that goes straight on, as in a web address (`/a?b=1`), asks nothing.
fn has_question(text: &str) -> bool {
    text.char_indices().any(|(i, c)| match c {
        '？' | '؟' => true,
        '?' => !text[i + 1..]
            .chars()
            .next()
            .is_some_and(|next| next.is_alphanumeric() || "=&%/#".contains(next)),
        _ => false,
    })
}

/// Whether `line` starts with a marker such as `Blocked:`, and not one that says "none".
fn has_marker(line: &str, following: &[&str]) -> bool {
    let emphasis = |c: char| c.is_whitespace() || "*_`".contains(c);
    let line = without_list_mark(line).to_lowercase();
    if [
        "blocked on ",
        "blocked by ",
        "i'm blocked",
        "i’m blocked",
        "i am blocked",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
    {
        return true;
    }
    let line = match line.strip_prefix("status") {
        Some(rest) => rest.trim_start_matches(|c: char| emphasis(c) || ":：-–—".contains(c)),
        None => &line,
    };
    [
        "question",
        "questions",
        "blocked",
        "blocker",
        "blockers",
        "needs input",
        "needs approval",
        "action required",
    ]
    .iter()
    .filter_map(|label| line.strip_prefix(label))
    .any(|rest| {
        let tail = rest.trim_start_matches(emphasis);
        let Some(separator) = tail.chars().next() else {
            // A heading: what it says is on the next line with text.
            return !following
                .iter()
                .map(|line| without_list_mark(line))
                .find(|line| !line.is_empty())
                .is_some_and(says_none);
        };
        let said = &tail[separator.len_utf8()..];
        let separates = match separator {
            ':' | '：' | '–' | '—' => true,
            // Not `question-parser` or `blocked.rs`.
            '-' | '.' | '(' => tail.len() < rest.len() || !said.starts_with(char::is_alphanumeric),
            _ => false,
        };
        separates && !says_none(said)
    })
}

/// The line without its heading, quote, bullet or list number and without leading emphasis.
fn without_list_mark(line: &str) -> &str {
    let mark = |c: char| c.is_whitespace() || "#*>-_`+".contains(c);
    let line = line.trim_start_matches(mark);
    let text = line.trim_start_matches(|c: char| c.is_ascii_digit());
    match text.strip_prefix(['.', ')']) {
        Some(rest) if text.len() < line.len() && rest.starts_with(char::is_whitespace) => {
            rest.trim_start_matches(mark)
        }
        _ => line,
    }
}

/// "none", "None.", "no blockers (all done)", but not "none of the tests can run".
fn says_none(said: &str) -> bool {
    let first = said.split(['.', ';', '!', '(']).next().unwrap_or("");
    let first = first.trim_matches(|c: char| c.is_whitespace() || "*_`)".contains(c));
    [
        "none",
        "nothing",
        "n/a",
        "no blocker",
        "no blockers",
        "no question",
        "no questions",
    ]
    .iter()
    .any(|none| first.eq_ignore_ascii_case(none))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitAction {
    Return,
    WaitUntil(tokio::time::Instant),
}

#[allow(clippy::too_many_arguments)]
fn decide_wait(
    ids_len: usize,
    delivered: &HashSet<String>,
    found: &[(String, Option<JobState>)],
    group_ms: u64,
    until: tokio::time::Instant,
    group_deadline: &mut Option<tokio::time::Instant>,
    now_inst: tokio::time::Instant,
    now_wall: u64,
) -> WaitAction {
    let pending = found
        .iter()
        .any(|(_, opt)| opt.as_ref().is_some_and(JobState::is_pending));

    if ids_len == 1 {
        let ready = found
            .iter()
            .any(|(_, opt)| opt.as_ref().is_some_and(|s| !s.is_pending()));
        if ready || !pending || now_inst >= until {
            return WaitAction::Return;
        }
        return WaitAction::WaitUntil(until);
    }

    let mut any_ready = false;
    let mut has_urgent = false;
    let mut earliest_deadline: Option<tokio::time::Instant> = None;

    for (jid, opt) in found {
        let Some(s) = opt.as_ref() else {
            continue;
        };
        if s.is_pending() || delivered.contains(jid) {
            continue;
        }
        any_ready = true;
        if !is_routine_success(s) {
            has_urgent = true;
            break;
        }
        let elapsed = s.finished.map_or(0, |f| now_wall.saturating_sub(f));
        let rem_ms = group_ms.saturating_sub(elapsed);
        let cand = now_inst + Duration::from_millis(rem_ms);
        earliest_deadline = Some(match earliest_deadline {
            Some(prev) => prev.min(cand),
            None => cand,
        });
    }

    if !any_ready {
        *group_deadline = None;
        if !pending || now_inst >= until {
            return WaitAction::Return;
        }
        return WaitAction::WaitUntil(until);
    }

    if has_urgent || !pending || group_ms == 0 || now_inst >= until {
        return WaitAction::Return;
    }

    let cand = earliest_deadline.unwrap_or(now_inst);
    let latched = match *group_deadline {
        Some(prev) => prev.min(cand),
        None => cand,
    }
    .min(until);
    *group_deadline = Some(latched);

    if now_inst >= latched {
        WaitAction::Return
    } else {
        WaitAction::WaitUntil(latched)
    }
}

#[allow(clippy::too_many_arguments)]
fn send_result_reply(
    st: &mut ServerState,
    tx: &mpsc::UnboundedSender<String>,
    modern: bool,
    as_task: bool,
    req_id: &Value,
    ids: &[String],
    found: &[(String, Option<JobState>)],
    state_dir_str: &str,
    now: u64,
) {
    if ids.len() == 1 {
        let Some(s) = found[0].1.as_ref() else {
            tool_reply(
                tx,
                modern,
                req_id,
                format!(
                    "unknown job {} (no state in {state_dir_str}; any edits made are still on disk)",
                    ids[0]
                ),
                true,
            );
            return;
        };
        if s.is_pending() {
            let text = if as_task {
                format!("{}\n{TASK_WAIT}", st.store.progress_one(&st.cfg, s, now))
            } else {
                st.store.progress_one(&st.cfg, s, now)
            };
            tool_reply(tx, modern, req_id, text, false);
            return;
        }
        st.store.collected.insert(ids[0].clone());
        let reply_text = if s.reply.is_empty() {
            format!("{} {}", ids[0], s.status)
        } else {
            s.reply.clone()
        };
        tool_reply(tx, modern, req_id, reply_text, !s.ok);
        return;
    }

    let mut parts: Vec<String> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    for (jid, opt) in found {
        match opt {
            None => lines.push(format!("{jid}: unknown")),
            Some(s) if s.is_pending() => lines.push(st.store.progress(&st.cfg, s, now)),
            Some(s) if st.store.delivered.contains(jid) => {
                lines.push(format!(
                    "{jid}: {}, reply already returned (result {{ job: \"{jid}\" }} returns it again)",
                    s.status
                ));
            }
            Some(s) => {
                st.store.delivered.insert(jid.clone());
                st.store.collected.insert(jid.clone());
                let body = if s.reply.is_empty() {
                    &s.status
                } else {
                    &s.reply
                };
                parts.push(format!("## {jid} · {}\n{body}", s.status));
            }
        }
    }
    let left = found
        .iter()
        .filter(|(_, opt)| opt.as_ref().is_some_and(JobState::is_pending))
        .count();
    if left > 0 {
        lines.push(format!(
            "{left} still running. {}",
            if as_task { TASK_WAIT } else { NO_NOTICE }
        ));
    } else {
        lines.push("All done.".into());
    }
    parts.push(lines.join("\n"));
    tool_reply(tx, modern, req_id, parts.join("\n\n"), false);
}

async fn handle_result(
    state: Arc<Mutex<ServerState>>,
    tx: &mpsc::UnboundedSender<String>,
    modern: bool,
    tasks_offered: bool,
    req_id: &Value,
    args: &Map<String, Value>,
    progress_token: Option<Value>,
) {
    let raw_ids: Vec<String> = {
        let mut v = Vec::new();
        if let Some(arr) = args.get("jobs").and_then(Value::as_array) {
            for item in arr {
                match item {
                    Value::String(s) => v.push(s.clone()),
                    other => v.push(other.to_string()),
                }
            }
        }
        if let Some(j) = args.get("job") {
            match j {
                Value::String(s) if !s.is_empty() => v.push(s.clone()),
                Value::Null | Value::String(_) => {}
                other => v.push(other.to_string()),
            }
        }
        v
    };

    let (
        ids,
        state_dir_str,
        as_task,
        wait_secs_limit,
        group_ms,
        progress_ms,
        look_again_ms,
        wait_notify,
    ) = {
        let st = state.lock().await;
        let mut seen = HashSet::new();
        let mut deduped = Vec::new();
        for r in raw_ids {
            let fid = st.full_id(&r);
            if seen.insert(fid.clone()) {
                deduped.push(fid);
            }
        }
        (
            deduped,
            st.cfg.state_dir.display().to_string(),
            modern && tasks_offered,
            st.cfg.wait_limit_secs(),
            st.cfg.group_ms,
            st.cfg.progress_ms,
            st.cfg.look_again_ms,
            st.wait_notify.clone(),
        )
    };

    if ids.is_empty() {
        tool_reply(tx, modern, req_id, "pass `job` or `jobs`".into(), true);
        return;
    }

    let look = |st: &ServerState| -> Vec<(String, Option<JobState>)> {
        ids.iter()
            .map(|jid| (jid.clone(), st.current_job_state(jid).0))
            .collect()
    };

    let is_ready = |st: &ServerState, found: &[(String, Option<JobState>)]| -> bool {
        found.iter().any(|(jid, opt)| {
            opt.as_ref().is_some_and(|s| {
                !s.is_pending() && (ids.len() == 1 || !st.store.delivered.contains(jid))
            })
        })
    };
    let any_pending = |found: &[(String, Option<JobState>)]| -> bool {
        found
            .iter()
            .any(|(_, opt)| opt.as_ref().is_some_and(JobState::is_pending))
    };

    {
        let mut st = state.lock().await;
        let found = look(&st);
        if found.iter().all(|(_, s)| s.is_none()) {
            let plural = if ids.len() > 1 { "s" } else { "" };
            tool_reply(
                tx,
                modern,
                req_id,
                format!(
                    "unknown job{plural} {} (no state in {state_dir_str}; any edits made are still on disk)",
                    ids.join(", ")
                ),
                true,
            );
            return;
        }
        if as_task && !is_ready(&st, &found) && any_pending(&found) {
            let running: Vec<String> = found
                .iter()
                .filter(|(_, opt)| opt.as_ref().is_some_and(JobState::is_pending))
                .map(|(jid, _)| jid.clone())
                .collect();
            let now = st.now_ms();
            let again = running.iter().all(|jid| {
                now.saturating_sub(st.store.looked.get(jid).copied().unwrap_or(0)) < look_again_ms
            });
            if !again {
                for jid in &running {
                    st.store.looked.insert(jid.clone(), now);
                }
            } else {
                tool_reply(
                    tx,
                    modern,
                    req_id,
                    format!("{} still running. {TASK_WAIT}", running.join(", ")),
                    false,
                );
                return;
            }
        }
    }

    let most = if as_task { 0.0 } else { wait_secs_limit };
    let asked = args.get("wait_seconds").and_then(Value::as_f64);
    let wait_s = match asked {
        Some(v) if v.is_finite() => v.clamp(0.0, most),
        _ => most,
    };
    let start_inst = tokio::time::Instant::now();
    let until = start_inst + Duration::from_millis((wait_s * 1000.0) as u64);

    let req_key = id_key(req_id);
    let mut told = start_inst;
    let mut beat: u64 = 0;
    let mut group_deadline: Option<tokio::time::Instant> = None;

    loop {
        let notified = wait_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let step = {
            let mut st = state.lock().await;
            if st.cancelled_calls.remove(&req_key) || tx.is_closed() {
                return;
            }
            let found = look(&st);
            let now_inst = tokio::time::Instant::now();
            let now_wall = st.now_ms();
            match decide_wait(
                ids.len(),
                &st.store.delivered,
                &found,
                group_ms,
                until,
                &mut group_deadline,
                now_inst,
                now_wall,
            ) {
                WaitAction::Return => {
                    send_result_reply(
                        &mut st,
                        tx,
                        modern,
                        as_task,
                        req_id,
                        &ids,
                        &found,
                        &state_dir_str,
                        now_wall,
                    );
                    return;
                }
                WaitAction::WaitUntil(wake_at) => {
                    if let Some(ref tok) = progress_token {
                        if now_inst.saturating_duration_since(told)
                            >= Duration::from_millis(progress_ms)
                        {
                            told = now_inst;
                            beat += 1;
                            let msg: String = found
                                .iter()
                                .filter_map(|(_, opt)| opt.as_ref().filter(|s| s.is_pending()))
                                .map(|s| st.store.progress_short(s, now_wall))
                                .collect::<Vec<_>>()
                                .join(" | ")
                                .chars()
                                .take(300)
                                .collect();
                            send_msg(
                                tx,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "notifications/progress",
                                    "params": {
                                        "progressToken": tok,
                                        "progress": beat,
                                        "message": msg,
                                    }
                                }),
                            );
                        }
                    }
                    let rem = wake_at.saturating_duration_since(now_inst);
                    rem.min(Duration::from_millis(progress_ms.min(250)))
                }
            }
        };
        tokio::select! {
            _ = notified => {}
            _ = tokio::time::sleep(step) => {}
        }
    }
}

async fn message_job(state: Arc<Mutex<ServerState>>, id: &str, text: &str) -> (String, bool) {
    if !is_valid_job_id(id) || text.trim().is_empty() {
        return ("Pass a valid `job` id and non-empty `text`.".into(), true);
    }
    let (target, own_steer) = {
        let st = state.lock().await;
        let fid = st.full_id(id);
        let (state_opt, is_own) = st.current_job_state(&fid);
        let steer = if is_own {
            st.jobs.get(&fid).and_then(|j| j.steer_tx.clone())
        } else {
            None
        };
        (state_opt, (is_own, steer))
    };
    let Some(s) = target else {
        return (format!("Unknown job {id}."), true);
    };
    if s.status != "running" {
        return (
            format!(
                "{} is {}; only running jobs receive messages.",
                s.id, s.status
            ),
            true,
        );
    }
    if s.service_mode.as_deref() == Some("standalone") {
        return (
            format!(
                "{} is a standalone OpenCode job; it has no shared session endpoint.",
                s.id
            ),
            true,
        );
    }
    if own_steer.0 {
        let Some(tx) = own_steer.1 else {
            return (
                format!("{} has no available message transport.", s.id),
                true,
            );
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        if tx
            .send(SteerRequest {
                id: random_uuid(),
                text: text.to_string(),
                reply: reply_tx,
            })
            .is_err()
        {
            return (
                format!("{}: job is no longer accepting messages.", s.id),
                true,
            );
        }
        return match reply_rx.await {
            Ok(Ok(msg)) => (msg, false),
            Ok(Err(err)) => (format!("{}: {err}", s.id), true),
            Err(_) => (format!("{}: message transport closed.", s.id), true),
        };
    }
    if s.message_relay == Some(true) {
        let request_id = random_uuid();
        let deadline = now_ms() + crate::config::MESSAGE_RELAY_MS;
        let wrote = {
            let st = state.lock().await;
            st.store
                .write_message_relay(&s, &request_id, text, deadline)
        };
        if !wrote {
            return (
                format!(
                    "{}: could not reach its owner through the shared state directory.",
                    s.id
                ),
                true,
            );
        }
        let result = loop {
            if now_ms() >= deadline {
                break (
                    format!(
                        "{}: its owner did not confirm the message before the deadline.",
                        s.id
                    ),
                    true,
                );
            }
            {
                let st = state.lock().await;
                if let Some(reply) = st.store.read_message_reply(&s.id, &request_id) {
                    break reply;
                }
                let cur = st.store.current(&s.id);
                if !cur.is_some_and(|c| c.status == "running" && c.instance == s.instance) {
                    break (
                        format!(
                            "{}: delivery was not confirmed before the job stopped running.",
                            s.id
                        ),
                        true,
                    );
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let st = state.lock().await;
        let _ = fs::remove_file(st.store.message_path(&s.id, &request_id));
        return result;
    }
    (
        format!(
            "{} is owned by another bridge instance and cannot be messaged from this one.",
            s.id
        ),
        true,
    )
}

pub(crate) async fn cancel_job(state: Arc<Mutex<ServerState>>, id: String) -> (String, bool) {
    let (found, is_own) = {
        let st = state.lock().await;
        st.current_job_state(&id)
    };
    let Some(s) = found else {
        let freed = if is_valid_job_id(&id) {
            let st = state.lock().await;
            st.store.free_slots(&id)
        } else {
            0
        };
        return if freed > 0 {
            (
                format!("{id} has no record; its {freed} held place(s) in the queue are freed"),
                false,
            )
        } else {
            (format!("unknown job {id}"), true)
        };
    };

    let session_note = if s.session.is_empty() {
        String::new()
    } else {
        format!("; session {}", s.session)
    };
    let child_unverified = "no verified process tree to stop";

    if is_own {
        enum OwnCancelAction {
            CancelledQueued,
            WaitRunning(Arc<tokio::sync::Notify>),
            AlreadyTerminal,
        }
        let action = {
            let mut st = state.lock().await;
            let status = st
                .jobs
                .get(&id)
                .map(|j| j.state.status.clone())
                .unwrap_or_default();
            if status == "queued" {
                if let Some(job) = st.jobs.get_mut(&id) {
                    job.cancelled = true;
                    if let Some(ref tx) = job.cancel_tx {
                        let _ = tx.send(JobCancel::User);
                    }
                }
                finish_job(
                    &mut st,
                    &id,
                    "cancelled",
                    "cancelled before it started".into(),
                    false,
                );
                OwnCancelAction::CancelledQueued
            } else if status == "running" {
                if let Some(job) = st.jobs.get_mut(&id) {
                    job.cancelled = true;
                    if let Some(ref tx) = job.cancel_tx {
                        let _ = tx.send(JobCancel::User);
                    }
                    OwnCancelAction::WaitRunning(job.done_notify.clone())
                } else {
                    OwnCancelAction::AlreadyTerminal
                }
            } else {
                OwnCancelAction::AlreadyTerminal
            }
        };
        match action {
            OwnCancelAction::CancelledQueued => {
                return (format!("{id} cancelled before it started"), false);
            }
            OwnCancelAction::WaitRunning(n) => {
                let notified = n.notified();
                let still_pending = {
                    let st = state.lock().await;
                    st.jobs.get(&id).is_some_and(|j| j.state.is_pending())
                };
                if still_pending {
                    let _ = tokio::time::timeout(Duration::from_secs(25), notified).await;
                }
                let st = state.lock().await;
                if let Some(job) = st.jobs.get(&id) {
                    let how = if job.tree_kill_requested {
                        format!(
                            "process tree {} stop requested",
                            job.state.child_pid.unwrap_or(0)
                        )
                    } else {
                        child_unverified.to_string()
                    };
                    let ses_note = if job.state.session.is_empty() {
                        String::new()
                    } else {
                        format!("; session {}", job.state.session)
                    };
                    if job.state.is_pending() {
                        return (
                            format!(
                                "{id} stop requested ({how}), but it has not finished stopping yet{ses_note}."
                            ),
                            false,
                        );
                    }
                    let rl = resume_line(&job.state.reply);
                    let msg = if rl.is_empty() {
                        format!("{id} stopped ({how}). Edits it made stay on disk{ses_note}.")
                    } else {
                        format!("{id} stopped ({how}). Edits it made stay on disk{ses_note}.\n{rl}")
                    };
                    return (msg.trim().to_string(), false);
                }
            }
            OwnCancelAction::AlreadyTerminal => {}
        }
    }

    if s.status == "lost" {
        return stop_lost_async(state, &s, &id, &session_note, child_unverified).await;
    }

    if s.is_pending() {
        {
            let st = state.lock().await;
            st.store.ask_cancel(&id);
        }
        let wait_ms = if s.status == "running" { 25000 } else { 5000 };
        let until = now_ms() + wait_ms;
        let mut cur = s.clone();
        while now_ms() < until && cur.is_pending() {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let st = state.lock().await;
            if let Some(updated) = st.store.current(&id) {
                cur = updated;
            }
        }
        if cur.status == "lost" {
            return stop_lost_async(state, &cur, &id, &session_note, child_unverified).await;
        }
        if !cur.is_pending() {
            let rl = resume_line(&cur.reply);
            let msg = if rl.is_empty() {
                format!(
                    "{id} {} by its own server (pid {}). Edits it made stay on disk{session_note}.",
                    cur.status, s.owner
                )
            } else {
                format!(
                    "{id} {} by its own server (pid {}). Edits it made stay on disk{session_note}.\n{rl}",
                    cur.status, s.owner
                )
            };
            return (msg.trim().to_string(), false);
        }
        if s.status == "running" {
            let killed = kill_job_tree(&cur);
            let how = if killed {
                format!(
                    "process tree {} stop requested directly",
                    cur.child_pid.unwrap_or(0)
                )
            } else {
                child_unverified.to_string()
            };
            let left = stop_leftover_async(state, &s).await;
            let msg = if left.is_empty() {
                format!("{id}: its server (pid {}) did not answer the cancel request; {how}{session_note}.", s.owner)
            } else {
                format!("{id}: its server (pid {}) did not answer the cancel request; {how}{session_note}.\n{left}", s.owner)
            };
            return (msg.trim().to_string(), false);
        }
        return (
            format!(
                "{id} is queued in server pid {}, which did not answer the cancel request within 5 s (an older version of the server?). The request stays in place and is honoured when that server next looks.",
                s.owner
            ),
            true,
        );
    }

    let left = if s.status == "done" {
        String::new()
    } else {
        stop_leftover_async(state, &s).await
    };
    let msg = if left.is_empty() {
        format!("{id} already {}", s.status)
    } else {
        format!("{id} already {}\n{left}", s.status)
    };
    (msg, false)
}

async fn stop_lost_async(
    state: Arc<Mutex<ServerState>>,
    st: &JobState,
    id: &str,
    session_note: &str,
    child_unverified: &str,
) -> (String, bool) {
    let killed = kill_job_tree(st);
    let how = if killed {
        format!("process tree {} stop requested", st.child_pid.unwrap_or(0))
    } else {
        child_unverified.to_string()
    };
    let left = stop_leftover_async(state, st).await;
    let msg = if left.is_empty() {
        format!("{id} stopped (its server is gone; {how}){session_note}.")
    } else {
        format!("{id} stopped (its server is gone; {how}){session_note}.\n{left}")
    };
    (msg.trim().to_string(), false)
}

async fn stop_leftover_async(state: Arc<Mutex<ServerState>>, s: &JobState) -> String {
    let ses = oc_session(s);
    if ses.is_empty() {
        return String::new();
    }
    let (exe, profile, in_use_by) = {
        let st = state.lock().await;
        let now = now_ms();
        let mut combined: Vec<JobState> = st
            .store
            .shared_states(now)
            .into_iter()
            .filter(|x| !st.jobs.contains_key(&x.id))
            .collect();
        combined.extend(st.jobs.values().map(|j| j.state.clone()));
        let pending = st.store.pending_states(&combined);
        let user = pending
            .into_iter()
            .find(|p| p.session == ses && p.id != s.id)
            .map(|p| p.id);
        (st.cfg.opencode_exe.clone(), st.profile.clone(), user)
    };
    if let Some(uid) = in_use_by {
        return format!("its session {ses} is in use by {uid}; cancel that job to stop it");
    }
    let mode = OcMode::from_service_mode(s.service_mode.as_deref());
    let (interrupted, busy) = stop_session(&exe, ses, &mode, &profile).await;
    resume_note(false, ses, interrupted, busy)
}

async fn wait_refresh(mut rx: watch::Receiver<Option<bool>>) -> bool {
    if let Some(v) = *rx.borrow() {
        return v;
    }
    while rx.changed().await.is_ok() {
        if let Some(v) = *rx.borrow() {
            return v;
        }
    }
    false
}

async fn refresh_catalog(
    state: Arc<Mutex<ServerState>>,
    tx: mpsc::UnboundedSender<String>,
) -> watch::Receiver<Option<bool>> {
    let mut st = state.lock().await;
    if let Some(ref rx) = st.catalog_refresh {
        if rx.borrow().is_none() {
            return rx.clone();
        }
    }
    let personal = st.cfg.worker_set().magic;
    let exe = st.cfg.opencode_exe.clone();
    let profile = st.profile.clone();
    let (wtx, wrx) = watch::channel(None);
    st.catalog_refresh = Some(wrx.clone());
    drop(st);

    let st_clone = state.clone();
    tokio::spawn(async move {
        let res = fetch_catalog(&exe, personal, false, &profile).await;
        let draining = match res {
            Ok(fresh) => {
                let mut st = st_clone.lock().await;
                if st.cfg.worker_set().magic != personal {
                    st.catalog_mode = None;
                } else {
                    st.cfg.catalog_error.clear();
                    let same = st.cfg.catalog.as_ref().is_some_and(|old| {
                        let mut a = old.clone();
                        let mut b = fresh.clone();
                        a.at = 0;
                        b.at = 0;
                        serde_json::to_string(&a).ok() == serde_json::to_string(&b).ok()
                    });
                    st.cfg.catalog = Some(fresh.clone());
                    let cache_path = st.cfg.catalog_file(personal);
                    if let Ok(json_str) = serde_json::to_string(&fresh) {
                        let _ = fs::write(&cache_path, json_str);
                    }
                    if !same && st.client_ready {
                        send_msg(
                            &tx,
                            &json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" }),
                        );
                    }
                }
                false
            }
            Err(e) => {
                let mut st = st_clone.lock().await;
                let first_line = e.message.lines().next().unwrap_or(&e.message);
                st.cfg.catalog_error = first_line.chars().take(200).collect();
                e.code == Some("WORKER_CONFIG_DRAINING")
            }
        };
        let mut st = st_clone.lock().await;
        st.catalog_refresh = None;
        let _ = wtx.send(Some(draining));
    });

    wrx
}

async fn demand_catalog(
    state: Arc<Mutex<ServerState>>,
    tx: mpsc::UnboundedSender<String>,
    dispatch: bool,
) -> Option<watch::Receiver<Option<bool>>> {
    let need_refresh = {
        let mut st = state.lock().await;
        // Listing the host's own MCP tools must not launch another OpenCode.
        // Only fetch its catalog for a named run after the nesting guard.
        if !dispatch && st.cfg.opencode_mcp.is_some() {
            return None;
        }
        let mode = st.cfg.worker_set().magic;
        if st.catalog_mode != Some(mode) {
            if st.catalog_mode.is_some() {
                st.cfg.catalog = None;
            }
            st.catalog_mode = Some(mode);
            true
        } else {
            false
        }
    };
    if need_refresh {
        Some(refresh_catalog(state, tx).await)
    } else {
        let st = state.lock().await;
        st.catalog_refresh.clone()
    }
}

pub(crate) async fn run_problem_async(
    state: Arc<Mutex<ServerState>>,
    tx: mpsc::UnboundedSender<String>,
    args: &mut Map<String, Value>,
    force_named: bool,
) -> Result<Option<WorkerEntry>, String> {
    let (resolved_worker, prev_runner_map, kind) = {
        let mut st = state.lock().await;
        let old = st.cfg.unmigrated();
        if !old.is_empty() {
            return Err(old);
        }
        let wrong = check_args(args);
        if !wrong.is_empty() {
            return Err(wrong);
        }
        let by = st.worker_above();
        if !by.is_empty() {
            return Err(format!(
                "This copy of the bridge was started by a worker ({by}), and a worker does not hand work to other workers. Do the task yourself, and say in your reply what should be given to another worker."
            ));
        }
        let named = force_named || !st.cfg.allow_any;
        let prev_worker_map: Option<String> = args
            .get("session")
            .and_then(Value::as_str)
            .and_then(|ses| st.previous_session(ses).and_then(|s| s.worker));
        let prev_runner_map: Option<WorkerRuns> = args
            .get("session")
            .and_then(Value::as_str)
            .and_then(|ses| st.session_runner(ses));

        let resolved_worker = if named {
            Some(use_worker(
                &mut st.cfg,
                args,
                |_| prev_worker_map.clone(),
                |_| prev_runner_map,
            )?)
        } else {
            None
        };

        // Split model#effort early so kind_of sees the clean model name.
        if let Some(m) = args
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            if m.contains('#')
                && args
                    .get("effort")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
            {
                if let Some((bm, be)) = m.split_once('#') {
                    args.insert("model".into(), Value::String(bm.to_string()));
                    args.insert("effort".into(), Value::String(be.to_string()));
                }
            }
        }

        let model = args
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string);
        let agent = args
            .get("agent")
            .and_then(Value::as_str)
            .map(str::to_string);
        let session = args
            .get("session")
            .and_then(Value::as_str)
            .map(str::to_string);
        let kind = st.cfg.kind_of(
            resolved_worker.as_ref(),
            model.as_deref(),
            agent.as_deref(),
            session.as_deref(),
            |_| prev_runner_map,
        );
        (resolved_worker, prev_runner_map, kind)
    };

    if kind == WorkerRuns::OpenCode {
        let rx_opt = demand_catalog(state.clone(), tx.clone(), true).await;
        let has_catalog = state.lock().await.cfg.catalog.is_some();
        if !has_catalog {
            if let Some(rx) = rx_opt {
                let _ = tokio::time::timeout(Duration::from_secs(10), wait_refresh(rx)).await;
            }
        }
    }

    let (mut bad, should_refresh, personal, profile, resolved_model, cached_free) = {
        let mut st = state.lock().await;
        let err = validate_args(&mut st.cfg, args, resolved_worker.as_ref(), |_| {
            prev_runner_map
        });
        let personal = st.cfg.worker_set().magic;
        let stale = st
            .cfg
            .catalog
            .as_ref()
            .is_some_and(|c| now_ms().saturating_sub(c.at) > 10_000);
        let should_refresh =
            kind == WorkerRuns::OpenCode && !err.is_empty() && (stale || !personal);
        let model = args.get("model").and_then(Value::as_str);
        let agent = args.get("agent").and_then(Value::as_str);
        let session = args.get("session").and_then(Value::as_str);
        let allow_edits = args
            .get("allow_edits")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let rmod = st.cfg.resolve_model(
            resolved_worker.as_ref(),
            model,
            agent,
            session,
            allow_edits,
            |_| prev_runner_map,
        );
        let cfree = st.cfg.find_model(&rmod).map(|m| m.free);
        (
            err,
            should_refresh,
            personal,
            st.profile.clone(),
            rmod,
            cfree,
        )
    };

    if should_refresh {
        let rx = refresh_catalog(state.clone(), tx).await;
        let draining = wait_refresh(rx).await;
        if draining {
            bad.clear();
        } else {
            let mut st = state.lock().await;
            bad = validate_args(&mut st.cfg, args, resolved_worker.as_ref(), |_| {
                prev_runner_map
            });
        }
    }

    if kind == WorkerRuns::OpenCode && bad.starts_with("unknown model") && !personal {
        let cwd = args
            .get("directory")
            .and_then(Value::as_str)
            .map(|d| resolve_path(Path::new(d)))
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        match profile
            .acquire(AcquireOptions {
                wait_for_config: false,
                ..Default::default()
            })
            .await
        {
            Ok(lease) => {
                if let Ok(fix) = missing_sign_in(
                    &profile,
                    lease.svc.as_ref(),
                    &resolved_model,
                    &cwd,
                    None,
                    cached_free,
                    Some(&lease),
                )
                .await
                {
                    if !fix.is_empty() {
                        bad = fix;
                    }
                }
                lease.release();
            }
            Err(e) if e.code == Some("WORKER_CONFIG_DRAINING") => {
                bad.clear();
            }
            Err(_) => {}
        }
    }

    if !bad.is_empty() {
        return Err(match resolved_worker {
            Some(ref w) => format!("worker \"{}\": {bad}", w.name),
            None => bad,
        });
    }

    if kind == WorkerRuns::Antigravity || kind == WorkerRuns::OpenCode {
        return Ok(resolved_worker);
    }
    let allow_edits = args
        .get("allow_edits")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let quota_writer = {
        let st = state.lock().await;
        st.quota_writer.clone()
    };
    quota_writer.flush().await;
    let mut st = state.lock().await;
    let qp = st.cfg.quota_problem(kind, allow_edits, None);
    if !qp.is_empty() {
        return Err(qp);
    }
    Ok(resolved_worker)
}

async fn list_text_async(state: Arc<Mutex<ServerState>>) -> String {
    let (exe, profile, personal, external_only, running_sessions, all_ended) = {
        let mut st = state.lock().await;
        let now = now_ms();
        let shared: Vec<JobState> = st
            .store
            .shared_states(now)
            .into_iter()
            .filter(|s| !st.jobs.contains_key(&s.id))
            .collect();
        let mut combined = shared.clone();
        combined.extend(st.jobs.values().map(|j| j.state.clone()));
        let pending = st.store.pending_states(&combined);
        let running: HashSet<String> = pending
            .iter()
            .filter(|s| !s.session.is_empty())
            .map(|s| s.session.clone())
            .collect();
        let ended: Vec<JobState> = combined
            .into_iter()
            .filter(|s| !s.is_pending() && !s.session.is_empty())
            .collect();
        (
            st.cfg.opencode_exe.clone(),
            st.profile.clone(),
            st.cfg.worker_set().magic,
            st.cfg.opencode_mcp.is_some(),
            running,
            ended,
        )
    };

    let oc_path = Path::new(&exe);
    let busy_lines = if external_only || (!oc_path.exists() && oc_path.is_absolute()) {
        Vec::new()
    } else {
        let mode = if personal {
            OcMode::Owner
        } else {
            OcMode::Worker
        };
        match active_sessions(&exe, &mode, &profile).await {
            None => vec!["Sessions still busy: OpenCode could not be asked.".into()],
            Some(active) => {
                let left: HashSet<String> = active
                    .into_iter()
                    .filter(|id| !running_sessions.contains(id))
                    .collect();
                let mut owners: HashMap<String, JobState> = HashMap::new();
                for s in all_ended {
                    if !left.contains(&s.session) {
                        continue;
                    }
                    if owners
                        .get(&s.session)
                        .is_none_or(|prev| s.started > prev.started)
                    {
                        owners.insert(s.session.clone(), s);
                    }
                }
                if owners.is_empty() {
                    vec!["Sessions still busy without a job: none.".into()]
                } else {
                    let now = now_ms();
                    let mut out = vec![
                        "Sessions still busy without a job (a tool of the ended job may still run; `cancel` on that job interrupts it):".into(),
                    ];
                    for (ses, s) in owners {
                        let ago = s
                            .finished
                            .map(|f| format!(" {} ago", secs(now.saturating_sub(f) as i64)))
                            .unwrap_or_default();
                        out.push(format!("{ses} · {} {}{ago}", s.id, s.status));
                    }
                    out
                }
            }
        }
    };

    let mut st = state.lock().await;
    st.list_text_with_busy(busy_lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::WorkerEntry;

    #[test]
    fn task_description_rewrites_opening() {
        let cfg = Config::from_env();
        let mut cfg = cfg;
        cfg.allow_any = false;
        let run = build_run_tool(&mut cfg);
        let desc = run["description"].as_str().unwrap();
        let rewritten = task_description(desc);
        assert!(rewritten.starts_with(
            "Hands a task to a worker (another model working on its own) as a background task:"
        ));
        assert!(rewritten.contains("The workers are the ones the user set up"));
        assert!(!rewritten.contains("pass every id to it as `jobs`"));
    }

    #[test]
    fn build_worker_tool_matches_schema_and_descriptions() {
        let dir = tempfile::tempdir().unwrap();
        let wf = dir.path().join("workers.json");
        fs::write(
            &wf,
            r#"{
                "default": "agy-pro",
                "workers": {
                    "agy-pro": { "runs": "antigravity", "model": "gemini-4-hydrogen", "effort": "high", "description": "Fast coder." },
                    "cc-rev": { "runs": "claude", "model": "opus", "readOnly": true, "description": "Reviewer." }
                }
            }"#,
        )
        .unwrap();
        let mut cfg = Config::from_env();
        cfg.allow_any = false;
        cfg.workers_file = wf;
        cfg.quota_file = dir.path().join("no-quota.json");
        cfg.max_concurrent = 5;
        cfg.local_concurrent = 6;

        let tool = build_worker_tool(&mut cfg);
        assert_eq!(tool["name"], "run");
        assert!(tool["description"]
            .as_str()
            .unwrap()
            .contains("At most 5 jobs run at once on this machine and 6 per local model"));
        assert_eq!(
            tool["inputSchema"]["properties"]["worker"]["enum"],
            json!(["agy-pro", "cc-rev"])
        );
        let wdesc = tool["inputSchema"]["properties"]["worker"]["description"]
            .as_str()
            .unwrap();
        assert!(wdesc.contains("Which worker does the job (default agy-pro)."));
        assert!(wdesc.contains("agy-pro (Antigravity CLI on gemini-4-hydrogen, uses the Antigravity plan, effort high, the default): Fast coder."));
        assert!(wdesc.contains(
            "cc-rev (Claude Code opus, uses the Claude plan, read-only, context 1M): Reviewer."
        ));
        assert_eq!(tool["inputSchema"]["required"], json!(["prompt"]));
    }

    #[test]
    fn worker_line_for_all_four_runners() {
        let cfg = Config::from_env();
        let quotas = workers_core::quota::WorkerQuotas::default();
        let w = WorkerEntry {
            name: "cx".into(),
            runs: WorkerRuns::Codex,
            read_only: true,
            description: "Codex worker".into(),
            model: "gpt-test-unit".into(),
            effort: "high".into(),
            agent: String::new(),
            instructions: String::new(),
            network: false,
            max_context: None,
        };
        let line = cfg.worker_line(&w, false, &quotas);
        assert_eq!(
            line,
            "cx (Codex CLI on gpt-test-unit, not the Claude plan, can generate images, effort high, read-only, can use the network and the user's GitHub sign-in (push, post) in edit jobs: say in the task when it must not): Codex worker"
        );
    }

    fn test_server(
        dir: &Path,
        base_inst: tokio::time::Instant,
        base_wall: u64,
        group_ms: u64,
    ) -> Arc<Mutex<ServerState>> {
        let state_dir = dir.join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let mut cfg = Config::from_env();
        cfg.state_dir = state_dir;
        cfg.workers_home = dir.to_path_buf();
        cfg.workers_file = dir.join("workers.json");
        cfg.quota_file = dir.join("quota.json");
        cfg.wait_env = Some(50.0);
        cfg.group_ms = group_ms;
        cfg.progress_ms = 20_000;
        let mut st = ServerState::new(cfg);
        st.clock_anchor = Some((base_inst, base_wall));
        Arc::new(Mutex::new(st))
    }

    fn make_job_state(st: &ServerState, id: &str, status: &str) -> JobState {
        let now = st.now_ms();
        JobState {
            id: id.into(),
            owner: st.store.pid,
            instance: Some(st.store.instance.clone()),
            status: status.into(),
            started: now,
            running: if status == "running" { Some(now) } else { None },
            finished: None,
            last_event: Some(now),
            directory: st.cfg.state_dir.display().to_string(),
            session: format!("ses_{id}"),
            timeout_ms: 60_000,
            idle_ms: 30_000,
            tool_idle_ms: Some(30_000),
            last_tool: String::new(),
            files: Vec::new(),
            reply: String::new(),
            ok: false,
            log: st.store.log_path(id).to_string_lossy().into_owned(),
            label: None,
            worker: Some("w".into()),
            model: "fake/model".into(),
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
            extra: Map::new(),
        }
    }

    fn insert_pending_job(st: &mut ServerState, id: &str, status: &str) {
        let js = make_job_state(st, id, status);
        st.store.save_state(&js);
        st.jobs.insert(
            id.into(),
            ActiveJob {
                state: js,
                cancelled: false,
                tree_kill_requested: false,
                cancel_tx: None,
                steer_tx: None,
                done_notify: Arc::new(Notify::new()),
            },
        );
    }

    fn spawn_result_call(
        state: Arc<Mutex<ServerState>>,
        req_id: u64,
        args: Value,
    ) -> (tokio::task::JoinHandle<()>, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let map = args.as_object().cloned().unwrap_or_default();
        let handle = tokio::spawn(async move {
            handle_result(state, &tx, false, false, &json!(req_id), &map, None).await;
        });
        (handle, rx)
    }

    fn parse_reply(raw: &str) -> (String, bool) {
        let v: Value = serde_json::from_str(raw).unwrap();
        let res = &v["result"];
        let text = res["content"][0]["text"].as_str().unwrap_or("").to_string();
        let is_err = res["isError"].as_bool().unwrap_or(false);
        (text, is_err)
    }

    async fn settle() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn result_groups_routine_successes_and_returns_when_last_pending_ends() {
        let dir = tempfile::tempdir().unwrap();
        let base_inst = tokio::time::Instant::now();
        let state = test_server(dir.path(), base_inst, 1_700_000_000_000, 5_000);
        {
            let mut st = state.lock().await;
            insert_pending_job(&mut st, "job_t_1", "running");
            insert_pending_job(&mut st, "job_t_2", "running");
        }

        let (handle, mut rx) =
            spawn_result_call(state.clone(), 1, json!({ "jobs": ["job_t_1", "job_t_2"] }));
        settle().await;

        tokio::time::advance(Duration::from_millis(1_000)).await;
        {
            let mut st = state.lock().await;
            finish_job(&mut st, "job_t_1", "done", "answer one".into(), true);
        }
        settle().await;
        assert!(
            rx.try_recv().is_err(),
            "routine success must be held while job_t_2 runs"
        );

        // Still held partway through the 5 s window, and not marked delivered yet.
        tokio::time::advance(Duration::from_millis(1_500)).await;
        settle().await;
        assert!(rx.try_recv().is_err());
        assert!(!state.lock().await.store.delivered.contains("job_t_1"));

        // Second job finishes at t = 2500 ms -> no pending jobs left -> return immediately.
        {
            let mut st = state.lock().await;
            finish_job(&mut st, "job_t_2", "done", "answer two".into(), true);
        }
        settle().await;
        let raw = rx
            .try_recv()
            .expect("must return immediately once last job ends");
        handle.await.unwrap();
        assert_eq!(base_inst.elapsed(), Duration::from_millis(2_500));

        let (text, is_err) = parse_reply(&raw);
        assert!(!is_err);
        assert!(text.contains("## job_t_1 · done\nanswer one"), "{text}");
        assert!(text.contains("## job_t_2 · done\nanswer two"), "{text}");
        assert!(text.ends_with("All done."), "{text}");
    }

    #[tokio::test(start_paused = true)]
    async fn result_group_window_is_bounded_and_never_extends_or_repeats() {
        let dir = tempfile::tempdir().unwrap();
        let base_inst = tokio::time::Instant::now();
        let state = test_server(dir.path(), base_inst, 1_700_000_000_000, 5_000);
        {
            let mut st = state.lock().await;
            insert_pending_job(&mut st, "job_t_1", "running");
            insert_pending_job(&mut st, "job_t_2", "running");
            insert_pending_job(&mut st, "job_t_3", "running");
        }

        let (handle, mut rx) = spawn_result_call(
            state.clone(),
            1,
            json!({ "jobs": ["job_t_1", "job_t_2", "job_t_3"] }),
        );
        settle().await;

        // First routine success at t = 1000 ms sets deadline to t = 6000 ms.
        tokio::time::advance(Duration::from_millis(1_000)).await;
        {
            let mut st = state.lock().await;
            finish_job(&mut st, "job_t_1", "done", "one".into(), true);
        }
        settle().await;
        assert!(rx.try_recv().is_err());

        // Second routine success at t = 3500 ms must NOT slide the window to t = 8500 ms.
        tokio::time::advance(Duration::from_millis(2_500)).await;
        {
            let mut st = state.lock().await;
            finish_job(&mut st, "job_t_2", "done", "two".into(), true);
        }
        settle().await;
        assert!(rx.try_recv().is_err());

        tokio::time::advance(Duration::from_millis(2_499)).await;
        settle().await;
        assert!(rx.try_recv().is_err(), "still 1 ms before group deadline");

        tokio::time::advance(Duration::from_millis(1)).await;
        settle().await;
        let raw = rx.try_recv().expect("must return at t = 6000 ms");
        handle.await.unwrap();
        assert_eq!(base_inst.elapsed(), Duration::from_millis(6_000));

        let (text, _) = parse_reply(&raw);
        assert!(text.contains("## job_t_1 · done\none"), "{text}");
        assert!(text.contains("## job_t_2 · done\ntwo"), "{text}");
        assert!(text.contains("1 still running."), "{text}");

        // Next call must not repeat job_t_1 or job_t_2, and must return immediately when job_t_3 ends.
        let (handle2, mut rx2) = spawn_result_call(
            state.clone(),
            2,
            json!({ "jobs": ["job_t_1", "job_t_2", "job_t_3"] }),
        );
        settle().await;
        assert!(rx2.try_recv().is_err());

        tokio::time::advance(Duration::from_millis(3_000)).await;
        {
            let mut st = state.lock().await;
            finish_job(&mut st, "job_t_3", "done", "three".into(), true);
        }
        settle().await;
        let raw2 = rx2.try_recv().expect("last job ends -> immediate return");
        handle2.await.unwrap();
        assert_eq!(base_inst.elapsed(), Duration::from_millis(9_000));

        let (text2, _) = parse_reply(&raw2);
        assert!(!text2.contains("## job_t_1"), "{text2}");
        assert!(!text2.contains("## job_t_2"), "{text2}");
        assert!(
            text2.contains("job_t_1: done, reply already returned"),
            "{text2}"
        );
        assert!(
            text2.contains("job_t_2: done, reply already returned"),
            "{text2}"
        );
        assert!(text2.contains("## job_t_3 · done\nthree"), "{text2}");
        assert!(text2.ends_with("All done."), "{text2}");
    }

    #[tokio::test(start_paused = true)]
    async fn result_never_holds_single_job_or_when_no_other_awaited_job_runs() {
        let dir = tempfile::tempdir().unwrap();
        let base_inst = tokio::time::Instant::now();
        let state = test_server(dir.path(), base_inst, 1_700_000_000_000, 5_000);
        {
            let mut st = state.lock().await;
            insert_pending_job(&mut st, "job_t_1", "running");
            insert_pending_job(&mut st, "job_t_2", "running");
        }

        // Single job is never held even though another unrelated job runs.
        let (handle, mut rx) = spawn_result_call(state.clone(), 1, json!({ "job": "job_t_1" }));
        settle().await;
        tokio::time::advance(Duration::from_millis(1_000)).await;
        {
            let mut st = state.lock().await;
            finish_job(&mut st, "job_t_1", "done", "solo".into(), true);
        }
        settle().await;
        let raw = rx.try_recv().expect("single job returns immediately");
        handle.await.unwrap();
        assert_eq!(base_inst.elapsed(), Duration::from_millis(1_000));
        let (text, is_err) = parse_reply(&raw);
        assert!(!is_err);
        assert_eq!(text, "solo");

        // Multi-job call with job_t_1 already delivered and only job_t_2 pending returns at once.
        state.lock().await.store.delivered.insert("job_t_1".into());
        let (handle2, mut rx2) =
            spawn_result_call(state.clone(), 2, json!({ "jobs": ["job_t_1", "job_t_2"] }));
        settle().await;
        tokio::time::advance(Duration::from_millis(500)).await;
        {
            let mut st = state.lock().await;
            finish_job(&mut st, "job_t_2", "done", "final".into(), true);
        }
        settle().await;
        let raw2 = rx2
            .try_recv()
            .expect("no other awaited job runs -> immediate return");
        handle2.await.unwrap();
        assert_eq!(base_inst.elapsed(), Duration::from_millis(1_500));
        let (text2, _) = parse_reply(&raw2);
        assert!(text2.contains("## job_t_2 · done\nfinal"), "{text2}");
        assert!(text2.ends_with("All done."), "{text2}");
    }

    #[tokio::test(start_paused = true)]
    async fn result_delivers_urgent_states_immediately_with_gathered_routine_reports() {
        for (idx, (status, ok)) in [
            ("failed", false),
            ("timeout", false),
            ("cancelled", false),
            ("done", false),
        ]
        .into_iter()
        .enumerate()
        {
            let dir = tempfile::tempdir().unwrap();
            let base_inst = tokio::time::Instant::now();
            let state = test_server(dir.path(), base_inst, 1_700_000_000_000, 5_000);
            {
                let mut st = state.lock().await;
                insert_pending_job(&mut st, "job_t_1", "running");
                insert_pending_job(&mut st, "job_t_2", "running");
                insert_pending_job(&mut st, "job_t_3", "running");
            }

            let (handle, mut rx) = spawn_result_call(
                state.clone(),
                (idx as u64) + 1,
                json!({ "jobs": ["job_t_1", "job_t_2", "job_t_3"] }),
            );
            settle().await;

            // Gather a routine success first.
            tokio::time::advance(Duration::from_millis(1_000)).await;
            {
                let mut st = state.lock().await;
                finish_job(&mut st, "job_t_1", "done", "routine ok".into(), true);
            }
            settle().await;
            assert!(
                rx.try_recv().is_err(),
                "routine report held before urgent event"
            );

            // Urgent completion arrives at t = 1500 ms while job_t_3 is still running.
            tokio::time::advance(Duration::from_millis(500)).await;
            {
                let mut st = state.lock().await;
                finish_job(&mut st, "job_t_2", status, format!("urgent {status}"), ok);
            }
            settle().await;
            let raw = rx
                .try_recv()
                .unwrap_or_else(|_| panic!("status {status} (ok={ok}) must return immediately"));
            handle.await.unwrap();
            assert_eq!(base_inst.elapsed(), Duration::from_millis(1_500));

            let (text, _) = parse_reply(&raw);
            assert!(text.contains("## job_t_1 · done\nroutine ok"), "{text}");
            assert!(
                text.contains(&format!("## job_t_2 · {status}\nurgent {status}")),
                "{text}"
            );
            assert!(text.contains("1 still running."), "{text}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn result_delivers_lost_job_immediately_with_gathered_routine_report() {
        let dir = tempfile::tempdir().unwrap();
        let base_inst = tokio::time::Instant::now();
        let state = test_server(dir.path(), base_inst, 1_700_000_000_000, 5_000);
        {
            let mut st = state.lock().await;
            insert_pending_job(&mut st, "job_t_1", "running");
            insert_pending_job(&mut st, "job_t_3", "running");
            // Foreign running job owned by live PID with matching/empty instance so it stays pending at first.
            let mut foreign = make_job_state(&st, "job_t_2", "running");
            foreign.instance = None;
            st.store.save_state(&foreign);
        }

        let (handle, mut rx) = spawn_result_call(
            state.clone(),
            1,
            json!({ "jobs": ["job_t_1", "job_t_2", "job_t_3"] }),
        );
        settle().await;

        // Routine job finishes at t = 1000 ms -> held.
        tokio::time::advance(Duration::from_millis(1_000)).await;
        {
            let mut st = state.lock().await;
            finish_job(&mut st, "job_t_1", "done", "gathered".into(), true);
        }
        settle().await;
        assert!(rx.try_recv().is_err());

        // At t = 1500 ms, foreign job's owner instance becomes stale/gone -> reconciled as "lost".
        tokio::time::advance(Duration::from_millis(500)).await;
        {
            let st = state.lock().await;
            let mut foreign = make_job_state(&st, "job_t_2", "running");
            foreign.instance = Some("dead-owner-instance".into());
            st.store.save_state(&foreign);
        }
        // Foreign disk state is picked up within one poll tick (<= 250 ms), long before the 5 s window.
        tokio::time::advance(Duration::from_millis(250)).await;
        settle().await;
        let raw = rx
            .try_recv()
            .expect("lost job must break grouping window immediately");
        handle.await.unwrap();
        assert!(
            base_inst.elapsed() <= Duration::from_millis(1_750),
            "elapsed {:?}",
            base_inst.elapsed()
        );

        let (text, _) = parse_reply(&raw);
        assert!(text.contains("## job_t_1 · done\ngathered"), "{text}");
        assert!(text.contains("## job_t_2 · lost"), "{text}");
        assert!(text.contains("1 still running."), "{text}");
    }

    #[tokio::test(start_paused = true)]
    async fn result_never_delays_past_wait_limit_and_wait_zero_returns_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let base_inst = tokio::time::Instant::now();
        let state = test_server(dir.path(), base_inst, 1_700_000_000_000, 5_000);
        {
            let mut st = state.lock().await;
            insert_pending_job(&mut st, "job_t_1", "running");
            insert_pending_job(&mut st, "job_t_2", "running");
        }

        // Caller wait_seconds = 2; job_t_1 ends at 1.5 s; group_ms = 5 s -> must still return at 2.0 s.
        let (handle, mut rx) = spawn_result_call(
            state.clone(),
            1,
            json!({ "jobs": ["job_t_1", "job_t_2"], "wait_seconds": 2 }),
        );
        settle().await;
        tokio::time::advance(Duration::from_millis(1_500)).await;
        {
            let mut st = state.lock().await;
            finish_job(&mut st, "job_t_1", "done", "capped".into(), true);
        }
        settle().await;
        assert!(rx.try_recv().is_err());

        tokio::time::advance(Duration::from_millis(499)).await;
        settle().await;
        assert!(rx.try_recv().is_err());

        tokio::time::advance(Duration::from_millis(1)).await;
        settle().await;
        let raw = rx
            .try_recv()
            .expect("must return at caller's 2 s wait limit");
        handle.await.unwrap();
        assert_eq!(base_inst.elapsed(), Duration::from_millis(2_000));
        let (text, _) = parse_reply(&raw);
        assert!(text.contains("## job_t_1 · done\ncapped"), "{text}");
        assert!(text.contains("1 still running."), "{text}");

        // wait_seconds: 0 must return a freshly finished routine job at once without holding.
        {
            let mut st = state.lock().await;
            insert_pending_job(&mut st, "job_t_3", "running");
            insert_pending_job(&mut st, "job_t_4", "running");
            finish_job(&mut st, "job_t_3", "done", "instant peek".into(), true);
        }
        let before = base_inst.elapsed();
        let (handle2, mut rx2) = spawn_result_call(
            state.clone(),
            2,
            json!({ "jobs": ["job_t_3", "job_t_4"], "wait_seconds": 0 }),
        );
        settle().await;
        let raw2 = rx2.try_recv().expect("wait_seconds: 0 must answer at once");
        handle2.await.unwrap();
        assert_eq!(base_inst.elapsed(), before);
        let (text2, _) = parse_reply(&raw2);
        assert!(text2.contains("## job_t_3 · done\ninstant peek"), "{text2}");
        assert!(text2.contains("1 still running."), "{text2}");
    }

    #[tokio::test(start_paused = true)]
    async fn result_cancelled_while_holding_preserves_report_for_next_call() {
        let dir = tempfile::tempdir().unwrap();
        let base_inst = tokio::time::Instant::now();
        let state = test_server(dir.path(), base_inst, 1_700_000_000_000, 5_000);
        {
            let mut st = state.lock().await;
            insert_pending_job(&mut st, "job_t_1", "running");
            insert_pending_job(&mut st, "job_t_2", "running");
        }

        let (handle1, mut rx1) =
            spawn_result_call(state.clone(), 1, json!({ "jobs": ["job_t_1", "job_t_2"] }));
        settle().await;

        tokio::time::advance(Duration::from_millis(1_000)).await;
        {
            let mut st = state.lock().await;
            finish_job(&mut st, "job_t_1", "done", "held report".into(), true);
        }
        settle().await;
        assert!(rx1.try_recv().is_err());

        // Caller cancels call 1 while job_t_1 is held.
        tokio::time::advance(Duration::from_millis(1_000)).await;
        {
            let mut st = state.lock().await;
            st.cancelled_calls.insert(id_key(&json!(1)));
            st.wait_notify.notify_waiters();
        }
        handle1.await.unwrap();
        assert!(rx1.try_recv().is_err(), "cancelled call must send no reply");
        {
            let st = state.lock().await;
            assert!(!st.store.delivered.contains("job_t_1"));
            assert!(!st.store.collected.contains("job_t_1"));
        }

        // Next call at t = 3000 ms only waits the remaining 3000 ms of job_t_1's window (until t = 6000 ms).
        tokio::time::advance(Duration::from_millis(1_000)).await;
        let (handle2, mut rx2) =
            spawn_result_call(state.clone(), 2, json!({ "jobs": ["job_t_1", "job_t_2"] }));
        settle().await;
        assert!(rx2.try_recv().is_err());

        tokio::time::advance(Duration::from_millis(2_999)).await;
        settle().await;
        assert!(rx2.try_recv().is_err());

        tokio::time::advance(Duration::from_millis(1)).await;
        settle().await;
        let raw2 = rx2.try_recv().expect("next call receives preserved report");
        handle2.await.unwrap();
        assert_eq!(base_inst.elapsed(), Duration::from_millis(6_000));
        let (text2, _) = parse_reply(&raw2);
        assert!(text2.contains("## job_t_1 · done\nheld report"), "{text2}");
        assert!(text2.contains("1 still running."), "{text2}");
    }

    #[tokio::test(start_paused = true)]
    async fn result_handover_across_bridges_preserves_held_reports_and_delivers_urgent_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let base_inst = tokio::time::Instant::now();
        let base_wall = 1_700_000_000_000;
        let bridge_a = test_server(dir.path(), base_inst, base_wall, 5_000);
        let bridge_b = test_server(dir.path(), base_inst, base_wall, 5_000);

        // Case 1: bridge_a holds routine job_t_1, then exits/hands over (cancelling job_t_2).
        // bridge_b calls result and immediately gets BOTH job_t_1 and job_t_2.
        {
            let mut st = bridge_a.lock().await;
            insert_pending_job(&mut st, "job_t_1", "running");
            insert_pending_job(&mut st, "job_t_2", "running");
        }
        let (handle_a, mut rx_a) = spawn_result_call(
            bridge_a.clone(),
            1,
            json!({ "jobs": ["job_t_1", "job_t_2"] }),
        );
        settle().await;
        tokio::time::advance(Duration::from_millis(1_000)).await;
        {
            let mut st = bridge_a.lock().await;
            finish_job(&mut st, "job_t_1", "done", "from bridge A".into(), true);
        }
        settle().await;
        assert!(rx_a.try_recv().is_err());

        // Handover at t = 2000 ms: bridge_a's call is dropped and job_t_2 is cancelled on shutdown.
        tokio::time::advance(Duration::from_millis(1_000)).await;
        {
            let mut st = bridge_a.lock().await;
            st.cancelled_calls.insert(id_key(&json!(1)));
            finish_job(
                &mut st,
                "job_t_2",
                "cancelled",
                "session closed on handover".into(),
                false,
            );
        }
        handle_a.await.unwrap();
        assert!(rx_a.try_recv().is_err());

        // bridge_b picks up at t = 2500 ms -> immediate delivery of both reports.
        tokio::time::advance(Duration::from_millis(500)).await;
        let (handle_b, mut rx_b) = spawn_result_call(
            bridge_b.clone(),
            1,
            json!({ "jobs": ["job_t_1", "job_t_2"] }),
        );
        settle().await;
        let raw_b = rx_b
            .try_recv()
            .expect("handover target gets held + cancelled at once");
        handle_b.await.unwrap();
        assert_eq!(base_inst.elapsed(), Duration::from_millis(2_500));
        let (text_b, _) = parse_reply(&raw_b);
        assert!(
            text_b.contains("## job_t_1 · done\nfrom bridge A"),
            "{text_b}"
        );
        assert!(
            text_b.contains("## job_t_2 · cancelled\nsession closed on handover"),
            "{text_b}"
        );
        assert!(text_b.ends_with("All done."), "{text_b}");

        // Case 2: bridge_b picks up after job_t_3's window already elapsed while job_t_4 still runs ->
        // must return job_t_3 immediately with zero extra wait.
        {
            let st_a = bridge_a.lock().await;
            let mut j3 = make_job_state(&st_a, "job_t_3", "done");
            j3.ok = true;
            j3.reply = "earlier routine".into();
            j3.finished = Some(st_a.now_ms()); // finished at t = 2500 ms
            st_a.store.save_state(&j3);

            let mut j4 = make_job_state(&st_a, "job_t_4", "running");
            j4.instance = None; // live on surviving owner
            st_a.store.save_state(&j4);
        }
        tokio::time::advance(Duration::from_millis(6_000)).await; // t = 8500 ms (> 2500 + 5000)
        let (handle_b2, mut rx_b2) = spawn_result_call(
            bridge_b.clone(),
            2,
            json!({ "jobs": ["job_t_3", "job_t_4"] }),
        );
        settle().await;
        let raw_b2 = rx_b2
            .try_recv()
            .expect("expired grouping window on handover returns immediately");
        handle_b2.await.unwrap();
        assert_eq!(base_inst.elapsed(), Duration::from_millis(8_500));
        let (text_b2, _) = parse_reply(&raw_b2);
        assert!(
            text_b2.contains("## job_t_3 · done\nearlier routine"),
            "{text_b2}"
        );
        assert!(text_b2.contains("1 still running."), "{text_b2}");
    }

    #[tokio::test(start_paused = true)]
    async fn result_delivers_questions_and_blockers_immediately_during_handover() {
        for urgent in [
            "Which database should I use?",
            "## Blocked\nThe build needs a license.",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let start = tokio::time::Instant::now();
            let first = test_server(dir.path(), start, 1_700_000_000_000, 5_000);
            let next = test_server(dir.path(), start, 1_700_000_000_000, 5_000);
            let args = json!({ "jobs": ["job_t_1", "job_t_2", "job_t_3"] });
            {
                let mut st = first.lock().await;
                for id in ["job_t_1", "job_t_2", "job_t_3"] {
                    insert_pending_job(&mut st, id, "running");
                }
                // A third job is genuinely still running on a surviving owner.
                // Otherwise the next bridge detects a lost job and wakes even without urgency.
                let mut pending = make_job_state(&st, "job_t_3", "running");
                pending.instance = None;
                st.store.save_state(&pending);
            }
            let (first_call, mut before) = spawn_result_call(first.clone(), 1, args.clone());
            settle().await;
            tokio::time::advance(Duration::from_millis(1_000)).await;
            {
                let mut st = first.lock().await;
                finish_job(
                    &mut st,
                    "job_t_1",
                    "done",
                    "Completed the work. No blockers.".into(),
                    true,
                );
            }
            settle().await;
            assert!(before.try_recv().is_err(), "routine report is held");

            // The original caller leaves while the routine report is held. Save the urgent
            // report with a successful transport status while no client waits for it.
            tokio::time::advance(Duration::from_millis(500)).await;
            {
                let mut st = first.lock().await;
                st.cancelled_calls.insert(id_key(&json!(1)));
                finish_job(&mut st, "job_t_2", "done", urgent.into(), true);
            }
            first_call.await.unwrap();
            assert!(
                before.try_recv().is_err(),
                "handover must not consume either report"
            );

            let (next_call, mut after) = spawn_result_call(next, 2, args);
            settle().await;
            let (text, _) = parse_reply(
                &after
                    .try_recv()
                    .expect("urgent reply must not wait during handover"),
            );
            next_call.await.unwrap();
            assert_eq!(start.elapsed(), Duration::from_millis(1_500));
            assert!(text.contains("Completed the work. No blockers."), "{text}");
            assert!(text.contains(urgent), "{text}");
            assert!(text.contains("1 still running."), "{text}");
        }
    }

    #[test]
    fn report_attention_recognizes_labels_without_making_every_outcome_urgent() {
        // What the runners add below every reply, here with a last tool that holds a `?`.
        const FOOTER: &str = "\n\n---\nsession: 0a1b (pass as `session` to continue this conversation) · 10 tok · reasoning 2 tok\nstats: 3 tool calls · total 5s · peak idle 1s · last tool Bash \"ls a?.rs\"\nmessages: 1 delivered, 0 pending";
        for reply in [
            "**Question:** Choose one.",
            "- **BLOCKER**: Need a key.",
            "I am blocked on a decision.",
            "Blocked: need a key",
            "Blocker: need a key",
            "Question: pick one",
            "Blocked - need a key",
            "Blocked – need a key",
            "Blocked — need a key",
            "Blocked. I need a key.",
            "**Blocked.** I need a key.",
            "1. Blocker: need a key",
            "2) Question: pick one",
            "1. **Blocked:** need a key",
            "Status: blocked",
            "**Status:** Blocked (license)",
            "> [!WARNING]\n> Blocked (license)",
            "## Blocked\nThe build needs a license.",
            "## Blocked",
            "Blocked: `LICENSE_KEY`",
            "Blocker: none of the tests can run",
            "Work so far.\n\n---\nBlocked: need a key",
            "Should I use `parse()`?",
            "_Which one?_",
            "Do you mean https://x.test/a?b=1 or the other?",
            "Hangisini kullanayım?",
            "用哪个？然后继续",
            "```\nnever closed\nBlocked: need a key",
        ] {
            assert!(needs_attention(reply), "{reply}");
            assert!(needs_attention(&format!("{reply}{FOOTER}")), "{reply}");
        }
        for reply in [
            "All done.",
            "Completed. No blockers.",
            "Unblocked the test.",
            "Fixed the question parser.",
            "Fixed it.\nquestion-parser: 3 tests\nblocked.rs is formatted",
            "Blockers: none",
            "Questions: none.",
            "**Blockers:** None",
            "Blockers (none)",
            "- Blocker: no blockers",
            "1. Blockers - none (all tests pass)",
            "## Blockers\n\n- None.",
            "Status: done",
            "Status: not blocked",
            "Used the `?` operator in parse().",
            "Used ``a ` ? b`` here.",
            "The `Blocked:` marker works.\n`Blocked:` is documented.",
            "Changed:\n```rust\nlet x = parse()? ;\n// Blocked: x\n```\nAll done.",
            "See https://x.test/a?b=1",
            "See [the page](https://x.test/a?b=1&c=2).",
        ] {
            assert!(!needs_attention(reply), "{reply}");
            assert!(!needs_attention(&format!("{reply}{FOOTER}")), "{reply}");
        }
    }

    #[test]
    fn the_tools_name_the_markers_only_while_reports_are_grouped() {
        let dir = tempfile::tempdir().unwrap();
        for (group_ms, named) in [(5_000, true), (0, false)] {
            let mut cfg = Config::from_env();
            cfg.state_dir = dir.path().to_path_buf();
            cfg.workers_file = dir.path().join("workers.json");
            cfg.quota_file = dir.path().join("quota.json");
            cfg.group_ms = group_ms;
            let result = result_tool(&cfg)["description"].to_string();
            let worker = build_worker_tool(&mut cfg);
            let open = build_open_tool(&mut cfg);
            for text in [
                result,
                worker["inputSchema"]["properties"]["prompt"]["description"].to_string(),
                open["inputSchema"]["properties"]["prompt"]["description"].to_string(),
            ] {
                for marker in ["`Question:`", "`Blocked:`", "`Blocker:`"] {
                    assert_eq!(text.contains(marker), named, "{marker} in {text}");
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_blocker_in_unknown_words_is_delayed_by_the_window_and_never_lost() {
        let dir = tempfile::tempdir().unwrap();
        let start = tokio::time::Instant::now();
        let state = test_server(dir.path(), start, 1_700_000_000_000, 5_000);
        {
            let mut st = state.lock().await;
            insert_pending_job(&mut st, "job_t_1", "running");
            insert_pending_job(&mut st, "job_t_2", "running");
        }
        let args = json!({ "jobs": ["job_t_1", "job_t_2"] });
        let (call, mut rx) = spawn_result_call(state.clone(), 1, args);
        settle().await;
        let missed = "I cannot continue without a key.";
        assert!(!needs_attention(missed));
        finish_job(
            &mut *state.lock().await,
            "job_t_1",
            "done",
            missed.into(),
            true,
        );
        settle().await;
        assert!(rx.try_recv().is_err(), "held like a routine report");
        call.await.unwrap();
        let (text, _) = parse_reply(&rx.try_recv().expect("returned when the window ends"));
        assert!(start.elapsed() <= Duration::from_millis(5_250));
        assert!(text.contains(missed), "{text}");
        assert!(text.contains("1 still running."), "{text}");
    }

    #[tokio::test(start_paused = true)]
    async fn result_previously_delivered_failure_does_not_prevent_grouping_remaining_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let base_inst = tokio::time::Instant::now();
        let state = test_server(dir.path(), base_inst, 1_700_000_000_000, 5_000);
        {
            let mut st = state.lock().await;
            insert_pending_job(&mut st, "job_t_1", "running");
            insert_pending_job(&mut st, "job_t_2", "running");
            insert_pending_job(&mut st, "job_t_3", "running");
            finish_job(&mut st, "job_t_1", "failed", "boom".into(), false);
        }

        // Call 1 delivers the failure immediately.
        let (h1, mut rx1) = spawn_result_call(
            state.clone(),
            1,
            json!({ "jobs": ["job_t_1", "job_t_2", "job_t_3"] }),
        );
        settle().await;
        let raw1 = rx1.try_recv().expect("failure returns immediately");
        h1.await.unwrap();
        assert!(parse_reply(&raw1).0.contains("## job_t_1 · failed\nboom"));

        // Call 2 waits for job_t_2 and job_t_3; already-delivered job_t_1 must not disable grouping.
        let (h2, mut rx2) = spawn_result_call(
            state.clone(),
            2,
            json!({ "jobs": ["job_t_1", "job_t_2", "job_t_3"] }),
        );
        settle().await;
        tokio::time::advance(Duration::from_millis(1_000)).await;
        {
            let mut st = state.lock().await;
            finish_job(&mut st, "job_t_2", "done", "second".into(), true);
        }
        settle().await;
        assert!(rx2.try_recv().is_err(), "job_t_2 must wait for job_t_3");

        tokio::time::advance(Duration::from_millis(1_000)).await;
        {
            let mut st = state.lock().await;
            finish_job(&mut st, "job_t_3", "done", "third".into(), true);
        }
        settle().await;
        let raw2 = rx2.try_recv().expect("both routine jobs return together");
        h2.await.unwrap();
        assert_eq!(base_inst.elapsed(), Duration::from_millis(2_000));
        let (text2, _) = parse_reply(&raw2);
        assert!(text2.contains("## job_t_2 · done\nsecond"), "{text2}");
        assert!(text2.contains("## job_t_3 · done\nthird"), "{text2}");
        assert!(text2.ends_with("All done."), "{text2}");
    }

    #[tokio::test(start_paused = true)]
    async fn result_group_ms_zero_disables_grouping() {
        let dir = tempfile::tempdir().unwrap();
        let base_inst = tokio::time::Instant::now();
        let state = test_server(dir.path(), base_inst, 1_700_000_000_000, 0);
        {
            let mut st = state.lock().await;
            insert_pending_job(&mut st, "job_t_1", "running");
            insert_pending_job(&mut st, "job_t_2", "running");
        }

        let (handle, mut rx) =
            spawn_result_call(state.clone(), 1, json!({ "jobs": ["job_t_1", "job_t_2"] }));
        settle().await;
        tokio::time::advance(Duration::from_millis(1_000)).await;
        {
            let mut st = state.lock().await;
            finish_job(&mut st, "job_t_1", "done", "immediate".into(), true);
        }
        settle().await;
        let raw = rx.try_recv().expect("group_ms = 0 must return at once");
        handle.await.unwrap();
        assert_eq!(base_inst.elapsed(), Duration::from_millis(1_000));
        assert!(parse_reply(&raw).0.contains("## job_t_1 · done\nimmediate"));
    }
}
