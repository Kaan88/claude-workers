use serde_json::{json, Map, Value};

pub const WORKER_MODELS: [&str; 4] = ["fable", "opus", "sonnet", "haiku"];
pub const DEFAULT_WORKER_AGENT: &str = "deepseek-flash";
pub const WORKER_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
pub const CODEX_EFFORTS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "ultra"];
pub const AGY_EFFORTS: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];
pub const CODEX_MODELS: [&str; 7] = [
    "gpt-6.2-sol",
    "gpt-6.2-astra",
    "gpt-6.1-terra",
    "gpt-6.1-sol",
    "gpt-6-astra",
    "gpt-6-sol",
    "gpt-6-luna",
];

fn entries(v: &Value) -> impl Iterator<Item = (&String, &Value)> {
    v.as_object().into_iter().flatten()
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn object_mut(value: &mut Value) -> &mut Map<String, Value> {
    if !value.is_object() {
        *value = json!({});
    }
    value.as_object_mut().expect("object")
}

fn required_object<'a>(
    value: &'a mut Value,
    key: &str,
) -> Result<&'a mut Map<String, Value>, String> {
    let value = value
        .as_object_mut()
        .ok_or("The configuration must be an object.")?
        .entry(key)
        .or_insert_with(|| json!({}));
    value
        .as_object_mut()
        .ok_or_else(|| format!("{key} must be an object."))
}

fn set_path(object: &mut Value, path: &[&str], value: Option<Value>) {
    fn edit(object: &mut Value, path: &[&str], value: Option<Value>) {
        let Some((key, tail)) = path.split_first() else {
            return;
        };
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerRuns {
    Claude,
    Codex,
    Antigravity,
    OpenCode,
}

impl WorkerRuns {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::OpenCode => "opencode",
        }
    }

    pub fn of(worker: &Value) -> Option<Self> {
        match text(&worker["runs"]) {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "antigravity" => Some(Self::Antigravity),
            "opencode" => Some(Self::OpenCode),
            _ => None,
        }
    }

    pub fn efforts(self) -> &'static [&'static str] {
        match self {
            Self::Codex => &CODEX_EFFORTS,
            Self::Antigravity => &AGY_EFFORTS,
            _ => &WORKER_EFFORTS,
        }
    }
}

pub fn valid_worker_name(name: &str) -> bool {
    valid_name(name, b"_.-")
}

pub fn valid_cli_model(name: &str) -> bool {
    valid_name(name, b"_.:-")
}

fn valid_name(name: &str, extra: &[u8]) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

/// Checks the on-disk shape and supplies an empty list if the workers field is absent.
pub fn workers_file(mut value: Value, path: &str) -> Result<Value, String> {
    let root = value.as_object_mut().ok_or_else(|| {
        format!("{path} does not hold a worker list (an object with \"workers\"). Fix or delete it, then reload.")
    })?;
    let list = root.entry("workers").or_insert_with(|| json!({})).as_object().ok_or_else(|| {
        format!("{path}: \"workers\" must be an object of named workers. Fix or delete the file, then reload.")
    })?;
    for (name, worker) in list {
        if !worker.is_object() {
            return Err(format!(
                "{path}: worker \"{name}\" is not an object. Fix or delete the file, then reload."
            ));
        }
    }
    Ok(value)
}

/// Applies Studio's worker save validation.
pub fn check_workers(file: &Value) -> Result<(), String> {
    if !file.is_object() || file.get("workers").is_some_and(|list| !list.is_object()) {
        return Err("The workers file must contain an object of named workers.".into());
    }
    if file
        .get("claudeMode")
        .is_some_and(|v| v != "json" && v != "cli")
    {
        return Err("Claude mode must be json or cli.".into());
    }
    if let Some(value) = file.get("maxContext").filter(|v| !v.is_null()) {
        if crate::json_compat::js_nonneg_safe_int(value).is_none() {
            return Err("Max context must be a whole number of tokens (0 for no cap).".into());
        }
    }
    for (name, worker) in entries(&file["workers"]) {
        let error = |message: &str| format!("Worker \"{name}\": {message}");
        if !valid_worker_name(name) {
            return Err(error(
                "use letters, numbers, dots, dashes or underscores for the name.",
            ));
        }
        if let Some(value) = worker.get("maxContext").filter(|v| !v.is_null()) {
            if crate::json_compat::js_nonneg_safe_int(value).is_none() {
                return Err(error(
                    "maxContext must be a whole number of tokens (0 for no cap).",
                ));
            }
        }
        let runs = WorkerRuns::of(worker)
            .ok_or_else(|| error("choose what runs it: Claude Code, the Codex CLI, the Antigravity CLI or an OpenCode agent."))?;
        let model = text(&worker["model"]);
        let effort = text(&worker["effort"]);
        match runs {
            WorkerRuns::Claude if !model.is_empty() && !WORKER_MODELS.contains(&model) => return Err(error("pick a Claude model.")),
            WorkerRuns::Codex if !model.is_empty() && !valid_cli_model(model) => {
                return Err(error("the Codex model is an id such as gpt-6.2-sol, or empty for Codex's own."))
            }
            WorkerRuns::Antigravity if !model.is_empty() && !valid_cli_model(model) => {
                return Err(error("the Antigravity model must be a model ID or left empty."))
            }
            WorkerRuns::Antigravity if !text(&worker["agent"]).is_empty() && !valid_worker_name(text(&worker["agent"])) => {
                return Err(error("enter an Antigravity agent name using letters, numbers, dots, dashes or underscores."))
            }
            WorkerRuns::OpenCode if text(&worker["agent"]).is_empty() => {
                return Err(error("pick the OpenCode agent it runs."))
            }
            WorkerRuns::OpenCode
                if !model.is_empty()
                    && (!model.split_once('/').is_some_and(|(p, m)| !p.is_empty() && !m.is_empty())
                        || model.contains('#')
                        || model.chars().any(char::is_whitespace)) =>
            {
                return Err(error("the model must look like provider/id."))
            }
            _ => {}
        }
        if runs != WorkerRuns::OpenCode && !effort.is_empty() && !runs.efforts().contains(&effort) {
            return Err(error(&format!("unknown effort \"{effort}\".")));
        }
    }
    if let Some(name) = default_worker(file) {
        if file["workers"].get(name).is_none() {
            return Err(format!("The default worker \"{name}\" is not in the list."));
        }
    }
    Ok(())
}

pub fn starter_workers() -> Value {
    json!({
      "cc-haiku": {"runs":"claude","model":"haiku","effort":"low","readOnly":true,"description":"Cheap and fast: bulk reading, searching and summaries."},
      "cc-sonnet": {"runs":"claude","model":"sonnet","description":"General worker: well-specified changes, tests, fixes with a known cause."},
      "cc-reviewer": {"runs":"claude","model":"opus","effort":"high","readOnly":true,"description":"Reviews code for correctness bugs.",
        "instructions":"You are a code reviewer. Report correctness bugs only, most severe first, each with file:line, what goes wrong and a concrete failing input. No style comments."}
    })
}

pub fn add_starter_workers(file: &mut Value) -> Result<usize, String> {
    let list = required_object(file, "workers")?;
    let size = list.len();
    for (name, worker) in entries(&starter_workers()) {
        list.entry(name).or_insert_with(|| worker.clone());
    }
    Ok(list.len() - size)
}

pub fn agent_worker(agent_name: &str, agent: &Value) -> Value {
    let mut entry = json!({ "runs":"opencode", "agent":agent_name });
    set_path(
        &mut entry,
        &["description"],
        agent.get("description").cloned(),
    );
    entry
}

pub fn add_worker(file: &mut Value, name: &str, worker: Value) -> Result<(), String> {
    let name = name.trim();
    check_workers(&json!({"workers":{ (name): &worker }}))?;
    insert_worker(file, name, worker)
}

pub fn insert_worker(file: &mut Value, name: &str, worker: Value) -> Result<(), String> {
    let previous_default = (WorkerRuns::of(&worker) == Some(WorkerRuns::OpenCode))
        .then(|| effective_default_worker(file).map(str::to_owned))
        .flatten();
    let list = required_object(file, "workers")?;
    if list.contains_key(name) {
        return Err(format!("Worker \"{name}\" already exists."));
    }
    list.insert(name.into(), worker);
    if let Some(previous) = previous_default {
        if effective_default_worker(file) != Some(previous.as_str()) {
            set_default_worker(file, Some(&previous));
        }
    }
    Ok(())
}

pub fn workers_of_agent<'a>(file: &'a Value, agent_name: &str) -> Vec<&'a str> {
    entries(&file["workers"])
        .filter(|(_, w)| w["runs"] == "opencode" && w["agent"] == agent_name)
        .map(|(name, _)| name.as_str())
        .collect()
}

/// Materializes the bridge's fallback worker and legacy Claude entries for the first save.
pub fn migrate_workers(legacy: &Value, agents: &Value, default_agent: &str) -> Value {
    let mut list = serde_json::Map::new();
    let default_agent = if default_agent.is_empty() {
        DEFAULT_WORKER_AGENT
    } else {
        default_agent
    };
    list.insert(
        default_agent.into(),
        agent_worker(default_agent, &agents[default_agent]),
    );
    for (name, worker) in
        entries(&legacy["workers"]).filter(|(name, w)| valid_worker_name(name) && w.is_object())
    {
        if name == default_agent {
            continue;
        }
        let mut entry = worker.clone();
        entry["runs"] = "claude".into();
        if !WORKER_MODELS.contains(&text(&entry["model"])) {
            entry["model"] = "sonnet".into();
        }
        if !WORKER_EFFORTS.contains(&text(&entry["effort"])) {
            set_path(&mut entry, &["effort"], None);
        }
        list.insert(name.clone(), entry);
    }
    json!({"default":default_agent,"workers":list})
}

#[derive(Debug)]
pub struct WorkerView<'a> {
    pub name: &'a str,
    pub runs: Option<WorkerRuns>,
    pub agent: Option<&'a str>,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub description: Option<&'a str>,
    pub instructions: Option<&'a str>,
    pub read_only: bool,
    pub enabled: bool,
    pub max_context: Option<u64>,
}

pub fn workers(file: &Value) -> Vec<WorkerView<'_>> {
    entries(&file["workers"])
        .map(|(name, w)| WorkerView {
            name,
            runs: WorkerRuns::of(w),
            agent: w["agent"].as_str(),
            model: w["model"].as_str(),
            effort: w["effort"].as_str(),
            description: w["description"].as_str(),
            instructions: w["instructions"].as_str(),
            read_only: w["readOnly"] == true,
            enabled: w["disabled"] != true,
            max_context: worker_max_context(w),
        })
        .collect()
}

pub fn default_max_context(file: &Value) -> Option<u64> {
    file.get("maxContext")
        .and_then(crate::json_compat::js_nonneg_safe_int)
        .filter(|n| *n > 0)
}

pub fn set_default_max_context(file: &mut Value, max_context: Option<u64>) {
    set_path(
        file,
        &["maxContext"],
        max_context.filter(|n| *n > 0).map(Value::from),
    );
}

pub fn worker_max_context(worker: &Value) -> Option<u64> {
    worker
        .get("maxContext")
        .and_then(crate::json_compat::js_nonneg_safe_int)
}

pub fn effective_max_context(file: &Value, worker: &Value) -> Option<u64> {
    match worker_max_context(worker) {
        Some(0) => None,
        Some(n) => Some(n),
        None => default_max_context(file),
    }
}

/// Parses token counts such as "400000", "400k", "1m", or "0". Empty input returns Ok(None).
pub fn parse_max_context_input(raw: &str) -> Result<Option<u64>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let (digits, mult) = if let Some(d) = trimmed.strip_suffix(['k', 'K']) {
        (d, 1_000u64)
    } else if let Some(d) = trimmed.strip_suffix(['m', 'M']) {
        (d, 1_000_000u64)
    } else {
        (trimmed, 1u64)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(
            "Enter a whole number of tokens (e.g. 400000 or 400k), 0 for no cap, or leave blank."
                .into(),
        );
    }
    let n = digits
        .parse::<u64>()
        .ok()
        .and_then(|v| v.checked_mul(mult))
        .filter(|&v| v <= crate::json_compat::MAX_SAFE_INTEGER)
        .ok_or_else(|| "Max context token count is too large.".to_owned())?;
    Ok(Some(n))
}

pub fn format_context_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        if tokens.is_multiple_of(1_000_000) {
            return format!("{}M", tokens / 1_000_000);
        }
        if tokens.is_multiple_of(100_000) {
            return format!("{:.1}M", tokens as f64 / 1_000_000.0);
        }
    }
    if tokens >= 1_000 {
        return format!("{}k", (tokens + 500) / 1_000);
    }
    tokens.to_string()
}

pub fn default_worker(file: &Value) -> Option<&str> {
    file["default"].as_str().filter(|s| !s.is_empty())
}

/// The bridge's runtime fallback uses the first enabled OpenCode worker, then the first valid enabled worker.
pub fn effective_default_worker(file: &Value) -> Option<&str> {
    let valid = |name: &str, worker: &Value| {
        valid_worker_name(name)
            && worker["disabled"] != true
            && match WorkerRuns::of(worker) {
                Some(WorkerRuns::OpenCode) => !text(&worker["agent"]).is_empty(),
                Some(_) => true,
                None => false,
            }
    };
    if let Some(name) = default_worker(file).filter(|name| valid(name, &file["workers"][*name])) {
        return Some(name);
    }
    let mut first = None;
    for (name, w) in entries(&file["workers"]).filter(|(name, w)| valid(name, w)) {
        if w["runs"] == "opencode" {
            return Some(name);
        }
        first.get_or_insert(name.as_str());
    }
    first
}

pub fn set_default_worker(file: &mut Value, name: Option<&str>) {
    set_path(file, &["default"], name.map(Value::from));
}

pub fn rename_worker(file: &mut Value, old: &str, new: &str) -> Result<(), String> {
    if !valid_worker_name(new) {
        return Err(
            "Use letters, numbers, dots, dashes or underscores for the worker name.".into(),
        );
    }
    if old == new {
        return Ok(());
    }
    let is_default = default_worker(file) == Some(old);
    let list = required_object(file, "workers")?;
    if list.contains_key(new) {
        return Err(format!("{new} is already in use."));
    }
    let index = list
        .keys()
        .position(|key| key == old)
        .ok_or_else(|| format!("{old} was not found."))?;
    let value = list.shift_remove(old).expect("located worker");
    list.shift_insert(index, new.into(), value);
    if is_default {
        set_default_worker(file, Some(new));
    }
    Ok(())
}

pub fn delete_worker(file: &mut Value, name: &str) {
    if let Some(list) = file.get_mut("workers").and_then(Value::as_object_mut) {
        list.shift_remove(name);
    }
    if default_worker(file) == Some(name) {
        set_default_worker(file, None);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerService {
    Separate,
    Personal,
}

pub fn worker_service(file: &Value) -> WorkerService {
    if file["magicContextInJobs"] == true {
        WorkerService::Personal
    } else {
        WorkerService::Separate
    }
}

pub fn set_worker_service(file: &mut Value, service: WorkerService) {
    set_path(
        file,
        &["magicContextInJobs"],
        (service == WorkerService::Personal).then(|| json!(true)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_mode_must_be_absent_or_an_explicit_transport() {
        for file in [
            json!({}),
            json!({"claudeMode":"json"}),
            json!({"claudeMode":"cli"}),
        ] {
            assert!(check_workers(&file).is_ok());
        }
        for invalid in [json!(null), json!(true), json!(""), json!("CLI")] {
            assert!(check_workers(&json!({"claudeMode":invalid})).is_err());
        }
    }

    #[test]
    fn worker_names_runners_models_efforts_and_starters_validate() {
        assert!(check_workers(&json!({"workers":starter_workers()})).is_ok());
        assert!(check_workers(
            &json!({"default":"f","workers":{"f":{"runs":"opencode","agent":"deepseek-flash","model":"deepseek/deepseek-flash","effort":"high"}}})
        )
        .is_ok());
        for (bad, err) in [
            (
                json!({"workers":{"bad name":{"runs":"claude","model":"haiku"}}}),
                "name",
            ),
            (
                json!({"workers":{"x":{"runs":"claude","model":"gpt"}}}),
                "model",
            ),
            (
                json!({"workers":{"x":{"runs":"claude","model":"opus","effort":"ultra"}}}),
                "effort",
            ),
            (json!({"workers":{"x":{"model":"opus"}}}), "what runs it"),
            (json!({"workers":{"x":{"runs":"opencode"}}}), "agent"),
            (
                json!({"workers":{"x":{"runs":"opencode","agent":"a","model":"no-slash"}}}),
                "provider/id",
            ),
            (json!({"default":"gone","workers":{}}), "default worker"),
            (json!({"workers":{"x":null}}), "what runs it"),
            (json!({"workers":{"x":"claude"}}), "what runs it"),
        ] {
            assert!(check_workers(&bad).unwrap_err().contains(err));
        }
    }

    #[test]
    fn malformed_workers_files_report_what_is_wrong() {
        assert_eq!(
            workers_file(json!({}), "The workers file").unwrap(),
            json!({"workers":{}})
        );
        let file = json!({"default":"a","workers":{"a":{"runs":"codex"}}});
        assert_eq!(
            workers_file(file.clone(), "The workers file").unwrap(),
            file
        );
        for v in [json!(null), json!([]), json!("text"), json!(5)] {
            assert!(workers_file(v, "w.json")
                .unwrap_err()
                .contains("w.json does not hold a worker list"));
        }
        for v in [json!([]), json!("x")] {
            assert!(workers_file(json!({"workers":v}), "w.json")
                .unwrap_err()
                .contains("\"workers\" must be an object"));
        }
        assert!(workers_file(json!({"workers":{"a":null}}), "w.json")
            .unwrap_err()
            .contains("worker \"a\" is not an object"));
    }

    #[test]
    fn legacy_workers_migrate_the_default_agent_and_claude_workers() {
        let legacy = json!({"workers":{"cc-sonnet":{"model":"sonnet"},"cc-reviewer":{"model":"opus","readOnly":true}}});
        let made = migrate_workers(
            &legacy,
            &json!({"deepseek-flash":{"description":"Cheap."},"other":{}}),
            "deepseek-flash",
        );
        assert_eq!(
            made,
            json!({"default":"deepseek-flash","workers":{
                "deepseek-flash":{"runs":"opencode","agent":"deepseek-flash","description":"Cheap."},
                "cc-sonnet":{"runs":"claude","model":"sonnet"},
                "cc-reviewer":{"runs":"claude","model":"opus","readOnly":true}
            }})
        );
        assert!(check_workers(&made).is_ok());
        assert_eq!(
            migrate_workers(&json!({}), &json!({}), "deepseek-flash"),
            json!({"default":"deepseek-flash","workers":{"deepseek-flash":{"runs":"opencode","agent":"deepseek-flash"}}})
        );
        assert_eq!(
            migrate_workers(&legacy, &json!({}), "deepseek-flash")["default"],
            "deepseek-flash"
        );
        assert_eq!(
            workers_of_agent(&made, "deepseek-flash"),
            ["deepseek-flash"]
        );
        assert!(workers_of_agent(&made, "other").is_empty());
    }

    #[test]
    fn max_context_enforces_js_max_safe_integer_and_integral_numbers() {
        let max = crate::json_compat::MAX_SAFE_INTEGER;
        assert_eq!(parse_max_context_input(&max.to_string()), Ok(Some(max)));
        assert!(parse_max_context_input(&(max + 1).to_string()).is_err());
        assert!(check_workers(&json!({"maxContext": max, "workers": {}})).is_ok());
        assert!(check_workers(&json!({"maxContext": max + 1, "workers": {}})).is_err());
        assert!(check_workers(
            &json!({"workers": {"cx": {"runs": "codex", "maxContext": max + 1}}})
        )
        .is_err());
        let integral_float: Value =
            serde_json::from_str(r#"{"maxContext": 400000.0, "workers": {}}"#).unwrap();
        assert!(check_workers(&integral_float).is_ok());
        assert_eq!(default_max_context(&integral_float), Some(400_000));
    }
}
