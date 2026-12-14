use super::config::{self, entries, set_path, text, ModelRef, Reasoning, ReasoningMode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServedModel {
    pub id: String,
    pub name: String,
    pub loaded: Option<bool>,
    pub context: Option<u64>,
    pub vision: Option<bool>,
    pub tools: Option<bool>,
}

pub fn normalise_listing(body: &Value, native: bool) -> Vec<ServedModel> {
    body["data"]
        .as_array()
        .or_else(|| body["models"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m["id"].as_str()?;
            if native && m["type"] == "embeddings" {
                return None;
            }
            let capabilities = m["capabilities"].as_array();
            Some(ServedModel {
                id: id.into(),
                name: [m["meta"]["label"].as_str(), m["display_name"].as_str()]
                    .into_iter()
                    .flatten()
                    .find(|name| !name.is_empty())
                    .unwrap_or(id)
                    .into(),
                loaded: native.then(|| m["state"] == "loaded"),
                context: native
                    .then(|| {
                        ["loaded_context_length", "max_context_length"]
                            .into_iter()
                            .find_map(|k| m[k].as_u64().filter(|n| *n > 0))
                    })
                    .flatten(),
                vision: native
                    .then(|| m["type"] == "vlm" || capabilities.is_some_and(|a| a.iter().any(|v| v == "vision"))),
                tools: capabilities.filter(|_| native).map(|a| a.iter().any(|v| v == "tool_use")),
            })
        })
        .collect()
}

#[derive(Debug, Default)]
pub struct SyncPlan {
    pub add: Vec<ServedModel>,
    pub update: Vec<SyncUpdate>,
    pub missing: Vec<String>,
}

#[derive(Debug)]
pub struct SyncUpdate {
    pub id: String,
    pub server: ServedModel,
    pub context: Option<(Option<u64>, u64)>,
    pub vision: Option<(bool, bool)>,
    pub tools: Option<(Option<bool>, bool)>,
}

impl SyncUpdate {
    pub fn changed(&self) -> bool {
        self.context.is_some() || self.vision.is_some() || self.tools.is_some()
    }
}

pub fn plan_sync(configured: &Value, listing: &[ServedModel]) -> SyncPlan {
    fn server_id<'a>(id: &'a str, model: &'a Value) -> &'a str {
        model["modelID"].as_str().filter(|id| !id.is_empty()).unwrap_or(id)
    }
    let by_server_id: HashMap<_, _> = entries(configured).map(|(id, m)| (server_id(id, m), id)).collect();
    let served: HashSet<_> = listing.iter().map(|m| m.id.as_str()).collect();
    let mut plan = SyncPlan::default();
    for model in listing {
        let Some(&id) = by_server_id.get(model.id.as_str()) else {
            plan.add.push(model.clone());
            continue;
        };
        let current = &configured[id];
        let context = current["limit"]["context"].as_u64();
        let vision = config::has_vision(current);
        let tools = current["capabilities"]["tools"].as_bool();
        plan.update.push(SyncUpdate {
            id: id.clone(),
            server: model.clone(),
            context: model.context.filter(|n| *n > 0 && Some(*n) != context).map(|n| (context, n)),
            vision: model.vision.filter(|v| *v != vision).map(|v| (vision, v)),
            tools: model.tools.filter(|v| *v && Some(*v) != tools).map(|v| (tools, v)),
        });
    }
    plan.missing =
        entries(configured).filter(|(id, m)| !served.contains(server_id(id, m))).map(|(id, _)| id.clone()).collect();
    plan
}

pub fn model_entry(model: &ServedModel) -> Value {
    let mut entry = json!({
        "name": if model.name.is_empty() { &model.id } else { &model.name },
        "capabilities": {
            "tools": model.tools.unwrap_or(true),
            "input": if model.vision == Some(true) { vec!["text","image"] } else { vec!["text"] },
            "output": ["text"],
        }
    });
    if let Some(context) = model.context.filter(|n| *n > 0) {
        entry["limit"] = json!({"context":context,"output":context.min(32768)});
    }
    entry
}

#[derive(Debug, Default)]
pub struct SyncSelection {
    pub add: Vec<String>,
    pub update: Vec<String>,
    pub remove: Vec<String>,
}

pub fn apply_sync(models: &mut Value, plan: &SyncPlan, selection: &SyncSelection) -> Result<(), String> {
    for id in &selection.add {
        config::validate_id(id, false)?;
    }
    let models = config::object_mut(models);
    for id in &selection.add {
        if let Some(model) = plan.add.iter().find(|s| s.id == *id) {
            models.entry(id).or_insert_with(|| model_entry(model));
        }
    }
    for id in &selection.update {
        let Some(update) = plan.update.iter().find(|s| s.id == *id) else { continue };
        let model = models.entry(id).or_insert_with(|| json!({}));
        if let Some((_, context)) = update.context {
            set_path(model, &["limit", "context"], Some(json!(context)));
            if model["limit"]["output"].as_u64().is_some_and(|n| n > context) {
                set_path(model, &["limit", "output"], Some(json!(context)));
            }
        }
        if let Some((_, vision)) = update.vision {
            config::set_vision(model, vision);
        }
        if let Some((_, tools)) = update.tools {
            set_path(model, &["capabilities", "tools"], Some(json!(tools)));
        }
    }
    for id in &selection.remove {
        models.shift_remove(id);
    }
    Ok(())
}

pub fn sync_provider(
    config: &mut Value,
    provider: &str,
    plan: &SyncPlan,
    selection: &SyncSelection,
) -> Result<(), String> {
    let default = config::default_model(config);
    let entry = config.get_mut("providers").and_then(|p| p.get_mut(provider)).ok_or("Provider not found.")?;
    apply_sync(&mut entry["models"], plan, selection)?;
    if default.provider == provider && selection.remove.contains(&default.model) {
        config::set_default_model(config, &ModelRef::default());
    }
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct CatalogModel {
    pub provider: String,
    pub id: String,
    pub name: String,
    pub variants: Vec<String>,
    pub context: Option<u64>,
    pub free: bool,
    pub local: bool,
}

pub fn is_free_model(model: &Value) -> bool {
    model["providerID"] == "opencode"
        && (text(&model["id"]).to_ascii_lowercase().ends_with("-free")
            || model["cost"].as_array().into_iter().flatten().all(|cost| {
                ["input", "output"].into_iter().all(|k| cost[k].is_null() || cost[k].as_f64() == Some(0.0))
            }))
}

pub fn is_local_url(url: &str) -> bool {
    let Ok(url) = url::Url::parse(url) else { return false };
    let Some(host) = url.host_str() else { return false };
    host.starts_with("localhost")
        || !host.contains('.')
        || host.ends_with(".local")
        || ["127.", "10.", "192.168."].iter().any(|prefix| host.starts_with(prefix))
        || host
            .strip_prefix("172.")
            .and_then(|rest| rest.split_once('.'))
            .and_then(|(octet, _)| octet.parse::<u8>().ok())
            .is_some_and(|n| (16..=31).contains(&n))
}

pub fn parse_catalog(json: &str) -> Result<Vec<CatalogModel>, String> {
    let value: Value = serde_json::from_str(json).map_err(|e| format!("Invalid OpenCode model list: {e}"))?;
    Ok(value
        .as_array()
        .or_else(|| value["data"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m["id"].as_str()?;
            let provider = m["providerID"].as_str()?;
            if m["enabled"] == false || m["type"].as_str().is_some_and(|ty| !ty.is_empty() && ty != "chat") {
                return None;
            }
            Some(CatalogModel {
                provider: provider.into(),
                id: id.into(),
                name: m["name"].as_str().filter(|s| !s.is_empty()).unwrap_or(id).into(),
                variants: m["variants"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v["id"].as_str().map(str::to_owned))
                    .collect(),
                context: workers_core::json_compat::js_positive_safe_int(&m["limit"]["context"]),
                free: is_free_model(m),
                local: is_local_url(text(&m["settings"]["baseURL"])),
            })
        })
        .collect())
}

#[derive(Debug)]
pub struct ModelChoice {
    pub reference: String,
    pub provider: String,
    pub label: String,
    pub variants: Vec<String>,
    pub disabled: bool,
    pub missing: bool,
}

pub fn model_choices(config: &Value, live: &[CatalogModel], selected: &ModelRef) -> Vec<ModelChoice> {
    let mut choices: HashMap<_, _> = live
        .iter()
        .map(|m| {
            let reference = format!("{}/{}", m.provider, m.id);
            (
                reference.clone(),
                ModelChoice {
                    reference,
                    provider: m.provider.clone(),
                    label: picker_label(&m.name, &m.id),
                    variants: m.variants.clone(),
                    disabled: false,
                    missing: false,
                },
            )
        })
        .collect();
    for p in config::providers(config) {
        for m in p.models {
            let reference = format!("{}/{}", p.id, m.id);
            let reasoning = Reasoning::of(&config["providers"][p.id]["models"][m.id]);
            let variants = if reasoning.mode == ReasoningMode::On && !reasoning.levels.is_empty() {
                reasoning.levels
            } else {
                choices.get(&reference).map(|m| m.variants.clone()).unwrap_or_default()
            };
            choices.insert(
                reference.clone(),
                ModelChoice {
                    reference,
                    provider: p.id.into(),
                    label: picker_label(m.name, m.id),
                    variants,
                    disabled: !m.enabled,
                    missing: false,
                },
            );
        }
    }
    let selected_ref = selected.base();
    let missing = !selected_ref.is_empty() && !choices.contains_key(&selected_ref);
    let mut out: Vec<_> = choices.into_values().filter(|m| !m.disabled || m.reference == selected_ref).collect();
    out.sort_by(|a, b| {
        compare_labels(&a.provider, &b.provider)
            .then_with(|| compare_labels(&a.label, &b.label))
            .then_with(|| a.reference.cmp(&b.reference))
    });
    if missing {
        out.push(ModelChoice {
            label: format!("{selected_ref} (not found)"),
            reference: selected_ref,
            provider: selected.provider.clone(),
            variants: vec![],
            disabled: false,
            missing: true,
        });
    }
    out
}

fn picker_label(name: &str, id: &str) -> String {
    if name.is_empty() || name == id {
        id.into()
    } else {
        format!("{name} · {id}")
    }
}

fn compare_labels(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase().cmp(&b.to_lowercase())
}

#[derive(Debug, Clone)]
pub struct ImportCandidate {
    pub reference: String,
    pub provider: String,
    pub id: String,
    pub label: String,
    pub name: String,
    pub local: bool,
    pub exists: bool,
}

pub fn agent_name_for(id: &str) -> String {
    let mut name = String::new();
    let mut separator = false;
    for c in id.rsplit('/').next().unwrap_or_default().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
            if separator {
                name.push('-');
            }
            separator = false;
            name.push(c);
        } else {
            separator = true;
        }
    }
    let name = name.trim_start_matches(|c: char| !c.is_ascii_alphanumeric()).trim_end_matches('-');
    if name.is_empty() {
        "model".into()
    } else {
        name.into()
    }
}

fn model_line(model: &CatalogModel) -> ((&str, String), Vec<u64>, bool) {
    let mut name = Vec::new();
    let mut version = Vec::new();
    let mut dated = false;
    for token in model.id.split(['-', '/']) {
        if token.len() == 8 && token.bytes().all(|b| b.is_ascii_digit()) {
            dated = token != "00000000";
        } else {
            let part = token.strip_prefix(['v', 'V']).unwrap_or(token);
            let numbers: Result<Vec<u64>, _> = part.split('.').map(str::parse).collect();
            match numbers {
                Ok(parts) if part.bytes().all(|b| b.is_ascii_digit() || b == b'.') => version.extend(parts),
                _ => name.push(token),
            }
        }
    }
    ((&model.provider, name.join("-")), version, dated)
}

pub fn import_candidates(models: &[CatalogModel], agents: &Value) -> Vec<ImportCandidate> {
    let used: HashSet<_> = entries(agents).map(|(_, a)| ModelRef::parse(&a["model"]).base()).collect();
    let mut taken: Map<String, Value> =
        config::BUILTIN_AGENTS.iter().map(|name| (name.to_string(), Value::Null)).collect();
    taken.extend(entries(agents).map(|(n, _)| (n.clone(), Value::Null)));
    let mut best = HashMap::new();
    let mut picks = Vec::new();
    for (i, model) in models.iter().enumerate().filter(|(_, m)| !m.free) {
        if model.local {
            picks.push(i);
            continue;
        }
        let (line, version, dated) = model_line(model);
        let entry = best.entry(line).or_insert_with(|| (i, version.clone(), dated));
        // Comparing integer components lexicographically also prefers an explicit trailing zero.
        if version > entry.1 || (version == entry.1 && entry.2 && !dated) {
            *entry = (i, version, dated);
        }
    }
    picks.extend(best.into_values().map(|(i, _, _)| i));
    picks.sort_unstable();
    picks.sort_by(|&a, &b| {
        compare_labels(&models[a].provider, &models[b].provider)
            .then_with(|| compare_labels(&models[a].id, &models[b].id))
    });
    picks
        .into_iter()
        .map(|i| {
            let m = &models[i];
            let reference = format!("{}/{}", m.provider, m.id);
            let name = config::free_id(&agent_name_for(&m.id), &taken);
            taken.insert(name.clone(), Value::Null);
            ImportCandidate {
                exists: used.contains(&reference),
                reference,
                provider: m.provider.clone(),
                id: m.id.clone(),
                label: if m.name.is_empty() { m.id.clone() } else { m.name.clone() },
                name,
                local: m.local,
            }
        })
        .collect()
}

pub fn import_candidates_for_config(live: &[CatalogModel], config: &Value) -> Vec<ImportCandidate> {
    let mut models = live.to_vec();
    let known: HashSet<_> = live.iter().map(|m| (m.provider.as_str(), m.id.as_str())).collect();
    for p in config::providers(config) {
        for m in p.models {
            if m.enabled && !known.contains(&(p.id, m.id)) {
                models.push(CatalogModel {
                    provider: p.id.into(),
                    id: m.id.into(),
                    name: m.name.into(),
                    local: is_local_url(p.base_url.unwrap_or_default()),
                    ..Default::default()
                });
            }
        }
    }
    import_candidates(&models, &config["agents"])
}

/// Validates the whole selection before adding any agent, including collisions in the selection.
pub fn import_agents(
    config: &mut Value,
    picks: &[(&ImportCandidate, &str)],
    mode: config::AgentMode,
    policy: config::EditPolicy,
) -> Result<(), String> {
    let mut names = HashSet::new();
    for (_, name) in picks {
        let name = name.trim();
        if !super::valid_worker_name(name) {
            return Err(format!(
                "\"{name}\" isn't a valid agent name: use letters, numbers, dots, dashes or underscores."
            ));
        }
        if config["agents"].get(name).is_some() || config::BUILTIN_AGENTS.contains(&name) || !names.insert(name) {
            return Err(format!("The name \"{name}\" is already used."));
        }
    }
    if picks.is_empty() {
        return Ok(());
    }
    let agents = config::required_object(config, "agents")?;
    for (candidate, name) in picks {
        let label = &candidate.label;
        let provider = &candidate.provider;
        let description = if label.to_lowercase().contains(&provider.to_lowercase()) {
            format!("Runs {label}.")
        } else {
            format!("Runs {label} ({provider}).")
        };
        let mut agent = json!({"model":candidate.reference,"mode":mode.as_str(),"description":description});
        config::set_edit_policy(&mut agent, policy);
        agents.insert(name.trim().into(), agent);
    }
    Ok(())
}
