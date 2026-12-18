use crate::{
    catalog::fetch_catalog,
    config::{
        check_args, effective_max_context, format_tokens, implicit_workers,
        parse_max_context_input, read_worker, worker_settings, Config, WorkerEntry,
    },
    job::{start_job, JobArgs},
    mcp::{cancel_job, run_problem_async, ServerState},
    runner::{agy::agy_env, codex::codex_env},
    service::Profile,
};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::{
    env, fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{mpsc, Mutex},
};
use workers_core::{
    lock::{atomic_write_retry_checked, worker_target, LockError, WorkerFileLock},
    workers::{
        valid_cli_model, WorkerRuns, AGY_EFFORTS, CODEX_EFFORTS, WORKER_EFFORTS, WORKER_MODELS,
    },
};

const HELP: &str = "\
Usage: workers-bridge cli list | add | remove <name> | default <name> | test <name>

Run add in a terminal for guided setup, or supply a name and --runs:
  workers-bridge cli add reviewer --runs opencode --agent deepseek-flash
  workers-bridge cli add claude-review --runs claude --model sonnet --read-only
  workers-bridge cli add codex-review --runs codex --effort high
  workers-bridge cli add agy-review --runs antigravity --read-only

Add options: --agent, --model, --effort, --description, --instructions,
             --max-context, --read-only, --disabled, --network, --default
Test sends a short, read-only request to the worker and can use model quota.";

const KINDS: [&str; 4] = ["opencode", "claude", "codex", "antigravity"];
const VALUE_FLAGS: [&str; 7] = [
    "runs",
    "agent",
    "model",
    "effort",
    "description",
    "instructions",
    "max-context",
];
const TOGGLE_FLAGS: [&str; 5] = ["read-only", "disabled", "network", "default", "offer"];

fn titled(runs: &str) -> &'static str {
    match runs {
        "opencode" => "OpenCode agent",
        "claude" => "Claude Code",
        "codex" => "Codex",
        "antigravity" => "Antigravity CLI",
        _ => "",
    }
}

fn titled_runs(runs: WorkerRuns) -> &'static str {
    titled(runs.as_str())
}

fn is_tty() -> bool {
    if env::var("WORKERS_FORCE_TTY").ok().as_deref() == Some("1") {
        return true;
    }
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

fn is_js_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

pub async fn run_cli(args: &[String]) -> i32 {
    match run_cli_inner(args).await {
        Ok(()) => 0,
        Err(msg) => {
            eprintln!("{msg}");
            1
        }
    }
}

async fn run_cli_inner(args: &[String]) -> Result<(), String> {
    let command = args.first().map(String::as_str).unwrap_or("");
    let rest = if args.len() > 1 { &args[1..] } else { &[] };
    if matches!(command, "--help" | "-h" | "help") {
        println!("{HELP}");
        return Ok(());
    }
    if command == "add" {
        return cmd_add(rest).await;
    }
    if command == "list" && rest.is_empty() {
        return cmd_list();
    }
    if !matches!(command, "remove" | "default" | "test") || rest.len() != 1 {
        return Err(HELP.to_string());
    }
    let name = &rest[0];
    if command == "test" {
        return cmd_test(name).await;
    }
    let cfg = Config::from_env();
    edit_workers(&cfg, |raw, _saved| {
        let workers = raw
            .get_mut("workers")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| format!("Unknown worker {name}."))?;
        if !workers.contains_key(name) {
            return Err(format!("Unknown worker {name}."));
        }
        if command == "default" {
            let entry = workers.get(name).and_then(|v| read_worker(name, v, false));
            if entry.is_none() {
                return Err("Choose an enabled, valid worker as the default.".into());
            }
            raw.as_object_mut()
                .expect("root object")
                .insert("default".into(), Value::String(name.clone()));
        } else {
            workers.shift_remove(name);
            let root = raw.as_object_mut().expect("root object");
            if root.get("default").and_then(Value::as_str) == Some(name.as_str()) {
                root.shift_remove("default");
            }
        }
        Ok(())
    })?;
    if command == "default" {
        println!("Default worker: {name}");
    } else {
        println!("Removed {name}.");
    }
    Ok(())
}

// ---- Ordered key-value map for raw JSON member preservation ----

#[derive(Debug, Clone, Default)]
struct RawMembers {
    entries: Vec<(String, String)>,
}

impl RawMembers {
    fn get(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn set(&mut self, key: impl Into<String>, value: impl Into<String>) {
        let key = key.into();
        let value = value.into();
        if let Some((_, existing)) = self.entries.iter_mut().find(|(k, _)| k == &key) {
            *existing = value;
        } else {
            self.entries.push((key, value));
        }
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Ports `worker-config-edit.mjs:memberText`.
/// Input is validated with `serde_json::from_str` first. Indexes only the top-level
/// member values so editing one field never re-encodes another field's numeric tokens.
fn member_text(text: &str) -> RawMembers {
    let mut fields = RawMembers::default();
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut depth: i32 = 0;
    let mut key: Option<String> = None;
    let mut start: usize = 0;

    while i < len {
        let b = bytes[i];
        if b == b'"' {
            let tok_start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            if depth == 1 && key.is_none() {
                if let Ok(decoded) = serde_json::from_str::<String>(&text[tok_start..i]) {
                    key = Some(decoded);
                }
            }
            continue;
        }
        match b {
            b'{' | b'[' => {
                depth += 1;
            }
            b'}' | b']' => {
                if depth == 1 && b == b'}' {
                    if let Some(k) = key.take() {
                        fields.set(k, text[start..i].trim().to_string());
                    }
                }
                depth -= 1;
            }
            b':' => {
                if depth == 1 {
                    start = i + 1;
                }
            }
            b',' if depth == 1 => {
                if let Some(k) = key.take() {
                    fields.set(k, text[start..i].trim().to_string());
                }
            }
            _ => {}
        }
        i += 1;
    }
    fields
}

/// Ports `worker-config-edit.mjs:renderMembers`.
fn render_members(fields: &RawMembers, indent: usize) -> String {
    if fields.is_empty() {
        return "{}".into();
    }
    let prefix = " ".repeat(indent);
    let mut lines = Vec::with_capacity(fields.entries.len());
    for (k, raw) in &fields.entries {
        let key_json = serde_json::to_string(k).expect("valid JSON string key");
        lines.push(format!("{prefix}  {key_json}: {raw}"));
    }
    format!("{{\n{}\n{prefix}}}", lines.join(",\n"))
}

/// Ports `worker-config-edit.mjs:patchMembers`.
fn patch_members(
    fields: &RawMembers,
    before: &Map<String, Value>,
    after: &Map<String, Value>,
) -> RawMembers {
    let mut next = RawMembers::default();
    for (k, v) in after {
        let raw = if let (Some(existing_raw), Some(prev)) = (fields.get(k), before.get(k)) {
            if prev == v {
                existing_raw.to_string()
            } else {
                serde_json::to_string(v).expect("serializable JSON value")
            }
        } else {
            serde_json::to_string(v).expect("serializable JSON value")
        };
        next.set(k.clone(), raw);
    }
    next
}

// ---- Reading & editing workers.json ----

fn worker_text(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn configuration(path: &Path) -> Result<Option<(Value, String)>, String> {
    let Some(text) = worker_text(path)? else {
        return Ok(None);
    };
    let mut raw: Value = serde_json::from_str(&text)
        .map_err(|e| format!("Invalid JSON in {}: {e}", path.display()))?;
    let valid = raw.is_object() && raw.get("workers").is_none_or(Value::is_object);
    if !valid {
        return Err(format!(
            "Expected a JSON object with a workers object in {}.",
            path.display()
        ));
    }
    let obj = raw.as_object_mut().expect("root object");
    if !obj.contains_key("workers") {
        obj.insert("workers".into(), Value::Object(Map::new()));
    }
    Ok(Some((raw, text)))
}

fn implicit_workers_from_disk(cfg: &Config) -> Result<Value, String> {
    let legacy = match worker_text(&cfg.legacy_workers_file)? {
        Some(text) => serde_json::from_str::<Value>(&text)
            .map_err(|e| format!("Invalid JSON in {}: {e}", cfg.legacy_workers_file.display()))?,
        None => Value::Object(Map::new()),
    };
    Ok(implicit_workers(&cfg.default_agent, &legacy))
}

fn initial_document(cfg: &Config) -> Result<(Value, RawMembers), String> {
    let legacy_text = worker_text(&cfg.legacy_workers_file)?;
    let legacy: Value = match legacy_text.as_deref() {
        Some(t) => serde_json::from_str(t)
            .map_err(|e| format!("Invalid JSON in {}: {e}", cfg.legacy_workers_file.display()))?,
        None => Value::Object(Map::new()),
    };
    let mut raw = implicit_workers(&cfg.default_agent, &legacy);
    let legacy_outer = member_text(legacy_text.as_deref().unwrap_or("{}"));
    let sources = member_text(legacy_outer.get("workers").unwrap_or("{}"));
    let mut fields = RawMembers::default();
    if let Some(def_val) = raw.get("workers").and_then(|w| w.get(&cfg.default_agent)) {
        fields.set(
            cfg.default_agent.clone(),
            serde_json::to_string(def_val).expect("serializable"),
        );
    }
    if let Some(legacy_workers) = legacy.get("workers").and_then(Value::as_object) {
        let raw_workers = raw
            .get_mut("workers")
            .and_then(Value::as_object_mut)
            .expect("workers object");
        for (name, value) in legacy_workers {
            let mut dest = name.clone();
            if name == &cfg.default_agent {
                let mut n = 1usize;
                loop {
                    dest = if n == 1 {
                        format!("{name}-legacy")
                    } else {
                        format!("{name}-legacy-{n}")
                    };
                    if !raw_workers.contains_key(&dest) {
                        break;
                    }
                    n += 1;
                }
                let next_val = if let Some(obj) = value.as_object() {
                    let mut cloned = obj.clone();
                    cloned.insert("runs".into(), Value::String("claude".into()));
                    Value::Object(cloned)
                } else {
                    value.clone()
                };
                raw_workers.insert(dest.clone(), next_val);
            }
            let Some(source) = sources.get(name) else {
                continue;
            };
            if value.is_object() {
                let mut entry = member_text(source);
                entry.set("runs", "\"claude\"");
                fields.set(dest, render_members(&entry, 4));
            } else {
                fields.set(dest, source.to_string());
            }
        }
    }
    Ok((raw, fields))
}

fn format_lock_error(err: LockError, target: &Path) -> String {
    let lock_path = format!("{}.lock", target.display());
    match err {
        LockError::WorkerBusy { writer, pid } => format!(
            "Workers file is locked. Being saved by {writer}, pid {pid}. Retry once the other editor finishes: {lock_path}"
        ),
        LockError::Busy => {
            format!("Workers file is locked. Retry once the other editor finishes: {lock_path}")
        }
        LockError::Io(e) => e.to_string(),
    }
}

fn edit_workers<F>(cfg: &Config, action: F) -> Result<(), String>
where
    F: FnOnce(&mut Value, bool) -> Result<(), String>,
{
    let migration = cfg.unmigrated();
    if !migration.is_empty() {
        return Err(migration);
    }
    let target = worker_target(&cfg.workers_file).map_err(|e| e.to_string())?;
    let lock = WorkerFileLock::acquire_as(&target, "workers-bridge", Duration::from_secs(5))
        .map_err(|e| format_lock_error(e, &target))?;

    let saved = configuration(&target)?;
    let saved_text = saved.as_ref().map(|(_, t)| t.clone());
    let outer = member_text(saved_text.as_deref().unwrap_or("{}"));
    let (mut raw, fields) = match &saved {
        Some((val, _)) => (
            val.clone(),
            member_text(outer.get("workers").unwrap_or("{}")),
        ),
        None => initial_document(cfg)?,
    };
    let before = raw.as_object().cloned().unwrap_or_default();
    let before_workers = raw
        .get("workers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    action(&mut raw, saved.is_some())?;

    let after = raw.as_object().expect("root object");
    let after_workers = after
        .get("workers")
        .and_then(Value::as_object)
        .expect("workers object");

    let mut changed = patch_members(&outer, &before, after);
    changed.set(
        "workers",
        render_members(&patch_members(&fields, &before_workers, after_workers), 2),
    );
    let output = format!("{}\n", render_members(&changed, 0));

    enum CommitErr {
        Lock(LockError),
        Msg(String),
    }
    impl From<LockError> for CommitErr {
        fn from(e: LockError) -> Self {
            Self::Lock(e)
        }
    }

    impl From<std::io::Error> for CommitErr {
        fn from(e: std::io::Error) -> Self {
            Self::Msg(e.to_string())
        }
    }

    lock.commit::<(), CommitErr>(|| {
        atomic_write_retry_checked(&target, output.as_bytes(), || {
            let current_target =
                worker_target(&cfg.workers_file).map_err(|e| CommitErr::Msg(e.to_string()))?;
            let current_text = worker_text(&target).map_err(CommitErr::Msg)?;
            if current_target != target || current_text != saved_text {
                return Err(CommitErr::Msg(
                    "The workers file changed on disk. Retry with the current file.".into(),
                ));
            }
            Ok(())
        })
    })
    .map_err(|e| match e {
        CommitErr::Lock(le) => format_lock_error(le, &target),
        CommitErr::Msg(m) => m,
    })
}

// ---- `list` ----

fn cmd_list() -> Result<(), String> {
    let cfg = Config::from_env();
    let saved = configuration(&cfg.workers_file)?;
    let has_saved = saved.is_some();
    let doc = match saved {
        Some((raw, _)) => raw,
        None => implicit_workers_from_disk(&cfg)?,
    };
    let settings = worker_settings(&doc);
    println!(
        "{}{}",
        cfg.workers_file.display(),
        if has_saved {
            ""
        } else {
            " (built-in and legacy workers)"
        }
    );
    let workers = doc.get("workers").and_then(Value::as_object);
    if workers.is_none_or(Map::is_empty) {
        println!("No workers configured. Run workers-bridge cli add.");
    }
    if let Some(workers) = workers {
        for (name, value) in workers {
            let info = if let Some(w) = settings.get(name) {
                let mut parts: Vec<String> = Vec::new();
                parts.push(titled_runs(w.runs).into());
                if w.runs == WorkerRuns::Claude {
                    parts.push(match settings.claude_mode.as_str() {
                        "cli" => "interactive CLI".into(),
                        "json" => "print JSON".into(),
                        _ => "invalid claudeMode".into(),
                    });
                }
                if !w.agent.is_empty() {
                    parts.push(w.agent.clone());
                }
                if !w.model.is_empty() {
                    parts.push(w.model.clone());
                }
                if !w.effort.is_empty() {
                    parts.push(w.effort.clone());
                }
                let cap = effective_max_context(Some(w), settings.max_context);
                if cap > 0 {
                    parts.push(format!("cap {}", format_tokens(cap)));
                } else if w.max_context == Some(0) && settings.max_context > 0 {
                    parts.push("no cap".into());
                }
                if w.read_only {
                    parts.push("read-only".into());
                }
                if w.network {
                    parts.push("network in read-only jobs".into());
                }
                if !w.description.is_empty() {
                    parts.push(w.description.clone());
                }
                parts.join(" · ")
            } else if value.get("disabled").is_some_and(is_js_truthy) {
                "disabled".into()
            } else {
                "invalid worker".into()
            };
            let def_tag = if name == &settings.def {
                " (default)"
            } else {
                ""
            };
            println!("  {name}{def_tag}  {info}");
        }
    }
    Ok(())
}

// ---- `add` argument parsing ----

#[derive(Default)]
struct ParsedAddArgs {
    /// Preserves flag order; values are String or Bool(true).
    values: Map<String, Value>,
    positionals: Vec<String>,
}

fn parse_add_args(args: &[String]) -> Result<ParsedAddArgs, String> {
    let mut out = ParsedAddArgs::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if !arg.starts_with('-') {
            out.positionals.push(arg.clone());
            i += 1;
            continue;
        }
        let Some(rest) = arg.strip_prefix("--") else {
            return Err(format!("Unknown add option {arg}."));
        };
        let (key, inline) = match rest.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (rest, None),
        };
        let valid_key = !key.is_empty() && key.bytes().all(|b| b.is_ascii_lowercase() || b == b'-');
        if valid_key && VALUE_FLAGS.contains(&key) {
            let value = match inline {
                Some(v) => v.to_string(),
                None => {
                    i += 1;
                    let Some(next) = args.get(i) else {
                        return Err(format!("Supply a value for --{key}."));
                    };
                    if next.starts_with("--") {
                        return Err(format!("Supply a value for --{key}."));
                    }
                    next.clone()
                }
            };
            out.values.insert(key.into(), Value::String(value));
        } else if valid_key && TOGGLE_FLAGS.contains(&key) && inline.is_none() {
            out.values.insert(key.into(), Value::Bool(true));
        } else {
            return Err(format!("Unknown add option {arg}."));
        }
        i += 1;
    }
    Ok(out)
}

// ---- Discovery for guided wizard ----

struct ChoiceAgent {
    name: String,
    model: String,
    guarded: bool,
}

struct ChoiceModel {
    id: String,
    note: Option<String>,
    efforts: Vec<String>,
}

#[derive(Default)]
struct WorkerChoices {
    agents: Vec<ChoiceAgent>,
    models: Vec<ChoiceModel>,
}

async fn codex_models(exe: &str, cwd: &Path) -> Result<Vec<ChoiceModel>, String> {
    if exe.is_empty() {
        return Err("Codex CLI not found. Install Codex or set CODEX_EXE.".into());
    }
    let env_vars = codex_env(cwd, None, &[], None);
    let mut cmd = Command::new(exe);
    cmd.arg("app-server")
        .env_clear()
        .envs(env_vars)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let mut stdin = child.stdin.take().ok_or("Codex stdin unavailable.")?;
    let stdout = child.stdout.take().ok_or("Codex stdout unavailable.")?;

    let result = tokio::time::timeout(Duration::from_secs(12), async {
        let mut lines = BufReader::new(stdout).lines();
        let init_msg = format!(
            "{}\n",
            json!({
                "method": "initialize",
                "id": 1,
                "params": { "clientInfo": { "name": "claude-workers", "version": "1" } }
            })
        );
        stdin
            .write_all(init_msg.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        let _ = stdin.flush().await;

        let mut id: u64 = 1;
        let mut models: Vec<ChoiceModel> = Vec::new();
        while let Some(line) = lines.next_line().await.map_err(|e| e.to_string())? {
            let Ok(response) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if response.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(err) = response.get("error") {
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Codex model discovery failed.");
                return Err(msg.to_string());
            }
            if id == 1 {
                id += 1;
                let msg = format!(
                    "{}\n{}\n",
                    json!({ "method": "initialized" }),
                    json!({ "method": "model/list", "id": id, "params": {} })
                );
                stdin
                    .write_all(msg.as_bytes())
                    .await
                    .map_err(|e| e.to_string())?;
                let _ = stdin.flush().await;
                continue;
            }
            if let Some(rows) = response
                .get("result")
                .and_then(|r| r.get("data"))
                .and_then(Value::as_array)
            {
                for row in rows {
                    if row.get("hidden").and_then(Value::as_bool) == Some(true) {
                        continue;
                    }
                    if let Some(model_id) = row.get("model").and_then(Value::as_str) {
                        let efforts = row
                            .get("supportedReasoningEfforts")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|e| {
                                        e.get("reasoningEffort")
                                            .and_then(Value::as_str)
                                            .map(str::to_string)
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        models.push(ChoiceModel {
                            id: model_id.to_string(),
                            note: None,
                            efforts,
                        });
                    }
                }
            }
            let next_cursor = response
                .get("result")
                .and_then(|r| r.get("nextCursor"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            if let Some(cursor) = next_cursor {
                id += 1;
                let msg = format!(
                    "{}\n",
                    json!({ "method": "model/list", "id": id, "params": { "cursor": cursor } })
                );
                stdin
                    .write_all(msg.as_bytes())
                    .await
                    .map_err(|e| e.to_string())?;
                let _ = stdin.flush().await;
            } else {
                return Ok(models);
            }
        }
        Err("Codex closed before listing its models.".into())
    })
    .await;

    drop(stdin);
    let _ = child.kill().await;
    let _ = child.wait().await;

    match result {
        Ok(r) => r,
        Err(_) => Err("Codex model discovery timed out.".into()),
    }
}

async fn agy_models(exe: &str, cwd: &Path) -> Result<Vec<ChoiceModel>, String> {
    if exe.is_empty() {
        return Err(crate::config::AGY_MISSING.into());
    }
    let env_vars = agy_env(cwd, None);
    let mut cmd = Command::new(exe);
    if env::var("FAKE_AGY_NODE").ok().as_deref() == Some(exe) {
        cmd.arg("--");
    }
    cmd.arg("models")
        .env_clear()
        .envs(env_vars)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = tokio::time::timeout(Duration::from_secs(20), cmd.output())
        .await
        .map_err(|_| "agy models timed out.".to_string())?
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr.trim();
        return Err(if msg.is_empty() {
            format!("agy models exited {}", output.status.code().unwrap_or(1))
        } else {
            msg.to_string()
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut models = Vec::new();
    for line in stdout.lines() {
        let mut parts = line.split('\t');
        let id = parts.next().unwrap_or("");
        let label = parts.next().unwrap_or("");
        if valid_cli_model(id) && !label.is_empty() {
            models.push(ChoiceModel {
                id: id.to_string(),
                note: Some(label.to_string()),
                efforts: AGY_EFFORTS.iter().map(|&e| e.to_string()).collect(),
            });
        }
    }
    Ok(models)
}

async fn discover_choices(cfg: &mut Config, kind: &str) -> Result<WorkerChoices, String> {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match kind {
        "claude" => {
            let models = cfg
                .claude_models()
                .into_iter()
                .map(|m| ChoiceModel {
                    id: m.id,
                    note: None,
                    efforts: m.efforts,
                })
                .collect();
            Ok(WorkerChoices {
                agents: Vec::new(),
                models,
            })
        }
        "codex" => {
            let models = codex_models(&cfg.codex_exe, &cwd).await?;
            Ok(WorkerChoices {
                agents: Vec::new(),
                models,
            })
        }
        "antigravity" => {
            let models = agy_models(&cfg.agy_exe, &cwd).await?;
            Ok(WorkerChoices {
                agents: Vec::new(),
                models,
            })
        }
        _ => {
            let migration = cfg.unmigrated();
            if !migration.is_empty() {
                return Err(migration);
            }
            let personal = cfg.worker_set().magic;
            let profile = Profile::from_env();
            let cat = fetch_catalog(&cfg.opencode_exe, personal, false, &profile)
                .await
                .map_err(|e| e.message)?;
            let agents = cat
                .agents
                .into_iter()
                .map(|a| ChoiceAgent {
                    name: a.name,
                    model: a.model,
                    guarded: a.guarded.unwrap_or(false),
                })
                .collect();
            let mut models = Vec::new();
            for m in cat.models {
                if cfg.off_reason(&m.model_ref).is_empty() {
                    models.push(ChoiceModel {
                        id: m.model_ref,
                        note: None,
                        efforts: m.efforts,
                    });
                }
            }
            Ok(WorkerChoices { agents, models })
        }
    }
}

// ---- Interactive prompts ----

async fn question(reader: &mut BufReader<tokio::io::Stdin>, label: &str) -> Result<String, String> {
    print!("{label}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .await
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Ok(String::new());
    }
    Ok(line.trim().to_string())
}

async fn choose(
    reader: &mut BufReader<tokio::io::Stdin>,
    label: &str,
    choices: &[(String, Option<String>)],
) -> Result<String, String> {
    for (i, (id, note)) in choices.iter().enumerate() {
        match note.as_deref().filter(|s| !s.is_empty()) {
            Some(n) => println!("  {}. {id} · {n}", i + 1),
            None => println!("  {}. {id}", i + 1),
        }
    }
    let answer = question(reader, label).await?;
    if !answer.is_empty() && !answer.starts_with('0') && answer.bytes().all(|b| b.is_ascii_digit())
    {
        if let Ok(idx) = answer.parse::<usize>() {
            if let Some((id, _)) = choices.get(idx.saturating_sub(1)) {
                return Ok(id.clone());
            }
        }
    }
    Ok(answer)
}

async fn ask_yes(reader: &mut BufReader<tokio::io::Stdin>, text: &str) -> Result<bool, String> {
    let ans = question(reader, &format!("{text} [y/N] ")).await?;
    Ok(ans.eq_ignore_ascii_case("y") || ans.eq_ignore_ascii_case("yes"))
}

async fn guided(
    cfg: &mut Config,
    reader: &mut BufReader<tokio::io::Stdin>,
    initial_name: Option<String>,
) -> Result<(String, Map<String, Value>), String> {
    let kind_choices: Vec<(String, Option<String>)> = KINDS
        .iter()
        .map(|&id| (id.to_string(), Some(titled(id).to_string())))
        .collect();
    let runs = choose(reader, "Backend (number or name): ", &kind_choices).await?;
    if !KINDS.contains(&runs.as_str()) {
        return Err("Choose opencode, claude, codex, or antigravity.".into());
    }
    let name = match initial_name.filter(|s| !s.is_empty()) {
        Some(n) => n,
        None => question(reader, "Worker name: ").await?,
    };
    let mut worker = Map::new();
    worker.insert("runs".into(), Value::String(runs.clone()));

    let mut choices = match discover_choices(cfg, &runs).await {
        Ok(c) => c,
        Err(e) => {
            println!("Discovery unavailable. Enter the values you use with this backend. {e}");
            WorkerChoices::default()
        }
    };
    if runs == "claude" && choices.models.is_empty() {
        println!("Claude Code CLI was not found. Available bridge aliases:");
        choices.models = WORKER_MODELS
            .iter()
            .map(|&id| ChoiceModel {
                id: id.to_string(),
                note: None,
                efforts: WORKER_EFFORTS.iter().map(|&e| e.to_string()).collect(),
            })
            .collect();
    }

    if runs == "opencode" {
        let agent_choices: Vec<(String, Option<String>)> = choices
            .agents
            .iter()
            .map(|a| {
                let note = if a.guarded {
                    a.model.clone()
                } else {
                    format!("{} · edit jobs only", a.model)
                };
                (a.name.clone(), Some(note))
            })
            .collect();
        let agent = choose(reader, "OpenCode agent (number or ID): ", &agent_choices).await?;
        worker.insert("agent".into(), Value::String(agent));
    }
    if runs == "antigravity" {
        let agent = question(reader, "Antigravity agent name (optional): ").await?;
        if !agent.is_empty() {
            worker.insert("agent".into(), Value::String(agent));
        }
    }

    let model_label = match runs.as_str() {
        "claude" => "Claude model (Enter for sonnet): ".to_string(),
        "opencode" => "Model override (Enter to use the agent's model): ".to_string(),
        _ => format!("Model (Enter to use {} default): ", titled(&runs)),
    };
    let model_choices: Vec<(String, Option<String>)> = choices
        .models
        .iter()
        .map(|m| (m.id.clone(), m.note.clone()))
        .collect();
    let model = choose(reader, &model_label, &model_choices).await?;
    if !model.is_empty() {
        worker.insert("model".into(), Value::String(model.clone()));
    }

    let chosen_model: String = if !model.is_empty() {
        model.clone()
    } else if runs == "claude" {
        "sonnet".into()
    } else {
        let agent_name = worker.get("agent").and_then(Value::as_str).unwrap_or("");
        choices
            .agents
            .iter()
            .find(|a| a.name == agent_name)
            .map(|a| a.model.split(['#', ' ']).next().unwrap_or("").to_string())
            .unwrap_or_default()
    };

    let efforts: Vec<String> = choices
        .models
        .iter()
        .find(|m| m.id == chosen_model)
        .map(|m| m.efforts.clone())
        .unwrap_or_else(|| match runs.as_str() {
            "codex" => CODEX_EFFORTS.iter().map(|&e| e.to_string()).collect(),
            "antigravity" => AGY_EFFORTS.iter().map(|&e| e.to_string()).collect(),
            _ => Vec::new(),
        });
    let effort_choices: Vec<(String, Option<String>)> =
        efforts.into_iter().map(|id| (id, None)).collect();
    let effort = choose(
        reader,
        "Effort (Enter to use the backend's default): ",
        &effort_choices,
    )
    .await?;
    if !effort.is_empty() {
        worker.insert("effort".into(), Value::String(effort));
    }

    let description = question(reader, "Description for Claude (optional): ").await?;
    if !description.is_empty() {
        worker.insert("description".into(), Value::String(description));
    }
    if ask_yes(reader, "Allow only read-only jobs?").await? {
        worker.insert("readOnly".into(), Value::Bool(true));
    }
    if runs == "codex"
        && ask_yes(
            reader,
            "Enable network and GitHub sign-in for read-only jobs? Codex will use its write sandbox.",
        )
        .await?
    {
        worker.insert("network".into(), Value::Bool(true));
    }
    if runs == "antigravity" && ask_yes(reader, "Allow URL reads in read-only jobs?").await? {
        worker.insert("network".into(), Value::Bool(true));
    }

    Ok((name, worker))
}

// ---- `add` ----

fn check_worker_fields(worker: &Map<String, Value>, parsed: &WorkerEntry) -> Result<(), String> {
    let runs = parsed.runs;
    let title = titled_runs(runs);
    for key in [
        "agent",
        "model",
        "effort",
        "instructions",
        "network",
        "maxContext",
    ] {
        let Some(raw_val) = worker.get(key) else {
            continue;
        };
        let matches = match key {
            "agent" => match runs {
                WorkerRuns::OpenCode | WorkerRuns::Antigravity => {
                    raw_val.as_str() == Some(parsed.agent.as_str())
                }
                WorkerRuns::Claude | WorkerRuns::Codex => false,
            },
            "model" => raw_val.as_str() == Some(parsed.model.as_str()),
            "effort" => raw_val.as_str() == Some(parsed.effort.as_str()),
            "instructions" => match runs {
                WorkerRuns::Claude | WorkerRuns::Codex | WorkerRuns::Antigravity => {
                    raw_val.as_str() == Some(parsed.instructions.as_str())
                }
                WorkerRuns::OpenCode => false,
            },
            "network" => match runs {
                WorkerRuns::Codex | WorkerRuns::Antigravity => {
                    raw_val.as_bool() == Some(parsed.network)
                }
                WorkerRuns::Claude | WorkerRuns::OpenCode => false,
            },
            "maxContext" => crate::config::valid_max_context(raw_val) == parsed.max_context,
            _ => true,
        };
        if !matches {
            return Err(format!(
                "Invalid {key} for {title}. See docs/configuration.md."
            ));
        }
    }
    Ok(())
}

async fn cmd_add(args: &[String]) -> Result<(), String> {
    let parsed_args = parse_add_args(args)?;
    if parsed_args.positionals.len() > 1 {
        return Err("Pass one worker name.".into());
    }
    let mut cfg = Config::from_env();
    let mut name = parsed_args
        .positionals
        .into_iter()
        .next()
        .unwrap_or_default();
    let tty = is_tty();
    let offer = parsed_args.values.get("offer") == Some(&Value::Bool(true));

    if offer {
        if !tty || env::var("WORKERS_ADD_WORKER").ok().as_deref() == Some("0") {
            return Ok(());
        }
        let raw = configuration(&cfg.workers_file)?.map(|(v, _)| v);
        let empty_doc = Value::Object(Map::new());
        if env::var("WORKERS_ADD_WORKER").ok().as_deref() != Some("1")
            && !worker_settings(raw.as_ref().unwrap_or(&empty_doc))
                .workers
                .is_empty()
        {
            return Ok(());
        }
    }

    let read_only = parsed_args.values.get("read-only") == Some(&Value::Bool(true));
    let mut make_default = parsed_args.values.get("default") == Some(&Value::Bool(true));
    let mut worker = Map::new();
    for (k, v) in &parsed_args.values {
        if !matches!(
            k.as_str(),
            "read-only" | "default" | "offer" | "max-context"
        ) {
            worker.insert(k.clone(), v.clone());
        }
    }
    if let Some(raw_cap) = parsed_args
        .values
        .get("max-context")
        .and_then(Value::as_str)
    {
        let parsed_cap = parse_max_context_input(raw_cap).ok_or_else(|| {
            "Invalid --max-context value. Enter a non-negative integer token count (e.g. 400000, 400k, or 0).".to_string()
        })?;
        worker.insert("maxContext".into(), json!(parsed_cap));
    }
    if read_only {
        worker.insert("readOnly".into(), Value::Bool(true));
    }

    if !parsed_args.values.contains_key("runs") {
        if !tty || !worker.is_empty() {
            return Err("Supply a worker name and --runs opencode, claude, codex, or antigravity for non-interactive add.".into());
        }
        let mut reader = BufReader::new(tokio::io::stdin());
        if offer && !ask_yes(&mut reader, "Add a Claude Workers worker now?").await? {
            return Ok(());
        }
        let (guided_name, guided_worker) = guided(&mut cfg, &mut reader, Some(name)).await?;
        name = guided_name;
        worker = guided_worker;
        if !make_default {
            make_default = ask_yes(&mut reader, "Make it the default worker?").await?;
        }
    }

    let runs_str = worker
        .get("runs")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if name.is_empty() || !KINDS.contains(&runs_str.as_str()) {
        return Err(
            "Supply a worker name and --runs opencode, claude, codex, or antigravity.".into(),
        );
    }
    if runs_str == "opencode"
        && worker
            .get("agent")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        return Err("OpenCode workers require --agent.".into());
    }

    let mut candidate = worker.clone();
    candidate.insert("disabled".into(), Value::Bool(false));
    let parsed = read_worker(&name, &Value::Object(candidate), false).ok_or(
        "Start the worker name with a letter or digit and use only letters, digits, _, . or -.",
    )?;

    check_worker_fields(&worker, &parsed)?;

    let mut check_map = Map::new();
    check_map.insert("prompt".into(), Value::String("Validate worker".into()));
    check_map.insert("worker".into(), Value::String(name.clone()));
    if !parsed.agent.is_empty() {
        check_map.insert("agent".into(), Value::String(parsed.agent.clone()));
    }
    if !parsed.model.is_empty() {
        check_map.insert("model".into(), Value::String(parsed.model.clone()));
    }
    if !parsed.effort.is_empty() {
        check_map.insert("effort".into(), Value::String(parsed.effort.clone()));
    }
    let invalid = check_args(&mut check_map);
    if !invalid.is_empty() {
        return Err(invalid);
    }

    if runs_str == "claude" && !worker.contains_key("model") {
        worker.insert("model".into(), Value::String(parsed.model.clone()));
    }
    if make_default && worker.get("disabled").is_some_and(is_js_truthy) {
        return Err("A disabled worker cannot be the default.".into());
    }

    let default_agent = cfg.default_agent.clone();
    edit_workers(&cfg, |raw, saved| {
        let already = raw
            .get("workers")
            .and_then(Value::as_object)
            .is_some_and(|w| w.contains_key(&name));
        if already && (saved || name != default_agent) {
            return Err(format!("Worker {name} already exists."));
        }
        let previous = worker_settings(raw).def;
        raw.as_object_mut()
            .expect("root object")
            .entry("workers")
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .expect("workers object")
            .insert(name.clone(), Value::Object(worker.clone()));
        if make_default {
            raw.as_object_mut()
                .expect("root object")
                .insert("default".into(), Value::String(name.clone()));
        } else if !raw
            .as_object()
            .expect("root object")
            .contains_key("default")
            && !previous.is_empty()
            && worker_settings(raw).def != previous
        {
            raw.as_object_mut()
                .expect("root object")
                .insert("default".into(), Value::String(previous));
        }
        Ok(())
    })?;

    println!("Added {name} to {}.", cfg.workers_file.display());
    Ok(())
}

// ---- `test` ----

async fn cmd_test(name: &str) -> Result<(), String> {
    let cfg = Config::from_env();
    // Report malformed JSON instead of falling back to a stale list.
    let raw = configuration(&cfg.workers_file)?.map(|(v, _)| v);
    let is_agy = raw
        .as_ref()
        .and_then(|r| r.get("workers"))
        .and_then(|w| w.get(name))
        .and_then(|w| w.get("runs"))
        .and_then(Value::as_str)
        == Some("antigravity");
    let quota_note = if is_agy {
        " This uses Antigravity plan quota."
    } else {
        ""
    };
    println!("Testing {name} with a short read-only request…{quota_note}");

    let state = Arc::new(Mutex::new(ServerState::new(cfg)));
    let (tx, _rx) = mpsc::unbounded_channel::<String>();

    let mut args = Map::new();
    args.insert("worker".into(), Value::String(name.to_string()));
    args.insert("label".into(), Value::String("worker test".into()));
    args.insert(
        "prompt".into(),
        Value::String("Reply with exactly: PONG. Do not use tools or change any files.".into()),
    );
    args.insert("allow_edits".into(), Value::Bool(false));
    args.insert("timeout_seconds".into(), json!(60));
    args.insert("idle_seconds".into(), json!(45));

    let worker = run_problem_async(state.clone(), tx, &mut args, true).await?;

    let (id, done_notify) = {
        let mut st = state.lock().await;
        let job_args = JobArgs::from_map(&args, worker);
        let (id, _, _) = start_job(state.clone(), &mut st, job_args);
        let notify = st
            .jobs
            .get(&id)
            .map(|j| j.done_notify.clone())
            .expect("started job");
        (id, notify)
    };

    tokio::select! {
        _ = done_notify.notified() => {}
        _ = tokio::signal::ctrl_c() => {
            let _ = cancel_job(state.clone(), id.clone()).await;
            done_notify.notified().await;
        }
    }

    let job_state = {
        let st = state.lock().await;
        st.store.cleanup_on_exit();
        st.jobs
            .get(&id)
            .map(|j| j.state.clone())
            .ok_or_else(|| "Job disappeared.".to_string())?
    };

    if !job_state.ok {
        let msg = if job_state.reply.is_empty() {
            job_state.status
        } else {
            job_state.reply
        };
        return Err(msg);
    }

    let answer = job_state
        .reply
        .split("\n\n---\n")
        .next()
        .unwrap_or("")
        .trim();
    let pong_re = Regex::new(r"(?i)^[\s\p{P}]*pong[\s\p{P}]*$").expect("valid pong regex");
    if !pong_re.is_match(answer) {
        let snippet: String = answer.chars().take(200).collect();
        return Err(format!(
            "{name} answered, but did not return PONG: {snippet}\nLog: {}",
            job_state.log
        ));
    }
    println!("{name} answered PONG.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_text_preserves_big_integers() {
        let exact = "184467440737095516160001";
        let input = format!(
            r#"{{"custom":{{"n":{exact}}},"workers":{{"existing":{{"runs":"codex","tag":{exact}}}}}}}"#
        );
        let outer = member_text(&input);
        assert_eq!(
            outer.get("custom"),
            Some(format!(r#"{{"n":{exact}}}"#).as_str())
        );
        let workers = member_text(outer.get("workers").unwrap());
        assert_eq!(
            workers.get("existing"),
            Some(format!(r#"{{"runs":"codex","tag":{exact}}}"#).as_str())
        );
    }

    #[test]
    fn pong_regex_accepts_punctuation_and_rejects_extra_words() {
        let re = Regex::new(r"(?i)^[\s\p{P}]*pong[\s\p{P}]*$").unwrap();
        assert!(re.is_match("PONG"));
        assert!(re.is_match("PONG."));
        assert!(re.is_match("  «pOnG!»  "));
        assert!(!re.is_match("PONG and done."));
    }
}
