use super::{
    config::{entries, required_object, text, validate_id},
    discovery::{http_url, redact_url},
    new_backend, set_path,
    workers::{insert_worker, valid_worker_name},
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
    let url = normalized_endpoint(provider.url)?;
    let id = match provider.id {
        Some(id) => id,
        None => infer_provider_id(config, &url)?,
    }
    .to_owned();
    validate_id(&id, true)?;
    let key = provider.key_reference;
    if !["{env:", "{file:"].iter().any(|prefix| {
        key.strip_prefix(prefix)
            .and_then(|s| s.strip_suffix('}'))
            .is_some_and(|s| !s.is_empty() && !s.contains(['{', '}']))
    }) {
        return Err("Use an OpenCode {env:NAME} or {file:PATH} key reference.".into());
    }
    let stored_url = if url.query().is_some() { url.as_str() } else { url.as_str().trim_end_matches('/') };
    let mut proposed = new_backend(provider.display_name, stored_url, Some(key));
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
        let mut entry = json!({"name":name,"capabilities":{"input":["text"],"output":["text"]}});
        if let Some(limits) = gateway_limits(model) {
            entry["capabilities"] = json!({"tools":true,"input":["text","image"],"output":["text"]});
            entry["limit"] = json!({"context":limits.context,"output":limits.output});
        } else {
            context_unknown.push((*model).into());
        }
        proposed["models"][*model] = entry;
    }
    let providers = required_object(config, "providers")?;
    let mut report = GatewayProviderReport {
        id: id.clone(),
        adopted: providers.contains_key(&id),
        differences: vec![],
        context_unknown,
    };
    match providers.get_mut(&id) {
        Some(existing) if !existing.is_object() => return Err("The existing provider is not an object.".into()),
        Some(existing) => fill(existing, proposed, &super::schema::pointer("/providers", &id), &mut report.differences),
        None => {
            providers.insert(id, proposed);
        }
    }
    Ok(report)
}

fn normalized_endpoint(value: &str) -> Result<url::Url, String> {
    let mut url = http_url(value.trim())?;
    let path = url.path().trim_end_matches('/').to_owned();
    url.set_path(&path);
    url.set_fragment(None);
    Ok(url)
}

pub fn same_endpoint(current: &str, proposed: &str) -> bool {
    normalized_endpoint(current).ok().zip(normalized_endpoint(proposed).ok()).is_some_and(|(a, b)| a == b)
}

fn infer_provider_id<'a>(config: &'a Value, endpoint: &url::Url) -> Result<&'a str, String> {
    let providers = &config["providers"];
    let mut matches = entries(providers).filter(|(_, provider)| {
        normalized_endpoint(text(&provider["settings"]["baseURL"])).is_ok_and(|url| &url == endpoint)
    });
    if let Some((id, _)) = matches.next() {
        if matches.next().is_some() {
            return Err("Several providers match this gateway endpoint. Select a provider ID explicitly.".into());
        }
        return Ok(id);
    }
    if providers.get(DEFAULT_GATEWAY_PROVIDER).is_some() {
        return Err(format!("The {DEFAULT_GATEWAY_PROVIDER} provider already points to a different endpoint. Select a different provider ID."));
    }
    Ok(DEFAULT_GATEWAY_PROVIDER)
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
        let preview = |value: &Value| {
            if secret {
                json!("[redacted]")
            } else {
                difference_value(value, path.ends_with("/baseURL"))
            }
        };
        differences.push(ProviderDifference {
            path: path.into(),
            kept: preview(existing),
            proposed: preview(&proposed),
        });
    }
}

fn difference_value(value: &Value, endpoint: bool) -> Value {
    match value {
        Value::String(value) => {
            redact_url(value).map_or_else(|| if endpoint { json!("[redacted]") } else { json!(value) }, Value::from)
        }
        _ if endpoint => json!("[redacted]"),
        Value::Object(values) => Value::Object(
            values
                .iter()
                .map(|(key, value)| {
                    let safe = if super::schema::sensitive_key(key) {
                        json!("[redacted]")
                    } else {
                        difference_value(value, key == "baseURL")
                    };
                    (key.clone(), safe)
                })
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.iter().map(|value| difference_value(value, false)).collect()),
        _ => value.clone(),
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
    let mut entry = json!({"runs":"opencode","agent":agent});
    if read_only {
        entry["readOnly"] = true.into();
    }
    insert_worker(file, name, entry)
}

/// Checks that the draft provider/model is present and enabled before staging a gateway agent.
pub fn check_gateway_agent_target(config: &Value, model: &ModelRef) -> Result<(), String> {
    let provider = &config["providers"][&model.provider];
    let entry = &provider["models"][&model.model];
    if !provider.is_object() || !entry.is_object() {
        return Err("The gateway provider/model is missing.".into());
    }
    let listed = |key: &str| config[key].as_array().into_iter().flatten().any(|id| id == &model.provider);
    let allowlist = config["enabled_providers"].as_array().is_some_and(|list| !list.is_empty());
    if provider["disabled"] == true
        || entry["disabled"] == true
        || listed("disabled_providers")
        || allowlist && !listed("enabled_providers")
        || provider_policy_denies(config, &model.provider)
    {
        return Err("The gateway provider/model is disabled.".into());
    }
    Ok(())
}

fn provider_policy_denies(config: &Value, id: &str) -> bool {
    [&config["experimental"]["policies"], &config["policies"]]
        .into_iter()
        .flat_map(|policies| policies.as_array().into_iter().flatten())
        .rfind(|policy| {
            policy["action"] == "provider.use"
                && matches!(text(&policy["effect"]), "allow" | "deny")
                && policy["resource"].as_str().is_some_and(|pattern| provider_pattern_matches(pattern, id))
        })
        .is_some_and(|policy| policy["effect"] == "deny")
}

fn provider_pattern_matches(pattern: &str, id: &str) -> bool {
    if !pattern.contains(['*', '?']) {
        return pattern == id;
    }
    let mut regex = String::from("\\A");
    for literal in pattern.split_inclusive(['*', '?']) {
        if let Some(prefix) = literal.strip_suffix('*') {
            regex.push_str(&regex::escape(prefix));
            regex.push_str(".*");
        } else if let Some(prefix) = literal.strip_suffix('?') {
            regex.push_str(&regex::escape(prefix));
            regex.push('.');
        } else {
            regex.push_str(&regex::escape(literal));
        }
    }
    regex.push_str("\\z");
    regex::Regex::new(&regex).is_ok_and(|regex| regex.is_match(id))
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
