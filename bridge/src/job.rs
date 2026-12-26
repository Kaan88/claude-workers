use crate::{
    config::{local_pool, WorkerEntry, KEEP_MS, MAX_TIMEOUT_MS},
    mcp::ServerState,
    runner::{agy::run_agy, claude::run_claude, codex::run_codex, opencode::run_opencode},
    state::{
        cap, clamp_ms, free_memory_bytes, label_slug, memory_wait, message_progress, now_ms,
        JobState,
    },
};
use serde_json::{Map, Value};
use std::{collections::HashMap, env, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::{mpsc, oneshot, Mutex, Notify};
use workers_core::workers::WorkerRuns;

#[derive(Debug, Clone, Copy)]
pub enum JobCancel {
    User,
    Shutdown,
}

pub struct SteerRequest {
    pub id: String,
    pub text: String,
    pub reply: oneshot::Sender<Result<String, String>>,
}

#[derive(Debug, Clone)]
pub struct JobArgs {
    pub prompt: String,
    pub directory: Option<String>,
    pub files: Vec<String>,
    pub allow_edits: bool,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub session: Option<String>,
    pub label: Option<String>,
    pub timeout_seconds: Option<f64>,
    pub idle_seconds: Option<f64>,
    pub tool_idle_seconds: Option<f64>,
    pub worker: Option<WorkerEntry>,
}

impl JobArgs {
    pub fn from_map(args: &Map<String, Value>, worker: Option<WorkerEntry>) -> Self {
        let str_opt = |k: &str| {
            args.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let files = args
            .get("files")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        Self {
            prompt: args
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            directory: str_opt("directory"),
            files,
            allow_edits: args
                .get("allow_edits")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            agent: str_opt("agent"),
            model: str_opt("model"),
            effort: str_opt("effort"),
            session: str_opt("session"),
            label: str_opt("label"),
            timeout_seconds: args.get("timeout_seconds").and_then(Value::as_f64),
            idle_seconds: args.get("idle_seconds").and_then(Value::as_f64),
            tool_idle_seconds: args.get("tool_idle_seconds").and_then(Value::as_f64),
            worker,
        }
    }
}

pub struct ActiveJob {
    pub state: JobState,
    pub cancelled: bool,
    pub tree_kill_requested: bool,
    pub cancel_tx: Option<mpsc::UnboundedSender<JobCancel>>,
    pub steer_tx: Option<mpsc::UnboundedSender<SteerRequest>>,
    pub done_notify: Arc<Notify>,
}

/// Starts a job: allocates id, saves queued state, spawns `limited()` + runner task.
/// Ports `server.mjs:startJob`.
pub fn start_job(
    state: Arc<Mutex<ServerState>>,
    st: &mut ServerState,
    args: JobArgs,
) -> (String, JobState, String) {
    let slug = args.label.as_deref().map(label_slug).unwrap_or_default();
    let seq = st.next_job;
    st.next_job += 1;
    let id = if slug.is_empty() {
        format!("{}_{seq}", st.job_prefix)
    } else {
        format!("{}_{seq}-{slug}", st.job_prefix)
    };

    let wall = clamp_ms(args.timeout_seconds, st.cfg.timeout_ms, MAX_TIMEOUT_MS);
    let idle = clamp_ms(args.idle_seconds, st.cfg.idle_ms, MAX_TIMEOUT_MS).min(wall);
    let tool_idle = clamp_ms(args.tool_idle_seconds, st.cfg.tool_idle_ms, MAX_TIMEOUT_MS)
        .max(idle)
        .min(wall);

    let dir = args.directory.clone().unwrap_or_else(|| {
        env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".into())
    });

    let model_ref = {
        let store = &st.store;
        let jobs = &st.jobs;
        st.cfg.resolve_model(
            args.worker.as_ref(),
            args.model.as_deref(),
            args.agent.as_deref(),
            args.session.as_deref(),
            args.allow_edits,
            |ses| {
                jobs.values()
                    .find(|j| j.state.session == ses && j.state.status != "queued")
                    .map(|j| crate::config::runner_from_model(&j.state.model))
                    .or_else(|| store.session_runner(ses))
            },
        )
    };

    let local = st
        .cfg
        .find_model(&model_ref)
        .filter(|m| m.local)
        .map(|_| local_pool(&model_ref));

    let (effort, effort_default) =
        resolve_job_effort(args.effort.as_deref(), args.worker.as_ref(), &model_ref);

    let label = if slug.is_empty() {
        None
    } else {
        args.label
            .as_deref()
            .map(|l| l.trim().chars().take(80).collect())
    };

    let job_state = JobState {
        id: id.clone(),
        owner: st.store.pid,
        instance: Some(st.store.instance.clone()),
        status: "queued".into(),
        started: now_ms(),
        running: None,
        finished: None,
        last_event: None,
        directory: dir,
        session: args.session.clone().unwrap_or_default(),
        timeout_ms: wall,
        idle_ms: idle,
        tool_idle_ms: Some(tool_idle),
        last_tool: String::new(),
        files: Vec::new(),
        reply: String::new(),
        ok: false,
        log: st.store.log_path(&id).to_string_lossy().into_owned(),
        label,
        worker: args.worker.as_ref().map(|w| w.name.clone()),
        model: model_ref.clone(),
        effort,
        effort_default,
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
    };

    let (cancel_tx, cancel_rx) = mpsc::unbounded_channel();
    let (steer_tx, steer_rx) = mpsc::unbounded_channel();
    let done_notify = Arc::new(Notify::new());

    st.jobs.insert(
        id.clone(),
        ActiveJob {
            state: job_state.clone(),
            cancelled: false,
            tree_kill_requested: false,
            cancel_tx: Some(cancel_tx),
            steer_tx: Some(steer_tx),
            done_notify,
        },
    );
    st.store.clear_cancel(&id);
    st.store.save_state(&job_state);
    prune_jobs(st);

    let spawn_state = state.clone();
    let spawn_id = id.clone();
    tokio::spawn(async move {
        run_limited(spawn_state, spawn_id, local, args, cancel_rx, steer_rx).await;
    });

    (id, job_state, model_ref)
}

/// Ports `server.mjs:limited` + runner dispatch.
async fn run_limited(
    state: Arc<Mutex<ServerState>>,
    job_id: String,
    local_pool_name: Option<String>,
    args: JobArgs,
    mut cancel_rx: mpsc::UnboundedReceiver<JobCancel>,
    steer_rx: mpsc::UnboundedReceiver<SteerRequest>,
) {
    loop {
        // Check if cancelled while queued
        if let Ok(kind) = cancel_rx.try_recv() {
            let reason = match kind {
                JobCancel::User => "cancelled before it started",
                JobCancel::Shutdown => "its Claude session closed before it started",
            };
            let mut st = state.lock().await;
            finish_job(&mut st, &job_id, "cancelled", reason.into(), false);
            return;
        }

        let acquired = {
            let mut st = state.lock().await;
            if st
                .jobs
                .get(&job_id)
                .is_none_or(|j| j.cancelled || !j.state.is_pending())
            {
                finish_job(
                    &mut st,
                    &job_id,
                    "cancelled",
                    "cancelled before it started".into(),
                    false,
                );
                return;
            }
            if st.store.cancel_asked(&job_id) {
                if let Some(j) = st.jobs.get_mut(&job_id) {
                    j.cancelled = true;
                }
                finish_job(
                    &mut st,
                    &job_id,
                    "cancelled",
                    "cancelled before it started (asked by another session)".into(),
                    false,
                );
                return;
            }

            let own_states: HashMap<String, JobState> = st
                .jobs
                .iter()
                .map(|(k, v)| (k.clone(), v.state.clone()))
                .collect();
            let max_conc = st.cfg.max_concurrent;
            let local_conc = st.cfg.local_concurrent;
            let min_free_mb = st.cfg.min_free_mb;
            let test_free_mb = st.cfg.test_free_mb.clone();

            let earlier = st
                .store
                .earlier_waiter(&job_id, local_pool_name.as_deref(), &own_states);
            let own = if let Some(lp) = local_pool_name.as_deref().filter(|_| earlier.is_none()) {
                match st.store.try_take(lp, local_conc, &job_id, &own_states) {
                    Ok(slot) => slot,
                    Err(e) => {
                        finish_job(
                            &mut st,
                            &job_id,
                            "failed",
                            format!("Cannot reserve a local worker slot: {e}"),
                            false,
                        );
                        return;
                    }
                }
            } else {
                None
            };
            let mut wait_pool = if local_pool_name.is_some() && own.is_none() {
                local_pool_name.clone().unwrap_or_default()
            } else {
                "all".to_string()
            };
            let mut wait_mem = String::new();

            if let Some(pool) = earlier {
                wait_pool = pool;
                false
            } else if local_pool_name.is_none() || own.is_some() {
                let all_slot = match st.store.try_take("all", max_conc, &job_id, &own_states) {
                    Ok(slot) => slot,
                    Err(e) => {
                        finish_job(
                            &mut st,
                            &job_id,
                            "failed",
                            format!("Cannot reserve a machine worker slot: {e}"),
                            false,
                        );
                        return;
                    }
                };
                if let Some(ref all_path) = all_slot {
                    let active_others = st.store.in_use("all", &own_states).saturating_sub(1);
                    let free_bytes = free_memory_bytes(test_free_mb.as_deref());
                    wait_mem = memory_wait(free_bytes, min_free_mb, active_others);
                    if wait_mem.is_empty() {
                        true
                    } else {
                        st.store.release_slot(all_path, &job_id);
                        if let Some(ref lp) = own {
                            st.store.release_slot(lp, &job_id);
                        }
                        wait_pool.clear();
                        false
                    }
                } else {
                    if let Some(ref lp) = own {
                        st.store.release_slot(lp, &job_id);
                    }
                    false
                }
            } else {
                false
            }
            .then_some(())
            .or_else(|| {
                let wp_opt = (!wait_pool.is_empty()).then_some(wait_pool);
                let wm_opt = (!wait_mem.is_empty()).then_some(wait_mem);
                if let Some(job) = st.jobs.get_mut(&job_id) {
                    if job.state.wait_pool != wp_opt || job.state.wait_memory != wm_opt {
                        job.state.wait_pool = wp_opt;
                        job.state.wait_memory = wm_opt;
                        let snap = job.state.clone();
                        st.store.save_state(&snap);
                    }
                }
                None
            })
            .is_some()
        };

        if acquired {
            break;
        }

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            Some(kind) = cancel_rx.recv() => {
                let reason = match kind {
                    JobCancel::User => "cancelled before it started",
                    JobCancel::Shutdown => "its Claude session closed before it started",
                };
                let mut st = state.lock().await;
                finish_job(&mut st, &job_id, "cancelled", reason.into(), false);
                return;
            }
        }
    }

    // Clear wait markers before starting the runner, verifying we were not cancelled while waiting.
    let kind = {
        let mut st = state.lock().await;
        let still_active = st
            .jobs
            .get(&job_id)
            .is_some_and(|j| j.state.is_pending() && !j.cancelled)
            && st.store.holds_slot_for(&job_id);
        if !still_active {
            st.store.release_job_slots(&job_id);
            return;
        }
        if let Some(job) = st.jobs.get_mut(&job_id) {
            job.state.wait_pool = None;
            job.state.wait_memory = None;
            // Settings can change while waiting for a slot. Refresh the display
            // value without ever turning an inferred default into a CLI override.
            (job.state.effort, job.state.effort_default) = resolve_job_effort(
                args.effort.as_deref(),
                args.worker.as_ref(),
                &job.state.model,
            );
        }
        let prev_runner = args
            .session
            .as_deref()
            .and_then(|ses| st.session_runner(ses));
        st.cfg.kind_of(
            args.worker.as_ref(),
            args.model.as_deref(),
            args.agent.as_deref(),
            args.session.as_deref(),
            |_| prev_runner,
        )
    };

    // Dispatch to runner
    match kind {
        WorkerRuns::Antigravity => {
            run_agy(state.clone(), job_id.clone(), args, cancel_rx, steer_rx).await;
        }
        WorkerRuns::Codex => {
            run_codex(state.clone(), job_id.clone(), args, cancel_rx, steer_rx).await;
        }
        WorkerRuns::Claude => {
            run_claude(state.clone(), job_id.clone(), args, cancel_rx, steer_rx).await;
        }
        WorkerRuns::OpenCode => {
            run_opencode(state.clone(), job_id.clone(), args, cancel_rx, steer_rx).await;
        }
    }

    // Release any slot still owned by this specific job_id (single-use; safe if finish_job
    // already released it or another job reused the slot path).
    let mut st = state.lock().await;
    st.store.release_job_slots(&job_id);
}

/// Ports `server.mjs:finish`.
pub fn finish_job(st: &mut ServerState, job_id: &str, status: &str, mut reply: String, ok: bool) {
    let max_reply = st.cfg.max_reply;
    let finished_at = st.now_ms();
    let Some(job) = st.jobs.get_mut(job_id) else {
        return;
    };
    if !job.state.is_pending() {
        return;
    }
    job.state.status = status.to_string();
    job.state.ok = ok;
    if job.state.extra.get("previousConfig") == Some(&Value::Bool(true)) {
        if let Some(ref pn) = job.state.profile_note {
            if !pn.is_empty() {
                reply = format!("{reply}\nworker service: {pn}");
            }
        }
    }
    let msgs = message_progress(&job.state);
    if !msgs.is_empty() {
        reply = format!("{reply}\n{msgs}");
    }
    job.state.reply = cap(&reply, max_reply, &job.state.log);
    job.state.finished = Some(finished_at);
    job.cancel_tx = None;
    job.steer_tx = None;
    let snapshot = job.state.clone();
    let notify = job.done_notify.clone();

    if !st.store.save_state(&snapshot) {
        let store_dir = st.store.state_dir.clone();
        let pid = st.store.pid;
        let retry_snap = snapshot.clone();
        tokio::spawn(async move {
            for ms in [200u64, 1000, 5000] {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                let tmp = PathBuf::from(format!(
                    "{}/{}.json.{pid}.tmp",
                    store_dir.display(),
                    retry_snap.id
                ));
                let target = store_dir.join(format!("{}.json", retry_snap.id));
                if let Ok(bytes) = serde_json::to_vec(&retry_snap) {
                    if std::fs::write(&tmp, bytes).is_ok() && std::fs::rename(&tmp, &target).is_ok()
                    {
                        break;
                    }
                    let _ = std::fs::remove_file(&tmp);
                }
            }
        });
    }
    st.store.release_job_slots(job_id);
    st.store.clear_cancel(job_id);
    st.wait_notify.notify_waiters();
    notify.notify_waiters();
}

pub fn prune_jobs(st: &mut ServerState) {
    let now = now_ms();
    st.jobs.retain(|_, job| {
        job.state.is_pending()
            || job
                .state
                .finished
                .is_none_or(|f| now.saturating_sub(f) <= KEEP_MS)
    });
}

fn resolve_job_effort(
    explicit_effort: Option<&str>,
    worker: Option<&WorkerEntry>,
    model_ref: &str,
) -> (Option<String>, Option<bool>) {
    if let Some(eff) = explicit_effort
        .filter(|s| !s.is_empty())
        .or_else(|| worker.map(|w| w.effort.as_str()).filter(|s| !s.is_empty()))
    {
        return (Some(eff.to_string()), None);
    }
    match crate::config::runner_from_model(model_ref) {
        WorkerRuns::Codex => {
            let raw = crate::config::codex_model(model_ref);
            match crate::config::codex_model_default_effort(raw) {
                Some(eff) => (Some(eff), Some(true)),
                None => (None, None),
            }
        }
        WorkerRuns::Antigravity => {
            let raw = crate::config::agy_model(model_ref);
            crate::runner::agy::agy_default_effort(raw)
        }
        WorkerRuns::OpenCode | WorkerRuns::Claude => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn codex_default_effort_reads_models_cache_and_config_toml() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        fs::write(
            home.join("models_cache.json"),
            r#"{
                "models": [
                    { "slug": "gpt-6.3-astra", "default_reasoning_level": "medium", "context_window": 272000 },
                    { "slug": "gpt-6.2-sol", "default_reasoning_level": "low", "context_window": 500000 },
                    { "slug": "gpt-no-level", "context_window": 128000 }
                ]
            }"#,
        )
        .unwrap();
        fs::write(home.join("config.toml"), "model = \"gpt-6.2-sol\"\n").unwrap();

        assert_eq!(
            crate::config::codex_model_default_effort_at(home, "gpt-6.3-astra").as_deref(),
            Some("medium")
        );
        assert_eq!(
            crate::config::codex_model_default_effort_at(home, "GPT-6.3-ASTRA").as_deref(),
            Some("medium")
        );
        assert_eq!(
            crate::config::codex_model_default_effort_at(home, "").as_deref(),
            Some("low")
        );
        assert_eq!(
            crate::config::codex_model_default_effort_at(home, "gpt-no-level"),
            None
        );
        assert_eq!(
            crate::config::codex_model_default_effort_at(home, "unknown"),
            None
        );

        for (config, expected) in [
            (r#""model_reasoning_effort" = "high" # comment"#, "high"),
            (
                r#"instructions = """
model_reasoning_effort = "low"
""""#,
                "medium",
            ),
            (
                r#"profile = "chosen"
model_reasoning_effort = "medium"
[profiles.chosen]
model_reasoning_effort = "xhigh""#,
                "xhigh",
            ),
        ] {
            fs::write(home.join("config.toml"), config).unwrap();
            assert_eq!(
                crate::config::codex_model_default_effort_at(home, "gpt-6.3-astra").as_deref(),
                Some(expected)
            );
        }
        // A top-level model_reasoning_effort wins over the model's own default, as in Codex;
        // keys inside a [table] and look-alike keys do not count.
        fs::write(
            home.join("config.toml"),
            "model = \"gpt-6.2-sol\"\nmodel_reasoning_effort_extra = \"max\"\nmodel_reasoning_effort = \"xhigh\" # mine\n[profiles.x]\nmodel_reasoning_effort = \"low\"\n",
        )
        .unwrap();
        assert_eq!(
            crate::config::codex_model_default_effort_at(home, "gpt-6.3-astra").as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            crate::config::codex_model_default_effort_at(home, "").as_deref(),
            Some("xhigh")
        );
        fs::write(
            home.join("config.toml"),
            "model = \"gpt-6.2-sol\"\n[profiles.x]\nmodel_reasoning_effort = \"low\"\n",
        )
        .unwrap();
        assert_eq!(
            crate::config::codex_model_default_effort_at(home, "gpt-6.3-astra").as_deref(),
            Some("medium")
        );
    }

    #[test]
    fn resolve_job_effort_prefers_explicit_and_leaves_claude_opencode_unset() {
        let worker_with_effort = WorkerEntry {
            name: "w".into(),
            runs: WorkerRuns::Antigravity,
            read_only: false,
            description: String::new(),
            model: "gemini-4-neon".into(),
            effort: "low".into(),
            agent: String::new(),
            instructions: String::new(),
            network: false,
            max_context: None,
        };
        assert_eq!(
            resolve_job_effort(
                Some("xhigh"),
                Some(&worker_with_effort),
                "antigravity/gemini-4-neon"
            ),
            (Some("xhigh".into()), None)
        );
        assert_eq!(
            resolve_job_effort(None, Some(&worker_with_effort), "antigravity/gemini-4-neon"),
            (Some("low".into()), None)
        );
        assert_eq!(
            resolve_job_effort(None, None, "antigravity/gemini-4-neon"),
            (Some("high".into()), Some(true))
        );
        assert_eq!(
            resolve_job_effort(None, None, "antigravity/gemini-4-neon-low"),
            (Some("low".into()), None)
        );
        assert_eq!(
            resolve_job_effort(None, None, "claude-code/sonnet"),
            (None, None)
        );
        assert_eq!(
            resolve_job_effort(None, None, "deepseek/deepseek-flash"),
            (None, None)
        );
    }
}
