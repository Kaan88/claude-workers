use serde_json::{json, Value};

use super::{config::required_object, *};

pub fn edit_provider(
    config: &mut Value,
    previous: Option<&str>,
    id: &str,
    name: &str,
    endpoint: &str,
    credential: Option<Option<&str>>,
) -> Result<(), String> {
    super::config::validate_id(id, true)?;
    super::discovery::http_url(endpoint)?;
    let endpoint = endpoint.trim_end_matches('/');
    if let Some(previous) = previous {
        rename_provider(config, previous, id)?;
        let p = &mut config["providers"][id];
        set_path(p, &["name"], Some(json!(name)));
        set_path(p, &["settings", "baseURL"], Some(json!(endpoint)));
        if let Some(key) = credential {
            set_path(p, &["settings", "apiKey"], key.map(Value::from));
        }
    } else {
        let providers = required_object(config, "providers")?;
        if providers.contains_key(id) {
            return Err("That provider ID is already in use.".into());
        }
        providers.insert(id.into(), new_backend(name, endpoint, credential.flatten()));
    }
    Ok(())
}

pub fn display_endpoint(value: &str) -> String {
    super::discovery::redact_url(value).unwrap_or_else(|| "No URL".into())
}

pub fn valid_endpoint(value: &str) -> bool {
    super::discovery::http_url(value).is_ok()
}

#[derive(Debug)]
pub struct RefChange {
    pub owner: String,
    pub target: ModelRef,
}

fn target_matches(target: &ModelRef, provider: &str, model: Option<&str>) -> bool {
    target.provider == provider && model.is_none_or(|id| target.model == id)
}

pub fn model_references(draft: &LocalDraft, provider: &str, model: Option<&str>) -> Vec<RefChange> {
    let config = draft.opencode();
    let workers = draft.workers();
    let mut result = vec![];
    let mut add = |owner: String, value: &Value| {
        let target = ModelRef::parse(value);
        if target_matches(&target, provider, model) {
            result.push(RefChange { owner, target });
        }
    };
    for key in ["model", "small_model"] {
        add(format!("OpenCode {key}"), &config[key]);
    }
    for (name, agent) in super::config::entries(&config["agents"]) {
        add(format!("Agent {name}"), &agent["model"]);
    }
    for (name, worker) in super::config::entries(&workers["workers"]).filter(|(_, w)| w["runs"] == "opencode") {
        add(format!("Worker {name} override"), &worker["model"]);
    }
    result
}

/// Updates named references after a rename, or clears them as part of reviewed removal.
pub fn rewrite_model_refs(
    draft: &mut LocalDraft,
    provider: &str,
    model: Option<&str>,
    replacement: Option<(&str, Option<&str>)>,
) {
    let edit = |object: &mut Value, key: &str| {
        let mut target = ModelRef::parse(&object[key]);
        if target_matches(&target, provider, model) {
            let value = replacement.map(|(pid, mid)| {
                target.provider = pid.into();
                if let Some(mid) = mid {
                    target.model = mid.into();
                }
                if object[key].is_object() {
                    let mut existing = object[key].clone();
                    existing["providerID"] = json!(target.provider);
                    existing["model"] = json!(target.model);
                    existing
                } else {
                    json!(target.format())
                }
            });
            set_path(object, &[key], value);
        }
    };
    let config = draft.opencode_mut();
    edit(config, "model");
    edit(config, "small_model");
    if let Some(agents) = config.get_mut("agents").and_then(Value::as_object_mut) {
        for (_, agent) in agents {
            edit(agent, "model");
        }
    }
    if let Some(workers) = draft.workers_mut().get_mut("workers").and_then(Value::as_object_mut) {
        for (_, worker) in workers.iter_mut().filter(|(_, w)| w["runs"] == "opencode") {
            edit(worker, "model");
        }
    }
}

pub fn checked_token_count(value: &str) -> Result<Option<Value>, String> {
    if value.trim().is_empty() {
        return Ok(None);
    }
    let count = parse_tokens(value)
        .filter(|n| *n >= 1.0 && n.fract() == 0.0 && *n < u64::MAX as f64)
        .ok_or("Enter a positive whole token count or leave it unset.")?;
    Ok(Some(json!(count as u64)))
}
