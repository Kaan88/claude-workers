use super::config::{required_object, set_path, text};
use serde_json::{json, Value};

pub use workers_core::workers::*;

/// Adds an agent to the allowlist using Studio's free-name rule and its description.
pub fn offer_agent(file: &mut Value, agent_name: &str, agent: &Value) -> Result<String, String> {
    if !valid_worker_name(agent_name) {
        return Err("Use letters, numbers, dots, dashes or underscores for the worker name.".into());
    }
    let name = super::free_id(agent_name, required_object(file, "workers")?);
    let mut worker = agent_worker(agent_name, agent);
    if super::AgentPreset::matching(super::ordered_permissions(agent).as_deref()).read_only() {
        worker["readOnly"] = json!(true);
    }
    insert_worker(file, &name, worker)?;
    Ok(name)
}

/// Stores an OpenCode worker's model override and effort in separate fields.
pub fn set_worker_model(worker: &mut Value, model: &super::ModelRef) {
    set_path(worker, &["model"], Some(json!(model.base())));
    set_path(worker, &["effort"], Some(json!(model.variant)));
}

pub fn worker_bill(worker: &Value) -> &'static str {
    match WorkerRuns::of(worker) {
        Some(WorkerRuns::Claude) => "Uses your Claude plan",
        Some(WorkerRuns::Codex) => "Uses Codex's sign-in, not your Claude plan",
        Some(WorkerRuns::Antigravity) => "Uses your Antigravity plan",
        _ => "Does not use your Claude plan",
    }
}

pub fn worker_kind(worker: &Value) -> String {
    match WorkerRuns::of(worker) {
        Some(WorkerRuns::Claude) => format!("Claude Code {}", text(&worker["model"])),
        Some(WorkerRuns::Codex) => {
            format!("Codex CLI {}", worker["model"].as_str().filter(|s| !s.is_empty()).unwrap_or("(its own model)"))
        }
        Some(WorkerRuns::Antigravity) => {
            format!("Antigravity CLI {}", worker["model"].as_str().filter(|s| !s.is_empty()).unwrap_or("(its own model)"))
        }
        _ => format!("OpenCode agent {}", text(&worker["agent"])),
    }
}

pub fn switch_worker_runs(worker: &mut Value, runs: WorkerRuns, first_agent: &str) {
    let mut next = json!({"runs": runs.as_str()});
    for k in ["description", "readOnly", "disabled", "maxContext"] {
        if let Some(value) = worker.get(k) {
            next[k] = value.clone();
        }
    }
    if runs != WorkerRuns::OpenCode && WorkerRuns::of(worker) != Some(WorkerRuns::OpenCode) {
        if let Some(value) = worker.get("instructions") {
            next["instructions"] = value.clone();
        }
    }
    match runs {
        WorkerRuns::Claude => next["model"] = "sonnet".into(),
        WorkerRuns::OpenCode => next["agent"] = first_agent.into(),
        WorkerRuns::Codex | WorkerRuns::Antigravity => {}
    }
    *worker = next;
}
