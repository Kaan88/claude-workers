use super::{
    config::{required_object, validate_id},
    discovery::http_url,
    new_backend, set_path,
    workers::valid_worker_name,
    AgentMode, LocalDraft, ModelRef,
};
use serde_json::{json, Value};

pub const DEFAULT_GATEWAY_PROVIDER: &str = "home-gateway";
pub const CONTEXT_UNKNOWN: &str = "context unknown";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GatewayLimits {
    pub context: u64,
    pub output: u64,
}

pub fn gateway_limits(id: &str) -> Option<GatewayLimits> {
    let context = match id {
        "default" | "haiku" | "sonnet" | "opus" | "fable" => 1_000_000,
        "gpt-6.2-sol" | "gpt-6.1-terra" => 500_000,
        "gpt-6.2-astra" | "gpt-6-luna" => 272_000,
        _ => return None,
    };
    Some(GatewayLimits { context, output: 128_000 })
}

pub struct GatewayProvider<'a> {
    pub url: &'a str,
    pub id: Option<&'a str>,
    pub display_name: &'a str,
    pub key_reference: &'a str,
    pub model_ids: &'a [&'a str],
}

#[derive(Debug)]
pub struct ProviderDifference {
    /// RFC 6901 JSON Pointer to the field retained from the existing provider.
    pub path: String,
    pub kept: Value,
    pub proposed: Value,
}

#[derive(Debug)]
pub struct GatewayProviderReport {
    pub id: String,
    pub adopted: bool,
    pub differences: Vec<ProviderDifference>,
    /// Model IDs whose context is unknown to the gateway limits table.
    pub context_unknown: Vec<String>,
}

/// Stages a provider or fills missing fields of an existing provider. Existing values win.
pub fn write_gateway_provider(
    config: &mut Value,
    provider: GatewayProvider<'_>,
) -> Result<GatewayProviderReport, String> {
    let id = provider.id.unwrap_or(DEFAULT_GATEWAY_PROVIDER);
    validate_id(id, true)?;
    let url = provider.url.trim().trim_end_matches('/');
    http_url(url)?;
    let key = provider.key_reference;
    if !["{env:", "{file:"].iter().any(|prefix| {
        key.strip_prefix(prefix)
            .and_then(|s| s.strip_suffix('}'))
            .is_some_and(|s| !s.is_empty() && !s.contains(['{', '}']))
    }) {
        return Err("Use an OpenCode {env:NAME} or {file:PATH} key reference.".into());
    }
    let mut proposed = new_backend(provider.display_name, url, Some(key));
    let mut context_unknown = Vec::new();
    for model in provider.model_ids {
        validate_id(model, false)?;
        if proposed["models"].get(*model).is_some() {
            continue;
        }
        let name = match *model {
            "default" => "Default",
            "haiku" => "Haiku",
            "sonnet" => "Sonnet",
            "opus" => "Opus",
            "fable" => "Fable",
            "gpt-6.2-sol" => "GPT-6.2 Sol",
            "gpt-6.1-terra" => "GPT-6.1 Terra",
            "gpt-6.2-astra" => "GPT-6.2 Astra",
            "gpt-6-luna" => "GPT-6 Luna",
            _ => model,
        };
        let mut entry = json!({"name":name,"capabilities":{"tools":true,"input":["text","image"],"output":["text"]}});
        if let Some(limits) = gateway_limits(model) {
            entry["limit"] = json!({"context":limits.context,"output":limits.output});
        } else {
            context_unknown.push((*model).into());
        }
        proposed["models"][*model] = entry;
    }
    let providers = required_object(config, "providers")?;
    let mut report = GatewayProviderReport {
        id: id.into(),
        adopted: providers.contains_key(id),
        differences: vec![],
        context_unknown,
    };
    match providers.get_mut(id) {
        Some(existing) if !existing.is_object() => return Err("The existing provider is not an object.".into()),
        Some(existing) => fill(existing, proposed, &super::schema::pointer("/providers", id), &mut report.differences),
        None => {
            providers.insert(id.into(), proposed);
        }
    }
    Ok(report)
}

fn fill(existing: &mut Value, proposed: Value, path: &str, differences: &mut Vec<ProviderDifference>) {
    if let (Some(existing), Some(proposed)) = (existing.as_object_mut(), proposed.as_object()) {
        for (key, val) in proposed {
            if let Some(value) = existing.get_mut(key) {
                fill(value, val.clone(), &super::schema::pointer(path, key), differences);
            } else {
                existing.insert(key.clone(), val.clone());
            }
        }
    } else if *existing != proposed {
        let secret = path.ends_with("/apiKey") || path.ends_with("/settings");
        let preview = |value: &Value| if secret { json!("[redacted]") } else { value.clone() };
        differences.push(ProviderDifference {
            path: path.into(),
            kept: preview(existing),
            proposed: preview(&proposed),
        });
    }
}

/// Writes the selected agent fields, preserving other fields and agents.
pub fn write_agent(
    config: &mut Value,
    name: &str,
    model: &ModelRef,
    mode: AgentMode,
    permissions: Option<&Value>,
    description: Option<&str>,
) -> Result<(), String> {
    if !valid_worker_name(name) {
        return Err("Use letters, numbers, dots, dashes or underscores for the agent name.".into());
    }
    if let Some(permissions) = permissions {
        if !permissions.is_array() {
            return Err("Agent permissions must be an array.".into());
        }
    }
    let agent = required_object(config, "agents")?.entry(name).or_insert_with(|| json!({}));
    if !agent.is_object() {
        return Err("The existing agent is not an object.".into());
    }
    set_path(agent, &["model"], Some(json!(model.format())));
    agent["mode"] = mode.as_str().into();
    if let Some(permissions) = permissions {
        agent["permissions"] = permissions.clone();
    }
    if let Some(description) = description {
        set_path(agent, &["description"], Some(json!(description)));
    }
    Ok(())
}

/// Offers an agent under a new worker name, preserving any existing default and other entries.
pub fn write_agent_worker(file: &mut Value, name: &str, agent: &str, read_only: bool) -> Result<(), String> {
    if !valid_worker_name(name) || !valid_worker_name(agent) {
        return Err("Use letters, numbers, dots, dashes or underscores for the worker and agent names.".into());
    }
    let list = required_object(file, "workers")?;
    if list.contains_key(name) {
        return Err(format!("Worker \"{name}\" already exists."));
    }
    let mut entry = json!({"runs":"opencode","agent":agent});
    if read_only {
        entry["readOnly"] = true.into();
    }
    list.insert(name.into(), entry);
    Ok(())
}

/// Checks that the draft provider/model is present and enabled before staging a gateway agent.
pub fn check_gateway_agent_target(config: &Value, model: &ModelRef) -> Result<(), String> {
    let provider = &config["providers"][&model.provider];
    let entry = &provider["models"][&model.model];
    if !provider.is_object() || !entry.is_object() {
        return Err("The gateway provider/model is missing.".into());
    }
    if provider["disabled"] == true || entry["disabled"] == true {
        return Err("The gateway provider/model is disabled.".into());
    }
    Ok(())
}

/// A named OpenCode agent and its worker allowlist entry, staged together.
pub struct GatewayAgentWorker<'a> {
    pub agent: &'a str,
    pub worker: &'a str,
    pub model: &'a ModelRef,
    pub mode: AgentMode,
    pub permissions: &'a Value,
    pub description: Option<&'a str>,
    pub read_only: bool,
}

/// Stages both entries after checking names, the configured target, and read-only job permissions.
pub fn write_gateway_agent_worker(draft: &mut LocalDraft, setup: GatewayAgentWorker<'_>) -> Result<(), String> {
    check_gateway_agent_target(draft.opencode(), setup.model)?;
    if draft.opencode()["agents"].get(setup.agent).is_some() || super::BUILTIN_AGENTS.contains(&setup.agent) {
        return Err(format!("Agent \"{}\" already exists.", setup.agent));
    }
    let mut config = draft.opencode().clone();
    let mut workers = draft.workers().clone();
    write_agent(&mut config, setup.agent, setup.model, setup.mode, Some(setup.permissions), setup.description)?;
    if setup.read_only && !super::bridge_guarded_agent(&config["agents"][setup.agent]) {
        return Err("Read-only workers need approval or denial rules for both edits and shell commands.".into());
    }
    write_agent_worker(&mut workers, setup.worker, setup.agent, setup.read_only)?;
    *draft.opencode_mut() = config;
    *draft.workers_mut() = workers;
    Ok(())
}
