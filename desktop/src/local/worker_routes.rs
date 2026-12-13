use super::{config::text, *};
use serde_json::{json, Value};

#[derive(Debug, Default)]
pub struct WorkerRoute {
    pub model: String,
    pub effort: String,
    pub account: String,
    pub problem: Option<String>,
}

pub fn resolve_worker_route(config: &Value, worker: &Value, gateway: Option<&str>) -> WorkerRoute {
    let effort = text(&worker["effort"]);
    let model = text(&worker["model"]);
    let kinds = match WorkerRuns::of(worker) {
        Some(WorkerRuns::Claude) => Some(("Local Claude", "Claude Code default")),
        Some(WorkerRuns::Codex) => Some(("Local ChatGPT", "Codex CLI default")),
        Some(WorkerRuns::Antigravity) => Some(("Local Antigravity", "Antigravity CLI default")),
        _ => None,
    };
    if let Some((account, default)) = kinds {
        return WorkerRoute {
            model: if model.is_empty() { default } else { model }.into(),
            effort: if effort.is_empty() { "Model default" } else { effort }.into(),
            account: account.into(),
            problem: (worker["disabled"] == true).then(|| "The worker is disabled.".into()),
        };
    }
    let name = text(&worker["agent"]);
    let agent = &config["agents"][name];
    let problem = if worker["disabled"] == true {
        Some("The worker is disabled.".into())
    } else if !agent.is_object() && !BUILTIN_AGENTS.contains(&name) {
        Some(format!("OpenCode agent {name} is missing."))
    } else if agent["disabled"] == true {
        Some(format!("OpenCode agent {name} is disabled."))
    } else {
        None
    };
    let mut target = if model.is_empty() { ModelRef::parse(&agent["model"]) } else { ModelRef::parse(&json!(model)) };
    if target.base().is_empty() {
        target = default_model(config);
    }
    let p = &config["providers"][&target.provider];
    let endpoint = p["settings"]["baseURL"].as_str();
    let gateway = endpoint.zip(gateway).is_some_and(|(url, gw)| super::same_endpoint(url, gw));
    let account = if gateway {
        if target.model.starts_with("gpt-") {
            "Server Codex".into()
        } else {
            "Server Claude".into()
        }
    } else if target.provider.is_empty() {
        "OpenCode default".into()
    } else if target.provider == "deepseek" {
        "DeepSeek key".into()
    } else {
        target.provider.clone()
    };
    let model_label = target.base();
    let model = if model_label.is_empty() { "OpenCode default".into() } else { model_label };
    let effort = if !effort.is_empty() {
        effort.into()
    } else if !target.variant.is_empty() {
        target.variant
    } else {
        "Agent default".into()
    };
    WorkerRoute { model, effort, account, problem }
}

pub fn put_worker(file: &mut Value, previous: Option<&str>, name: &str, worker: Value) -> Result<(), String> {
    check_workers(&json!({"workers":{(name):&worker}}))?;
    if let Some(previous) = previous {
        rename_worker(file, previous, name)?;
        file["workers"][name] = worker;
        Ok(())
    } else {
        add_worker(file, name, worker)
    }
}
