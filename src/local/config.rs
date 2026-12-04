use serde_json::{json, Map, Value};
use std::sync::LazyLock;

pub const COMPATIBLE_PACKAGE: &str = "@opencode/ai/providers/openai-compatible";
pub const BUILTIN_AGENTS: [&str; 4] = ["build", "plan", "general", "explore"];
pub const EFFORTS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
pub const MAGIC_PACKAGE: &str = "@cortexkit/opencode-magic-context";
pub const MAGIC_SKIP: &str = "<!-- magic-context: skip -->";

pub(super) fn entries(v: &Value) -> impl Iterator<Item = (&String, &Value)> {
    v.as_object().into_iter().flatten()
}

pub(super) fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
pub(super) fn strings(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(|x| x.as_str().map(str::to_owned)).collect()
}

pub(super) fn object_mut(value: &mut Value) -> &mut Map<String, Value> {
    if !value.is_object() {
        *value = json!({});
    }
    value.as_object_mut().expect("object")
}

pub(super) fn required_object<'a>(value: &'a mut Value, key: &str) -> Result<&'a mut Map<String, Value>, String> {
    let value =
        value.as_object_mut().ok_or("The configuration must be an object.")?.entry(key).or_insert_with(|| json!({}));
    value.as_object_mut().ok_or_else(|| format!("{key} must be an object."))
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ModelRef {
    pub provider: String,
    pub model: String,
    pub variant: String,
}

impl ModelRef {
    /// Reads both OpenCode model reference formats.
    pub fn parse(value: &Value) -> Self {
        if value.is_object() {
            return Self {
                provider: text(&value["providerID"]).into(),
                model: text(&value["model"]).into(),
                variant: text(&value["variant"]).into(),
            };
        }
        let mut parts = text(value).split('#');
        let reference = parts.next().unwrap_or_default();
        let variant = parts.next().unwrap_or_default();
        let (provider, model) = reference.split_once('/').unwrap_or(("", reference));
        Self { provider: provider.into(), model: model.into(), variant: variant.into() }
    }

    pub fn format(&self) -> String {
        let mut reference = self.base();
        if !reference.is_empty() && !self.variant.is_empty() {
            reference.push('#');
            reference.push_str(&self.variant);
        }
        reference
    }

    pub fn base(&self) -> String {
        if self.provider.is_empty() || self.model.is_empty() {
            String::new()
        } else {
            format!("{}/{}", self.provider, self.model)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningMode {
    Auto,
    Off,
    On,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reasoning {
    pub mode: ReasoningMode,
    pub levels: Vec<String>,
    pub default: String,
}

impl Reasoning {
    pub fn of(model: &Value) -> Self {
        let r = &model["capabilities"]["reasoning"];
        let mode = match r {
            Value::Null => ReasoningMode::Auto,
            _ if r["supported"] == true => ReasoningMode::On,
            _ => ReasoningMode::Off,
        };
        Self {
            mode,
            levels: if mode == ReasoningMode::On { strings(&r["effort"]) } else { vec![] },
            default: text(&model["settings"]["reasoningEffort"]).into(),
        }
    }

    pub fn apply(&self, model: &mut Value) {
        let mut default = self.default.as_str();
        let reasoning = match self.mode {
            ReasoningMode::Auto => None,
            ReasoningMode::Off => {
                default = "";
                Some(json!({"supported":false}))
            }
            ReasoningMode::On => {
                let existing = &model["capabilities"]["reasoning"];
                let mut next = if existing["supported"] == true { existing.clone() } else { json!({}) };
                next["supported"] = true.into();
                let mut levels = Vec::new();
                for level in &self.levels {
                    if !levels.contains(&level) {
                        levels.push(level);
                    }
                }
                levels.sort_by_key(|s| EFFORTS.iter().position(|e| e == *s).map_or(0, |i| i + 1));
                set_path(&mut next, &["effort"], (!levels.is_empty()).then(|| json!(levels)));
                if !levels.is_empty() && !self.levels.iter().any(|l| l == default) {
                    default = "";
                }
                Some(next)
            }
        };
        set_path(model, &["capabilities", "reasoning"], reasoning);
        set_path(model, &["settings", "reasoningEffort"], Some(json!(default)));
    }
}

pub fn has_vision(model: &Value) -> bool {
    model["capabilities"]["input"].as_array().is_some_and(|a| a.iter().any(|m| m == "image"))
}

pub fn set_vision(model: &mut Value, enabled: bool) {
    let mut input = model["capabilities"]["input"].as_array().cloned().unwrap_or_else(|| vec![json!("text")]);
    if enabled {
        input.push(json!("image"));
        let mut seen = std::collections::HashSet::new();
        input.retain(|m| seen.insert(m.clone()));
    } else {
        input.retain(|m| m != "image");
    }
    set_path(model, &["capabilities", "input"], Some(json!(input)));
}

/// Updates a form field, clearing null or empty strings and pruning empty objects.
pub fn set_path(object: &mut Value, path: &[&str], value: Option<Value>) {
    fn edit(object: &mut Value, path: &[&str], value: Option<Value>) {
        let Some((key, tail)) = path.split_first() else { return };
        if tail.is_empty() {
            if let Some(value) = value {
                object_mut(object).insert((*key).into(), value);
            } else if let Some(map) = object.as_object_mut() {
                map.shift_remove(*key);
            }
        } else if value.is_some() || object.get(*key).is_some_and(Value::is_object) {
            let map = object_mut(object);
            let child = map.entry(*key).or_insert_with(|| json!({}));
            edit(child, tail, value);
            if child.as_object().is_some_and(Map::is_empty) {
                map.shift_remove(*key);
            }
        }
    }
    edit(object, path, value.filter(|v| !v.is_null() && v != ""));
}

/// Parses Studio's token abbreviations. Empty is None and invalid input is NaN.
pub fn parse_tokens(text: &str) -> Option<f64> {
    static PATTERN: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^([0-9]+(?:\.[0-9]+)?)([km]?)$").unwrap());
    let text: String = text.to_lowercase().chars().filter(|c| !c.is_whitespace() && *c != ',' && *c != '_').collect();
    if text.is_empty() {
        return None;
    }
    let Some(parts) = PATTERN.captures(&text) else { return Some(f64::NAN) };
    let number = parts[1].parse::<f64>().unwrap_or(f64::NAN);
    Some(
        (number
            * match &parts[2] {
                "k" => 1024.0,
                "m" => 1048576.0,
                _ => 1.0,
            })
        .round(),
    )
}

pub fn format_tokens(value: Option<u64>) -> String {
    let Some(value) = value else { return String::new() };
    let digits = value.to_string();
    let mut formatted = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index != 0 && (digits.len() - index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(digit);
    }
    formatted
}

pub struct BackendPreset {
    pub key: &'static str,
    pub label: &'static str,
    pub id: &'static str,
    pub name: &'static str,
    pub url: &'static str,
}

pub const BACKEND_PRESETS: [BackendPreset; 5] = [
    BackendPreset {
        key: "lmstudio",
        label: "LM Studio",
        id: "lmstudio",
        name: "LM Studio",
        url: "http://127.0.0.1:1234/v1",
    },
    BackendPreset { key: "ollama", label: "Ollama", id: "ollama", name: "Ollama", url: "http://127.0.0.1:11434/v1" },
    BackendPreset {
        key: "llamacpp",
        label: "llama.cpp server",
        id: "llamacpp",
        name: "llama.cpp",
        url: "http://127.0.0.1:8080/v1",
    },
    BackendPreset { key: "vllm", label: "vLLM", id: "vllm", name: "vllm", url: "http://127.0.0.1:8000/v1" },
    BackendPreset {
        key: "custom",
        label: "Other OpenAI-compatible server",
        id: "local",
        name: "Local server",
        url: "http://127.0.0.1:8000/v1",
    },
];

pub fn new_backend(name: &str, url: &str, api_key: Option<&str>) -> Value {
    let mut provider = json!({ "name":name, "package":COMPATIBLE_PACKAGE, "settings":{"baseURL":url},
        "compatibility":{"maxTokensField":"max_tokens"}, "models":{} });
    set_path(&mut provider, &["settings", "apiKey"], api_key.map(Value::from));
    provider
}

pub fn free_id(base: &str, taken: &Map<String, Value>) -> String {
    if !taken.contains_key(base) {
        return base.into();
    }
    (2..).map(|n| format!("{base}-{n}")).find(|id| !taken.contains_key(id)).expect("free id")
}

pub(super) fn validate_id(id: &str, provider: bool) -> Result<(), String> {
    if id.is_empty()
        || id.contains('#')
        || provider && id.contains('/')
        || ["__proto__", "constructor", "prototype"].contains(&id)
    {
        return Err(format!("Use an ID without #{}.", if provider { " or /" } else { "" }));
    }
    Ok(())
}

#[derive(Clone)]
pub struct ProviderView<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub base_url: Option<&'a str>,
    pub api_key: Option<&'a str>,
    pub enabled: bool,
    pub models: Vec<ModelView<'a>>,
}

#[derive(Debug, Clone)]
pub struct ModelView<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub server_id: &'a str,
    pub context: Option<u64>,
    pub output: Option<u64>,
    pub capabilities: Option<&'a Value>,
    pub enabled: bool,
}

pub fn providers(config: &Value) -> Vec<ProviderView<'_>> {
    entries(&config["providers"])
        .map(|(id, p)| ProviderView {
            id,
            name: p["name"].as_str().filter(|s| !s.is_empty()).unwrap_or(id),
            base_url: p["settings"]["baseURL"].as_str(),
            api_key: p["settings"]["apiKey"].as_str(),
            enabled: p["disabled"] != true,
            models: entries(&p["models"])
                .map(|(id, m)| ModelView {
                    id,
                    name: m["name"].as_str().filter(|s| !s.is_empty()).unwrap_or(id),
                    server_id: m["modelID"].as_str().filter(|s| !s.is_empty()).unwrap_or(id),
                    context: m["limit"]["context"].as_u64(),
                    output: m["limit"]["output"].as_u64(),
                    capabilities: m.get("capabilities"),
                    enabled: m["disabled"] != true,
                })
                .collect(),
        })
        .collect()
}

pub fn default_model(config: &Value) -> ModelRef {
    ModelRef::parse(&config["model"])
}
pub fn set_default_model(config: &mut Value, model: &ModelRef) {
    set_path(config, &["model"], Some(json!(model.format())));
}

pub fn default_agent(config: &Value) -> Option<&str> {
    config["default_agent"].as_str().filter(|a| !a.is_empty())
}
pub fn set_default_agent(config: &mut Value, agent: Option<&str>) {
    set_path(config, &["default_agent"], agent.map(Value::from));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentMode {
    Subagent,
    Primary,
    All,
}

impl AgentMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Subagent => "subagent",
            Self::Primary => "primary",
            Self::All => "all",
        }
    }

    pub fn of(agent: &Value) -> Self {
        match text(&agent["mode"]) {
            "subagent" => Self::Subagent,
            "primary" => Self::Primary,
            _ => Self::All,
        }
    }
}

#[derive(Debug)]
pub struct AgentView<'a> {
    pub name: &'a str,
    pub model: ModelRef,
    pub mode: AgentMode,
    pub description: Option<&'a str>,
    pub permissions: Option<&'a Value>,
    pub hidden: bool,
    pub enabled: bool,
    pub builtin: bool,
}

pub fn agents(config: &Value) -> Vec<AgentView<'_>> {
    entries(&config["agents"])
        .map(|(name, agent)| AgentView {
            name,
            model: ModelRef::parse(&agent["model"]),
            mode: AgentMode::of(agent),
            description: agent["description"].as_str(),
            permissions: agent.get("permissions"),
            hidden: agent["hidden"] == true,
            enabled: agent["disabled"] != true,
            builtin: BUILTIN_AGENTS.contains(&name.as_str()),
        })
        .collect()
}

pub fn agent_choices(config: &Value) -> Vec<&str> {
    let mut names = BUILTIN_AGENTS.to_vec();
    for name in entries(&config["agents"]).map(|(name, _)| name.as_str()).chain(default_agent(config)) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditPolicy {
    Allow,
    Ask,
    Deny,
}

pub fn edit_policy(agent: &Value) -> EditPolicy {
    let last =
        agent["permissions"].as_array().into_iter().flatten().rfind(|r| r["action"] == "edit" && r["resource"] == "*");
    match last.map(|r| text(&r["effect"])) {
        Some("deny") => EditPolicy::Deny,
        Some("ask") => EditPolicy::Ask,
        _ => EditPolicy::Allow,
    }
}

fn preset_rules(policy: EditPolicy) -> Vec<Value> {
    let actions: &[&str] = match policy {
        EditPolicy::Allow => return vec![],
        EditPolicy::Ask => &["edit", "shell"],
        EditPolicy::Deny => &["edit", "shell", "subagent"],
    };
    let effect = if policy == EditPolicy::Deny { "deny" } else { "ask" };
    let mut rules: Vec<_> =
        actions.iter().map(|action| json!({"action":action,"resource":"*","effect":effect})).collect();
    // The equivalent '**' rule marks the full prefix as preset-owned across JSON round trips.
    // Keep the '*' rules for bridge versions whose global check looks for that exact resource.
    rules.push(json!({"action":"edit","resource":"**","effect":effect}));
    rules
}

pub fn set_edit_policy(agent: &mut Value, policy: EditPolicy) {
    let old: &[Value] = agent["permissions"].as_array().map_or(&[], Vec::as_slice);
    let owner_rules = [EditPolicy::Ask, EditPolicy::Deny]
        .into_iter()
        .find_map(|preset| old.strip_prefix(preset_rules(preset).as_slice()))
        .unwrap_or(old);
    let mut rules = preset_rules(policy);
    rules.extend_from_slice(owner_rules);
    set_path(agent, &["permissions"], (!rules.is_empty()).then(|| json!(rules)));
}

pub fn is_read_only(agent: &Value) -> bool {
    edit_policy(agent) == EditPolicy::Deny
}
pub fn set_read_only(agent: &mut Value, on: bool) {
    set_edit_policy(agent, if on { EditPolicy::Deny } else { EditPolicy::Allow });
}

/// Checks the global rules and later exceptions. The bridge reevaluates project overrides at run time.
pub fn bridge_guarded_agent(agent: &Value) -> bool {
    let Some(rules) = agent["permissions"].as_array().or_else(|| agent["permission"].as_array()) else {
        return false;
    };
    [("edit", "write"), ("shell", "bash")].into_iter().all(|(action, alias)| {
        let global = |action: &str| {
            rules.iter().rposition(|r| (r["action"] == action || r["action"] == "*") && r["resource"] == "*")
        };
        let Some(index) = global(action).or_else(|| global(alias)) else { return false };
        matches!(text(&rules[index]["effect"]), "ask" | "deny")
            && !rules[index + 1..]
                .iter()
                .any(|r| r["effect"] == "allow" && [action, alias, "*"].contains(&text(&r["action"])))
    })
}

/// Adds a provider draft using Studio's preset name and free-ID rules.
pub fn add_backend(
    config: &mut Value,
    preset: &BackendPreset,
    name: &str,
    url: &str,
    api_key: Option<&str>,
) -> Result<String, String> {
    let url = url.trim().trim_end_matches('/');
    super::discovery::http_url(url)?;
    validate_id(preset.id, true)?;
    let name = if name.trim().is_empty() { preset.name } else { name.trim() };
    let providers = required_object(config, "providers")?;
    let id = free_id(preset.id, providers);
    providers.insert(id.clone(), new_backend(name, url, api_key.map(str::trim)));
    Ok(id)
}

pub fn add_model(config: &mut Value, provider: &str, model: &str) -> Result<(), String> {
    let model = model.trim();
    validate_id(model, false)?;
    let provider = config.get_mut("providers").and_then(|p| p.get_mut(provider)).ok_or("Provider not found.")?;
    let models = required_object(provider, "models")?;
    if models.contains_key(model) {
        return Err("That model is already listed.".into());
    }
    let value = super::model_entry(&super::ServedModel { id: model.into(), ..Default::default() });
    models.insert(model.into(), value);
    Ok(())
}

pub fn duplicate_model(config: &mut Value, provider: &str, model: &str) -> Result<String, String> {
    let provider = config.get_mut("providers").and_then(|p| p.get_mut(provider)).ok_or("Provider not found.")?;
    let models = required_object(provider, "models")?;
    let mut copy = models.get(model).filter(|m| m.is_object()).cloned().ok_or("Model not found.")?;
    if text(&copy["modelID"]).is_empty() {
        copy["modelID"] = model.into();
    }
    let id = free_id(&format!("{model}-copy"), models);
    models.insert(id.clone(), copy);
    Ok(id)
}

/// Studio's provider rename preserves the default reference, including effort.
pub fn rename_provider(config: &mut Value, id: &str, new_id: &str) -> Result<(), String> {
    validate_id(new_id, true)?;
    let mut default = default_model(config);
    let table = required_object(config, "providers")?;
    rename_entry(table, id, new_id)?;
    if default.provider == id && id != new_id {
        default.provider = new_id.into();
        set_default_model(config, &default);
    }
    Ok(())
}

pub fn delete_provider(config: &mut Value, id: &str) {
    if let Some(table) = config.get_mut("providers").and_then(Value::as_object_mut) {
        table.shift_remove(id);
    }
    if default_model(config).provider == id {
        set_path(config, &["model"], None);
    }
}

/// A renamed model keeps sending its old ID to the server.
pub fn rename_model(config: &mut Value, provider: &str, id: &str, new_id: &str) -> Result<(), String> {
    validate_id(new_id, false)?;
    if id == new_id {
        return Ok(());
    }
    let mut default = default_model(config);
    let provider_entry = config.get_mut("providers").and_then(|p| p.get_mut(provider)).ok_or("Provider not found.")?;
    let models = required_object(provider_entry, "models")?;
    if !models.get(id).is_some_and(Value::is_object) {
        return Err("Model not found.".into());
    }
    rename_entry(models, id, new_id)?;
    let model = models.get_mut(new_id).expect("renamed model");
    if text(&model["modelID"]).is_empty() {
        model["modelID"] = id.into();
    }
    if default.provider == provider && default.model == id {
        // Studio clears the old effort on a model rename.
        default.model = new_id.into();
        default.variant.clear();
        set_default_model(config, &default);
    }
    Ok(())
}

pub fn delete_model(config: &mut Value, provider: &str, id: &str) {
    if let Some(table) = config
        .get_mut("providers")
        .and_then(|p| p.get_mut(provider))
        .and_then(|p| p.get_mut("models"))
        .and_then(Value::as_object_mut)
    {
        table.shift_remove(id);
    }
    let default = default_model(config);
    if default.provider == provider && default.model == id {
        set_path(config, &["model"], None);
    }
}

pub fn delete_agent(config: &mut Value, name: &str) {
    if let Some(table) = config.get_mut("agents").and_then(Value::as_object_mut) {
        table.shift_remove(name);
    }
    if default_agent(config) == Some(name) {
        set_default_agent(config, None);
    }
}

pub(super) fn rename_entry(table: &mut Map<String, Value>, old: &str, new: &str) -> Result<(), String> {
    if old == new {
        return Ok(());
    }
    if table.contains_key(new) {
        return Err(format!("{new} is already in use."));
    }
    let index = table.keys().position(|key| key == old).ok_or_else(|| format!("{old} was not found."))?;
    let value = table.shift_remove(old).expect("located entry");
    table.shift_insert(index, new.into(), value);
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextSelection {
    Magic,
    Native,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextMode {
    Magic,
    Native,
    Both,
    None,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ContextState {
    pub magic: bool,
    pub spec: String,
    pub native: bool,
    pub mode: ContextMode,
}

fn plugin_name(value: &Value) -> &str {
    match value {
        Value::String(s) => s,
        Value::Array(a) => a.first().map_or("", text),
        _ => text(&value["package"]),
    }
}
fn is_magic(value: &Value) -> bool {
    let name = plugin_name(value);
    name.strip_prefix(MAGIC_PACKAGE).is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('@'))
}

pub(super) struct MagicPlugin {
    key: &'static str,
    index: usize,
    entry: Value,
}

pub(super) fn magic_plugins(config: &Value) -> Vec<MagicPlugin> {
    ["plugins", "plugin"]
        .into_iter()
        .flat_map(|key| {
            config[key]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .filter(|(_, entry)| is_magic(entry))
                .map(move |(index, entry)| MagicPlugin { key, index, entry: entry.clone() })
        })
        .collect()
}

pub fn context_state(config: &Value) -> ContextState {
    let spec = ["plugins", "plugin"]
        .iter()
        .flat_map(|k| config[*k].as_array().into_iter().flatten())
        .find(|p| is_magic(p))
        .map_or("", plugin_name);
    let magic = !spec.is_empty();
    let native = config["compaction"]["auto"] != false;
    let mode = match (magic, native) {
        (true, false) => ContextMode::Magic,
        (false, true) => ContextMode::Native,
        (true, true) => ContextMode::Both,
        (false, false) => ContextMode::None,
    };
    ContextState { magic, native, mode, spec: spec.into() }
}

pub fn set_context_mode(config: &mut Value, mode: ContextSelection, spec: Option<&str>) {
    let existing = magic_plugins(config);
    apply_context_mode(config, mode, &existing, spec);
}

pub(super) fn apply_context_mode(
    config: &mut Value,
    mode: ContextSelection,
    plugins: &[MagicPlugin],
    spec: Option<&str>,
) {
    let key = if config["plugin"].is_array() && !config["plugins"].is_array() { "plugin" } else { "plugins" };
    for k in ["plugins", "plugin"] {
        if let Some(entries) = config.get_mut(k).and_then(Value::as_array_mut) {
            entries.retain(|p| !is_magic(p));
            if entries.is_empty() {
                object_mut(config).shift_remove(k);
            }
        }
    }
    let magic = mode == ContextSelection::Magic;
    if magic {
        let fallback = [MagicPlugin { key, index: 0, entry: spec.unwrap_or(MAGIC_PACKAGE).into() }];
        for MagicPlugin { key, index, entry } in if plugins.is_empty() { &fallback[..] } else { plugins } {
            if !config[*key].is_array() {
                config[*key] = json!([]);
            }
            let list = config[*key].as_array_mut().expect("plugin list");
            list.insert((*index).min(list.len()), entry.clone());
        }
    }
    set_path(config, &["compaction", "auto"], Some(json!(!magic)));
    set_path(config, &["compaction", "prune"], magic.then(|| json!(false)));
}

pub fn skips_magic(agent: &Value) -> bool {
    text(&agent["system"]).contains(MAGIC_SKIP)
}

pub fn set_skip_magic(agent: &mut Value, on: bool) {
    let was = text(&agent["system"]);
    let next = if !on {
        was.replace(MAGIC_SKIP, "").trim().to_owned()
    } else if was.contains(MAGIC_SKIP) {
        was.into()
    } else if was.is_empty() {
        MAGIC_SKIP.into()
    } else {
        format!("{was}\n\n{MAGIC_SKIP}")
    };
    set_path(agent, &["system"], Some(json!(next)));
}

pub fn restart_warning(active: Option<usize>) -> String {
    match active {
        None => "The OpenCode service is not answering. Restarting starts a fresh one.".into(),
        Some(0) => "No session is working right now. The service stops and starts again; plugins, MCP servers and providers are started anew.".into(),
        Some(n) => format!("{n} session{} working right now and will be interrupted. Jobs started through the bridge are picked up again afterwards; anything else has to be continued by hand.", if n == 1 { " is" } else { "s are" }),
    }
}
