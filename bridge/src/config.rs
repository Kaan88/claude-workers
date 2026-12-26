use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};
use workers_core::{
    paths::home_path,
    quota::{quota_plan, quota_text, WorkerQuotas},
    workers::{
        valid_cli_model, valid_worker_name, WorkerRuns, AGY_EFFORTS, CODEX_EFFORTS,
        DEFAULT_WORKER_AGENT, WORKER_EFFORTS, WORKER_MODELS,
    },
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const MIN_MS: u64 = 60 * 1000;
pub const MAX_TIMEOUT_MS: u64 = 4 * 60 * MIN_MS;
#[allow(dead_code)] // Used in Phase 1b job lifecycle
pub const KEEP_MS: u64 = 24 * 60 * MIN_MS;
pub const LOST_KEEP_MS: u64 = 24 * 60 * MIN_MS;
pub const SLOT_BEAT_MS: u64 = 5000;
pub const SLOT_STALE_MS: u64 = 30000;
pub const MESSAGE_RELAY_MS: u64 = 15000;
pub const DEFAULT_GROUP_MS: u64 = 5000;
pub const MAX_GROUP_MS: u64 = 30000;

pub const CLAUDE_PROVIDER: &str = "claude-code";
pub const CODEX_PROVIDER: &str = "codex";
pub const AGY_PROVIDER: &str = "antigravity";
pub const AGY_MISSING: &str = "the Antigravity CLI (agy) was not found; set AGY_EXE";

pub const EFFORT_LADDER: &[&str] = &[
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];
pub const FALLBACK_EFFORTS: &[&str] = &["none", "low", "high", "max"];

/// Formats a floating-point number the way JavaScript's `String(n)` does for config values
/// (e.g. `3600.0` -> `"3600"`, `0.5` -> `"0.5"`).
pub fn js_num(n: f64) -> String {
    let n = if n == 0.0 { 0.0 } else { n };
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// Parses an environment variable as a finite number >= `min`, falling back to `fallback`.
/// Matches `server.mjs:envNumber`.
pub fn env_number(raw: Option<&str>, fallback: f64, min: f64) -> f64 {
    let Some(raw) = raw else {
        return fallback;
    };
    if raw.is_empty() {
        return fallback;
    }
    let trimmed = raw.trim();
    let n = if trimmed.is_empty() {
        0.0
    } else {
        match trimmed.parse::<f64>() {
            Ok(v) => v,
            Err(_) => return fallback,
        }
    };
    if n.is_finite() && n >= min {
        n
    } else {
        fallback
    }
}

/// The longest one `result` call may wait, in seconds: a day. A larger setting would overflow the
/// clock on some systems.
const MAX_WAIT_SECS: f64 = 86_400.0;

pub fn wait_limit(env_val: Option<f64>) -> f64 {
    match env_val {
        Some(v) if v.is_finite() && v > 0.0 => v.min(MAX_WAIT_SECS),
        _ => 50.0,
    }
}

#[test]
fn a_huge_wait_setting_is_capped_and_a_usual_one_is_kept() {
    assert_eq!(wait_limit(Some(1e25)), MAX_WAIT_SECS);
    assert_eq!(wait_limit(Some(21_600.0)), 21_600.0);
    assert_eq!(wait_limit(Some(0.0)), 50.0);
    assert_eq!(wait_limit(None), 50.0);
}

pub fn group_window_ms(raw: Option<&str>) -> u64 {
    env_number(raw, DEFAULT_GROUP_MS as f64, 0.0)
        .min(MAX_GROUP_MS as f64)
        .floor() as u64
}

pub fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &c) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if c != b'-' {
                return false;
            }
        } else if !c.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

pub fn is_valid_session_id(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 128 {
        return false;
    }
    b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

pub fn has_control_char(s: &str) -> bool {
    s.chars().any(|c| (c as u32) <= 0x1f)
}

pub fn is_valid_effort_token(s: &str) -> bool {
    !s.is_empty() && s.len() <= 16 && s.bytes().all(|b| b.is_ascii_alphabetic())
}

pub fn is_valid_job_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("job_") else {
        return false;
    };
    let Some((pid_part, tail)) = rest.split_once('_') else {
        return false;
    };
    if pid_part.is_empty()
        || !pid_part
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return false;
    }
    match tail.split_once('-') {
        Some((num, slug)) => {
            !num.is_empty()
                && num.bytes().all(|b| b.is_ascii_digit())
                && !slug.is_empty()
                && slug
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        }
        None => !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()),
    }
}

pub fn is_short_job_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("job_") else {
        return false;
    };
    let Some((pid_part, num)) = rest.split_once('_') else {
        return false;
    };
    !pid_part.is_empty()
        && pid_part
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && !num.is_empty()
        && num.bytes().all(|b| b.is_ascii_digit())
}

pub fn runner_from_model(model: &str) -> WorkerRuns {
    let provider = model.split('/').next().unwrap_or("");
    match provider {
        AGY_PROVIDER => WorkerRuns::Antigravity,
        CODEX_PROVIDER => WorkerRuns::Codex,
        CLAUDE_PROVIDER => WorkerRuns::Claude,
        _ => WorkerRuns::OpenCode,
    }
}

pub fn agy_ref(worker: Option<&WorkerEntry>) -> String {
    let model = worker
        .map(|w| w.model.as_str())
        .filter(|m| !m.is_empty())
        .unwrap_or("default");
    format!("{AGY_PROVIDER}/{model}")
}

pub fn agy_model(r: &str) -> &str {
    let model = r.get(AGY_PROVIDER.len() + 1..).unwrap_or("");
    if model == "default" {
        ""
    } else {
        model
    }
}

pub fn codex_ref(w: &WorkerEntry) -> String {
    let model = if w.model.is_empty() {
        "default"
    } else {
        w.model.as_str()
    };
    format!("{CODEX_PROVIDER}/{model}")
}

pub fn codex_model(r: &str) -> &str {
    let base = r.split('#').next().unwrap_or(r);
    let id = base.get(CODEX_PROVIDER.len() + 1..).unwrap_or("");
    if id == "default" {
        ""
    } else {
        id
    }
}

pub fn worker_declines_edits(worker: Option<&WorkerEntry>, allow_edits: bool) -> bool {
    worker.is_some_and(|w| w.read_only) && allow_edits
}

pub const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
pub const CLAUDE_MIN_COMPACT_WINDOW: u64 = 100_000;

pub fn claude_model_window(model: &str) -> Option<u64> {
    match model.to_ascii_lowercase().as_str() {
        "fable" | "opus" | "sonnet" => Some(1_000_000),
        "haiku" => Some(200_000),
        _ => None,
    }
}

pub fn valid_max_context(value: &Value) -> Option<u64> {
    workers_core::json_compat::js_nonneg_safe_int(value)
}

/// Parses CLI or form token counts such as "400000", "400k", "1m", or "0".
/// Matches `worker-config.mjs:parseMaxContextInput`.
pub fn parse_max_context_input(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let (digits, mult) = if let Some(d) = s.strip_suffix(['k', 'K']) {
        (d, 1_000u64)
    } else if let Some(d) = s.strip_suffix(['m', 'M']) {
        (d, 1_000_000u64)
    } else {
        (s, 1u64)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(mult))
        .filter(|&n| n <= MAX_SAFE_INTEGER)
}

pub fn effective_max_context(worker: Option<&WorkerEntry>, default_max_context: u64) -> u64 {
    if let Some(cap) = worker.and_then(|w| w.max_context) {
        if cap <= MAX_SAFE_INTEGER {
            return cap;
        }
    }
    if default_max_context <= MAX_SAFE_INTEGER {
        default_max_context
    } else {
        0
    }
}

pub fn format_tokens(tokens: u64) -> String {
    if tokens == 0 {
        return String::new();
    }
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextCapResult {
    pub window: Option<u64>,
    pub cap: u64,
    pub effective_cap: Option<u64>,
    pub supported: bool,
    pub applied: bool,
    pub codex_limit: Option<u64>,
    pub opencode_limit: Option<u64>,
    pub env: Vec<(String, String)>,
    pub fact: String,
}

/// Computes effective context window, cap behavior, runner overrides and compact tool-description
/// text. Ports `worker-config.mjs:computeContextCap`.
pub fn compute_context_cap(
    runs: WorkerRuns,
    model: &str,
    window: Option<u64>,
    cap: u64,
    personal_opencode: bool,
) -> ContextCapResult {
    let win = window.filter(|&w| w > 0);
    let limit = if cap <= MAX_SAFE_INTEGER { cap } else { 0 };
    match runs {
        WorkerRuns::Codex => {
            let applied = limit > 0 && win.is_none_or(|w| w > limit);
            let effective_cap = if applied { Some(limit) } else { win };
            let fact = if applied {
                match win {
                    Some(w) => format!(
                        "context {}, compacts at {}",
                        format_tokens(w),
                        format_tokens(limit)
                    ),
                    None => format!("compacts at {}", format_tokens(limit)),
                }
            } else {
                win.map(|w| format!("context {}", format_tokens(w)))
                    .unwrap_or_default()
            };
            ContextCapResult {
                window: win,
                cap: limit,
                effective_cap,
                supported: true,
                applied,
                codex_limit: applied.then_some(limit),
                opencode_limit: None,
                env: Vec::new(),
                fact,
            }
        }
        WorkerRuns::OpenCode => {
            if personal_opencode {
                let fact = match win {
                    Some(w) if limit > 0 && w > limit => {
                        format!("context {}, not capped in personal mode", format_tokens(w))
                    }
                    Some(w) => format!("context {}", format_tokens(w)),
                    None => String::new(),
                };
                return ContextCapResult {
                    window: win,
                    cap: limit,
                    effective_cap: win,
                    supported: false,
                    applied: false,
                    codex_limit: None,
                    opencode_limit: None,
                    env: Vec::new(),
                    fact,
                };
            }
            let applied = limit > 0 && win.is_some_and(|w| w > limit);
            let effective_cap = if applied { Some(limit) } else { win };
            let fact = if applied {
                format!(
                    "context {}, compacts at {}",
                    format_tokens(win.unwrap_or(0)),
                    format_tokens(limit)
                )
            } else {
                win.map(|w| format!("context {}", format_tokens(w)))
                    .unwrap_or_default()
            };
            ContextCapResult {
                window: win,
                cap: limit,
                effective_cap,
                supported: true,
                applied,
                codex_limit: None,
                opencode_limit: applied.then_some(limit),
                env: Vec::new(),
                fact,
            }
        }
        WorkerRuns::Claude => {
            let resolved_win = win.or_else(|| claude_model_window(model));
            let applied = limit > 0 && resolved_win.is_none_or(|w| w > limit);
            let effective_cap = if applied { Some(limit) } else { resolved_win };
            let mut env_pairs = Vec::new();
            if applied {
                if limit >= CLAUDE_MIN_COMPACT_WINDOW {
                    env_pairs.push(("CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(), limit.to_string()));
                } else {
                    let pct = (((limit as f64) / (CLAUDE_MIN_COMPACT_WINDOW as f64)) * 100.0)
                        .floor()
                        .clamp(1.0, 100.0) as u64;
                    env_pairs.push((
                        "CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(),
                        CLAUDE_MIN_COMPACT_WINDOW.to_string(),
                    ));
                    env_pairs.push(("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE".into(), pct.to_string()));
                }
            }
            let fact = if applied {
                match resolved_win {
                    Some(w) => format!(
                        "context {}, compacts at {}",
                        format_tokens(w),
                        format_tokens(limit)
                    ),
                    None => format!("compacts at {}", format_tokens(limit)),
                }
            } else {
                resolved_win
                    .map(|w| format!("context {}", format_tokens(w)))
                    .unwrap_or_default()
            };
            ContextCapResult {
                window: resolved_win,
                cap: limit,
                effective_cap,
                supported: true,
                applied,
                codex_limit: None,
                opencode_limit: None,
                env: env_pairs,
                fact,
            }
        }
        WorkerRuns::Antigravity => {
            let fact = if limit > 0 {
                match win {
                    Some(w) => format!("context {}, cap not supported by agy", format_tokens(w)),
                    None => "context cap not supported by agy".into(),
                }
            } else {
                win.map(|w| format!("context {}", format_tokens(w)))
                    .unwrap_or_default()
            };
            ContextCapResult {
                window: win,
                cap: limit,
                effective_cap: win,
                supported: false,
                applied: false,
                codex_limit: None,
                opencode_limit: None,
                env: Vec::new(),
                fact,
            }
        }
    }
}

pub fn codex_home_dir() -> PathBuf {
    env::var("CODEX_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_path().join(".codex"))
}

struct CodexCacheModel {
    context_window: Option<u64>,
    default_reasoning_level: Option<String>,
}

fn codex_models_cache_at(home: &Path) -> HashMap<String, CodexCacheModel> {
    let mut models = HashMap::new();
    let file = home.join("models_cache.json");
    let Ok(raw_text) = fs::read_to_string(file) else {
        return models;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw_text) else {
        return models;
    };
    if let Some(arr) = val.get("models").and_then(Value::as_array) {
        for m in arr {
            let slug = m
                .get("slug")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if slug.is_empty() {
                continue;
            }
            let context_window = m
                .get("context_window")
                .and_then(workers_core::json_compat::js_positive_safe_int);
            let default_reasoning_level = m
                .get("default_reasoning_level")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_ascii_lowercase());
            if context_window.is_some() || default_reasoning_level.is_some() {
                models.insert(
                    slug.to_ascii_lowercase(),
                    CodexCacheModel {
                        context_window,
                        default_reasoning_level,
                    },
                );
            }
        }
    }
    models
}

fn codex_default_model_at(home: &Path) -> String {
    codex_top_level_string_at(home, "model")
}

/// Use the selected profile when present. Quoted keys, comments and multiline
/// strings must be interpreted by TOML, never by searching individual lines.
fn codex_top_level_string_at(home: &Path, key: &str) -> String {
    let Some(config) = fs::read_to_string(home.join("config.toml"))
        .ok()
        .and_then(|text| toml::from_str::<toml::Table>(&text).ok())
    else {
        return String::new();
    };
    let profile = config
        .get("profile")
        .and_then(toml::Value::as_str)
        .and_then(|name| config.get("profiles")?.get(name));
    profile
        .and_then(|p| p.get(key))
        .or_else(|| config.get(key))
        .and_then(toml::Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn codex_cache_lookup_at(home: &Path, model: &str) -> Option<CodexCacheModel> {
    let id = {
        let trimmed = model.trim();
        if trimmed.is_empty() {
            codex_default_model_at(home)
        } else {
            trimmed.to_string()
        }
    };
    if id.is_empty() {
        return None;
    }
    codex_models_cache_at(home).remove(&id.to_ascii_lowercase())
}

/// Reads the known context window for a Codex model from `CODEX_HOME/models_cache.json`
/// (falling back to the top-level `model` in `CODEX_HOME/config.toml`).
/// Matches `server.mjs:codexModelWindow`.
pub fn codex_model_window(model: &str) -> Option<u64> {
    codex_cache_lookup_at(&codex_home_dir(), model).and_then(|e| e.context_window)
}

/// Reads the known default reasoning effort for a Codex model from `CODEX_HOME/models_cache.json`
/// (falling back to the top-level `model` in `CODEX_HOME/config.toml`).
pub fn codex_model_default_effort_at(home: &Path, model: &str) -> Option<String> {
    // Codex applies a top-level `model_reasoning_effort` in config.toml before the model's own default.
    let configured = codex_top_level_string_at(home, "model_reasoning_effort");
    if !configured.is_empty() {
        return Some(configured);
    }
    codex_cache_lookup_at(home, model).and_then(|e| e.default_reasoning_level)
}

pub fn codex_model_default_effort(model: &str) -> Option<String> {
    codex_model_default_effort_at(&codex_home_dir(), model)
}

pub fn owner_model_context(cfg: &Value, r: &str) -> Option<u64> {
    let (provider, id) = r.split_once('/')?;
    if provider.is_empty() || id.is_empty() {
        return None;
    }
    for key in ["providers", "provider"] {
        if let Some(ctx) = cfg
            .get(key)
            .and_then(|p| p.get(provider))
            .and_then(|p| p.get("models"))
            .and_then(|m| m.get(id))
            .and_then(|m| m.get("limit"))
            .and_then(|l| l.get("context"))
            .and_then(workers_core::json_compat::js_positive_safe_int)
        {
            return Some(ctx);
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerEntry {
    pub name: String,
    pub runs: WorkerRuns,
    pub read_only: bool,
    pub description: String,
    pub model: String,
    pub effort: String,
    pub agent: String,
    pub instructions: String,
    pub network: bool,
    pub max_context: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct WorkerSettings {
    /// Preserves insertion order from `workers.json`.
    pub workers: Vec<WorkerEntry>,
    pub def: String,
    #[allow(dead_code)] // Used in Phase 1b/2 Claude runner
    pub accounts: Vec<String>,
    #[allow(dead_code)] // Used in Phase 1b/2 Claude runner
    pub use_account: String,
    pub claude_mode: String,
    pub magic: bool,
    pub quota_reserve: f64,
    pub max_context: u64,
}

impl Default for WorkerSettings {
    fn default() -> Self {
        Self {
            workers: Vec::new(),
            def: String::new(),
            accounts: Vec::new(),
            use_account: "same".into(),
            claude_mode: "json".into(),
            magic: false,
            quota_reserve: 0.0,
            max_context: 0,
        }
    }
}

impl WorkerSettings {
    pub fn get(&self, name: &str) -> Option<&WorkerEntry> {
        self.workers.iter().find(|w| w.name == name)
    }

    pub fn names(&self) -> Vec<&str> {
        self.workers.iter().map(|w| w.name.as_str()).collect()
    }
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

fn js_string_or_empty(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

/// Ports `worker-config.mjs:readWorker`.
pub fn read_worker(name: &str, w: &Value, legacy: bool) -> Option<WorkerEntry> {
    let obj = w.as_object()?;
    if !valid_worker_name(name) {
        return None;
    }
    if obj.get("disabled").is_some_and(is_js_truthy) {
        return None;
    }
    let runs_str = if legacy {
        "claude"
    } else {
        obj.get("runs").and_then(Value::as_str).unwrap_or("")
    };
    let runs = match runs_str {
        "claude" => WorkerRuns::Claude,
        "codex" => WorkerRuns::Codex,
        "antigravity" => WorkerRuns::Antigravity,
        "opencode" => WorkerRuns::OpenCode,
        _ => return None,
    };
    let read_only = obj.get("readOnly").is_some_and(is_js_truthy);
    let description: String = js_string_or_empty(obj.get("description"))
        .chars()
        .take(200)
        .collect();
    let raw_model = obj.get("model").and_then(Value::as_str).unwrap_or("");
    let raw_effort = obj.get("effort").and_then(Value::as_str).unwrap_or("");
    let raw_agent = obj.get("agent").and_then(Value::as_str).unwrap_or("");
    let instructions = js_string_or_empty(obj.get("instructions"));
    let network = obj.get("network") == Some(&Value::Bool(true));
    let max_context = obj.get("maxContext").and_then(valid_max_context);

    match runs {
        WorkerRuns::Claude => Some(WorkerEntry {
            name: name.into(),
            runs,
            read_only,
            description,
            model: if WORKER_MODELS.contains(&raw_model) {
                raw_model.into()
            } else {
                "sonnet".into()
            },
            effort: if WORKER_EFFORTS.contains(&raw_effort) {
                raw_effort.into()
            } else {
                String::new()
            },
            agent: String::new(),
            instructions,
            network: false,
            max_context,
        }),
        WorkerRuns::Codex => Some(WorkerEntry {
            name: name.into(),
            runs,
            read_only,
            description,
            model: if valid_cli_model(raw_model) {
                raw_model.into()
            } else {
                String::new()
            },
            effort: if CODEX_EFFORTS.contains(&raw_effort) {
                raw_effort.into()
            } else {
                String::new()
            },
            agent: String::new(),
            instructions,
            network,
            max_context,
        }),
        WorkerRuns::Antigravity => Some(WorkerEntry {
            name: name.into(),
            runs,
            read_only,
            description,
            model: if valid_cli_model(raw_model) {
                raw_model.into()
            } else {
                String::new()
            },
            effort: if AGY_EFFORTS.contains(&raw_effort) {
                raw_effort.into()
            } else {
                String::new()
            },
            agent: if valid_worker_name(raw_agent) {
                raw_agent.into()
            } else {
                String::new()
            },
            instructions,
            network,
            max_context,
        }),
        WorkerRuns::OpenCode => {
            if raw_agent.is_empty() {
                return None;
            }
            let model = raw_model.split('#').next().unwrap_or("").to_string();
            Some(WorkerEntry {
                name: name.into(),
                runs,
                read_only,
                description,
                model,
                effort: raw_effort.into(),
                agent: raw_agent.into(),
                instructions: String::new(),
                network: false,
                max_context,
            })
        }
    }
}

/// Ports `worker-config.mjs:implicitWorkers`.
pub fn implicit_workers(default_agent: &str, legacy: &Value) -> Value {
    let mut map = Map::new();
    map.insert(
        default_agent.into(),
        serde_json::json!({ "runs": "opencode", "agent": default_agent }),
    );
    if let Some(workers) = legacy.get("workers").and_then(Value::as_object) {
        for (name, worker) in workers {
            if name == default_agent {
                continue;
            }
            if let Some(obj) = worker.as_object() {
                let mut cloned = obj.clone();
                cloned.insert("runs".into(), Value::String("claude".into()));
                map.insert(name.clone(), Value::Object(cloned));
            } else {
                map.insert(name.clone(), worker.clone());
            }
        }
    }
    let mut root = Map::new();
    root.insert("workers".into(), Value::Object(map));
    Value::Object(root)
}

/// Ports `worker-config.mjs:workerSettings`.
pub fn worker_settings(raw: &Value) -> WorkerSettings {
    let mut workers = Vec::new();
    if let Some(map) = raw.get("workers").and_then(Value::as_object) {
        for (name, worker) in map {
            if let Some(entry) = read_worker(name, worker, false) {
                workers.push(entry);
            }
        }
    }
    let raw_def = raw.get("default").and_then(Value::as_str);
    let def = raw_def
        .filter(|name| workers.iter().any(|w| w.name == *name))
        .map(str::to_string)
        .or_else(|| {
            workers
                .iter()
                .find(|w| w.runs == WorkerRuns::OpenCode)
                .map(|w| w.name.clone())
        })
        .or_else(|| workers.first().map(|w| w.name.clone()))
        .unwrap_or_default();

    let accounts = raw
        .get("claudeAccounts")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let use_account = raw
        .get("claudeWorkersUse")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("same")
        .to_string();

    let magic = raw.get("magicContextInJobs") == Some(&Value::Bool(true));

    let quota_reserve = raw
        .get("quotaReserve")
        .and_then(Value::as_f64)
        .filter(|&n| n.is_finite() && (0.0..=100.0).contains(&n))
        .unwrap_or(0.0);

    let max_context = raw
        .get("maxContext")
        .and_then(valid_max_context)
        .unwrap_or(0);

    WorkerSettings {
        workers,
        def,
        accounts,
        use_account,
        claude_mode: raw
            .get("claudeMode")
            .map_or("json", |v| v.as_str().unwrap_or(""))
            .into(),
        magic,
        quota_reserve,
        max_context,
    }
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogModel {
    #[serde(rename = "ref")]
    pub model_ref: String,
    pub provider: String,
    pub id: String,
    #[serde(default)]
    pub efforts: Vec<String>,
    #[serde(default)]
    pub free: bool,
    #[serde(default)]
    pub local: bool,
    #[serde(default)]
    pub offline: bool,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub context: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogAgent {
    pub name: String,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub mode: String,
    pub guarded: Option<bool>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Catalog {
    #[serde(default)]
    pub at: u64,
    pub models: Vec<CatalogModel>,
    pub agents: Vec<CatalogAgent>,
    pub default_model: Option<String>,
}

pub struct Config {
    pub home: PathBuf,
    pub workers_home: PathBuf,
    pub workers_home_overridden: bool,
    pub workers_file: PathBuf,
    pub legacy_workers_file: PathBuf,
    pub state_dir: PathBuf,
    pub quota_file: PathBuf,
    pub opencode_db: PathBuf,
    pub opencode_src: PathBuf,
    pub model_limits_file: PathBuf,
    pub block_file: PathBuf,

    pub opencode_exe: String,
    pub claude_exe: String,
    pub codex_exe: String,
    pub agy_exe: String,

    pub default_agent: String,
    pub readonly_agent: String,
    pub default_model: String,

    pub allow_any: bool,
    pub allow_nested: bool,
    pub inside_worker_env: String,
    pub tasks_on: bool,
    pub task_poll_ms: u64,
    pub look_again_ms: u64,

    pub timeout_ms: u64,
    pub idle_ms: u64,
    pub tool_idle_ms: u64,
    #[allow(dead_code)] // Used in Phase 1b+ job lifecycle
    pub probe_ms: u64,
    pub max_concurrent: usize,
    pub local_concurrent: usize,
    #[allow(dead_code)] // Used in Phase 1b job admission
    pub min_free_mb: u64,
    #[allow(dead_code)] // Used in Phase 1b job admission
    pub test_free_mb: Option<String>,
    #[allow(dead_code)] // Used in Phase 1b reply capping
    pub max_reply: usize,
    pub keep_days: f64,
    pub wait_env: Option<f64>,
    pub group_ms: u64,
    pub progress_ms: u64,
    #[allow(dead_code)] // Used in Phase 1b graceful shutdown
    pub shutdown_ms: u64,

    pub include_free: bool,
    pub keep_old: bool,
    pub exclude_re: Option<fancy_regex::Regex>,
    pub exclude_error: Option<String>,

    // Caches
    workers_cache_key: String,
    pub opencode_mcp: Option<crate::opencode_mcp::Host>,
    workers_cache: WorkerSettings,
    block_mtime: i128,
    blocked: HashSet<String>,
    pub catalog: Option<Catalog>,
    pub catalog_error: String,
}

impl Config {
    pub fn from_env() -> Self {
        let home = home_path();
        let env_str = |k: &str| env::var(k).ok();
        let env_non_empty = |k: &str| env::var(k).ok().filter(|v| !v.is_empty());

        let workers_home_env = env_non_empty("WORKERS_HOME");
        let workers_home_overridden = workers_home_env.is_some();
        let workers_home = resolve_path(
            &workers_home_env
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config").join("claude-workers")),
        );
        let workers_file = resolve_path(
            &env_non_empty("WORKERS_FILE")
                .map(PathBuf::from)
                .unwrap_or_else(|| workers_home.join("workers.json")),
        );
        let legacy_workers_file = env_non_empty("WORKERS_CLAUDE_FILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude").join("claude-workers.json"));
        let service_root = crate::service::service_root(&workers_home);
        let opencode_db = service_root.join("jobs.db");
        let model_limits_file = service_root.join("model-limits.json");
        let opencode_src = resolve_path(
            &env_non_empty("OPENCODE_CONFIG_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    env_non_empty("XDG_CONFIG_HOME")
                        .map(PathBuf::from)
                        .unwrap_or_else(|| home.join(".config"))
                        .join("opencode")
                }),
        );

        let state_dir = init_state_dir();
        let quota_file = state_dir.join("quota.json");
        let block_file = env_non_empty("WORKERS_OPENCODE_BLOCKLIST")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                home.join(".config")
                    .join("claude-workers")
                    .join("blocked-models.json")
            });

        let default_agent =
            env_non_empty("WORKERS_OPENCODE_AGENT").unwrap_or_else(|| DEFAULT_WORKER_AGENT.into());
        let readonly_agent = env_non_empty("WORKERS_OPENCODE_READONLY_AGENT")
            .unwrap_or_else(|| format!("{default_agent}-ro"));
        let default_model = env_non_empty("WORKERS_OPENCODE_MODEL")
            .unwrap_or_else(|| "deepseek/deepseek-flash".into());

        let timeout_ms = env_number(
            env_str("WORKERS_TIMEOUT_MS").as_deref(),
            (60 * MIN_MS) as f64,
            1.0,
        ) as u64;
        let idle_ms = env_number(
            env_str("WORKERS_IDLE_MS").as_deref(),
            (20 * MIN_MS) as f64,
            1.0,
        ) as u64;
        let tool_idle_ms = (env_number(
            env_str("WORKERS_TOOL_IDLE_SECONDS").as_deref(),
            (45 * 60) as f64,
            1.0,
        ) * 1000.0) as u64;
        let probe_ms = env_number(
            env_str("WORKERS_OPENCODE_PROBE_MS").as_deref(),
            30000.0,
            0.0,
        )
        .max(250.0) as u64;
        let max_concurrent = (env_number(env_str("WORKERS_MAX_CONCURRENT").as_deref(), 10.0, 1.0)
            .floor() as usize)
            .max(1);
        let local_concurrent =
            (env_number(env_str("WORKERS_LOCAL_CONCURRENT").as_deref(), 6.0, 1.0).floor() as usize)
                .max(1);
        let min_free_mb =
            env_number(env_str("WORKERS_MIN_FREE_MB").as_deref(), 2048.0, 0.0).floor() as u64;
        let max_reply = (env_number(env_str("WORKERS_MAX_REPLY_CHARS").as_deref(), 20000.0, 1.0)
            as usize)
            .max(2000);
        let keep_days = match env_str("WORKERS_KEEP_DAYS") {
            None => 3.0,
            Some(s) => {
                let t = s.trim();
                if t.is_empty() {
                    0.0
                } else {
                    t.parse::<f64>().unwrap_or(f64::NAN)
                }
            }
        };
        let wait_env = env_str("WORKERS_WAIT_SECONDS").and_then(|s| {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                t.parse::<f64>().ok()
            }
        });
        let group_ms = group_window_ms(env_str("WORKERS_GROUP_MS").as_deref());
        let progress_ms =
            env_number(env_str("WORKERS_PROGRESS_MS").as_deref(), 20000.0, 0.0).max(250.0) as u64;
        let shutdown_ms =
            env_number(env_str("WORKERS_SHUTDOWN_MS").as_deref(), 5000.0, 0.0).max(500.0) as u64;
        let task_poll_ms =
            env_number(env_str("WORKERS_TASK_POLL_MS").as_deref(), 5000.0, 0.0).max(250.0) as u64;
        let look_again_ms =
            env_number(env_str("WORKERS_LOOK_AGAIN_MS").as_deref(), 60000.0, 0.0) as u64;

        let (exclude_re, exclude_error) = match env_non_empty("WORKERS_OPENCODE_MODEL_EXCLUDE") {
            None => (None, None),
            Some(pat) => compile_exclude_regex(&pat),
        };

        let mut cfg = Self {
            opencode_exe: find_opencode(&home),
            claude_exe: find_claude(&home),
            codex_exe: find_codex(&home),
            agy_exe: find_agy(),
            home,
            workers_home,
            workers_home_overridden,
            workers_file,
            legacy_workers_file,
            state_dir,
            quota_file,
            opencode_db,
            opencode_src,
            model_limits_file,
            block_file,
            default_agent,
            readonly_agent,
            default_model,
            allow_any: env_str("WORKERS_ALLOW_ANY").as_deref() == Some("1"),
            allow_nested: env_str("WORKERS_ALLOW_NESTED").as_deref() == Some("1"),
            inside_worker_env: env_str("WORKERS_INSIDE_WORKER").unwrap_or_default(),
            tasks_on: env_str("WORKERS_TASKS").as_deref() == Some("1"),
            task_poll_ms,
            look_again_ms,
            timeout_ms,
            idle_ms,
            tool_idle_ms,
            probe_ms,
            max_concurrent,
            local_concurrent,
            min_free_mb,
            test_free_mb: env_non_empty("TEST_FREE_MB"),
            max_reply,
            keep_days,
            wait_env,
            group_ms,
            progress_ms,
            shutdown_ms,
            include_free: env_str("WORKERS_OPENCODE_INCLUDE_FREE").as_deref() == Some("1"),
            keep_old: env_str("WORKERS_OPENCODE_KEEP_OLD_MODELS").as_deref() == Some("1"),
            exclude_re,
            exclude_error,
            workers_cache_key: String::new(),
            opencode_mcp: None,
            workers_cache: WorkerSettings::default(),
            block_mtime: -1,
            blocked: HashSet::new(),
            catalog: None,
            catalog_error: String::new(),
        };
        cfg.catalog = cfg.read_cached_catalog();
        cfg
    }

    pub fn wait_limit_secs(&self) -> f64 {
        wait_limit(self.wait_env)
    }

    pub fn unmigrated(&self) -> String {
        if self.workers_home_overridden || self.workers_home.exists() {
            return String::new();
        }
        let old = self.home.join(".config").join("opencode-bridge");
        if old.exists() {
            format!(
                "Pre-4.0 settings remain in {}. Back them up and migrate them manually to {} before running workers. See docs/bridge.md, Renamed in 4.0.0.",
                old.display(),
                self.workers_home.display()
            )
        } else {
            String::new()
        }
    }

    pub fn enable_opencode_mcp(&mut self, default: Option<String>) {
        self.allow_any = false;
        self.allow_nested = false;
        self.tasks_on = false;
        self.opencode_mcp = Some(crate::opencode_mcp::Host { default });
        // from_env may already have read the unrestricted set for the catalog.
        self.catalog = None;
        self.workers_cache_key.clear();
        self.workers_cache = WorkerSettings::default();
    }

    pub fn host_configs(&self) -> Vec<PathBuf> {
        if self.opencode_mcp.is_none() {
            return Vec::new();
        }
        ["opencode.json", "opencode.jsonc"]
            .map(|f| self.opencode_src.join(f))
            .into()
    }

    pub fn worker_set(&mut self) -> WorkerSettings {
        let mtime = mtime_ms(&self.workers_file);
        let legacy = if mtime > 0 || self.opencode_mcp.is_some() {
            0
        } else {
            mtime_ms(&self.legacy_workers_file)
        };
        let files = self.host_configs();
        let mut key = format!("{mtime}:{legacy}");
        for file in &files {
            key.push_str(&format!(":{}", mtime_ms(file)));
        }
        if key == self.workers_cache_key {
            return self.workers_cache.clone();
        }
        let loaded = if mtime > 0 {
            fs::read_to_string(&self.workers_file)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        } else if self.opencode_mcp.is_some() {
            // Direct MCP workers require an explicit worker catalog. Never
            // synthesize workers from a legacy file inherited from the host.
            None
        } else {
            match fs::read_to_string(&self.legacy_workers_file) {
                Ok(s) => serde_json::from_str::<Value>(&s)
                    .ok()
                    .map(|l| implicit_workers(&self.default_agent, &l)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(implicit_workers(
                    &self.default_agent,
                    &Value::Object(Map::new()),
                )),
                Err(_) => None,
            }
        };
        if let Some(host) = &self.opencode_mcp {
            self.workers_cache = loaded
                .map(|raw| host.filter(worker_settings(&raw), &files))
                .unwrap_or_default();
        } else if let Some(raw) = loaded {
            self.workers_cache = worker_settings(&raw);
        }
        self.workers_cache_key = key;
        self.workers_cache.clone()
    }

    pub fn claude_workers(&mut self) -> Vec<WorkerEntry> {
        if self.claude_exe.is_empty() {
            return Vec::new();
        }
        self.worker_set()
            .workers
            .into_iter()
            .filter(|w| w.runs == WorkerRuns::Claude)
            .collect()
    }

    pub fn codex_workers(&mut self) -> Vec<WorkerEntry> {
        if self.codex_exe.is_empty() {
            return Vec::new();
        }
        self.worker_set()
            .workers
            .into_iter()
            .filter(|w| w.runs == WorkerRuns::Codex)
            .collect()
    }

    pub fn agy_worker(&mut self, name: &str) -> Option<WorkerEntry> {
        self.worker_set()
            .workers
            .into_iter()
            .find(|w| w.name == name && w.runs == WorkerRuns::Antigravity)
    }

    pub fn codex_worker(&mut self, name: &str) -> Option<WorkerEntry> {
        self.worker_set()
            .workers
            .into_iter()
            .find(|w| w.name == name && w.runs == WorkerRuns::Codex)
    }

    pub fn claude_worker(&mut self, name: &str) -> Option<WorkerEntry> {
        self.worker_set()
            .workers
            .into_iter()
            .find(|w| w.name == name && w.runs == WorkerRuns::Claude)
    }

    pub fn claude_models(&self) -> Vec<CatalogModel> {
        if self.claude_exe.is_empty() {
            return Vec::new();
        }
        WORKER_MODELS
            .iter()
            .map(|&id| CatalogModel {
                model_ref: format!("{CLAUDE_PROVIDER}/{id}"),
                provider: CLAUDE_PROVIDER.into(),
                id: id.into(),
                efforts: WORKER_EFFORTS.iter().map(|&e| e.into()).collect(),
                free: false,
                local: false,
                offline: false,
                context: 0,
            })
            .collect()
    }

    pub fn all_models(&self) -> Vec<CatalogModel> {
        let mut out = self
            .catalog
            .as_ref()
            .map(|c| c.models.clone())
            .unwrap_or_default();
        out.extend(self.claude_models());
        out
    }

    pub fn blocked_refs(&mut self) -> &HashSet<String> {
        let m = mtime_ms(&self.block_file) as i128;
        if m != self.block_mtime {
            self.block_mtime = m;
            self.blocked.clear();
            if m > 0 {
                if let Ok(raw) = fs::read_to_string(&self.block_file) {
                    if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                        if let Some(arr) = v.get("blocked").and_then(Value::as_array) {
                            for item in arr {
                                if let Some(s) = item.as_str() {
                                    self.blocked.insert(s.trim().to_lowercase());
                                }
                            }
                        }
                    }
                }
            }
        }
        &self.blocked
    }

    pub fn off_reason(&mut self, r: &str) -> &'static str {
        if r.is_empty() {
            return "";
        }
        if self.exclude_error.is_some() {
            return "WORKERS_OPENCODE_MODEL_EXCLUDE";
        }
        if self.exclude_re.as_ref().is_some_and(|re| {
            // Non-u JavaScript RegExp advances by UTF-16 code unit. Our
            // ASCII-only grammar cannot name or backreference a surrogate.
            // Each half acts like a non-word, non-space, non-newline scalar.
            let units;
            let subject = if r.chars().any(|c| c.len_utf16() == 2) {
                units = r
                    .encode_utf16()
                    .map(|u| char::from_u32(u as u32).unwrap_or(char::REPLACEMENT_CHARACTER))
                    .collect::<String>();
                &units
            } else {
                r
            };
            re.is_match(subject).unwrap_or(true)
        }) {
            return "WORKERS_OPENCODE_MODEL_EXCLUDE";
        }
        if self.blocked_refs().contains(&r.to_lowercase()) {
            return "the blocklist";
        }
        ""
    }

    pub fn shown_models(&mut self) -> Vec<CatalogModel> {
        let include_free = self.include_free;
        let all = self.all_models();
        let mut list = Vec::new();
        for m in all {
            if (include_free || !m.free) && self.off_reason(&m.model_ref).is_empty() {
                list.push(m);
            }
        }
        if self.keep_old {
            list
        } else {
            latest_only(list)
        }
    }

    pub fn find_model(&self, r: &str) -> Option<CatalogModel> {
        self.all_models()
            .into_iter()
            .find(|m| m.model_ref.eq_ignore_ascii_case(r))
    }

    pub fn catalog_file(&self, personal: bool) -> PathBuf {
        let cwd = env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .to_string_lossy()
            .to_lowercase();
        let second = if personal {
            "personal".to_string()
        } else {
            self.opencode_db.to_string_lossy().into_owned()
        };
        let key_json = serde_json::json!([cwd, second]).to_string();
        let hash = sha1_hex(key_json.as_bytes());
        self.state_dir.join(format!("catalog-{}.json", &hash[..10]))
    }

    pub fn read_cached_catalog(&mut self) -> Option<Catalog> {
        let personal = self.worker_set().magic;
        let path = self.catalog_file(personal);
        let raw = fs::read_to_string(path).ok()?;
        serde_json::from_str::<Catalog>(&raw).ok()
    }

    pub fn read_quotas(&self) -> WorkerQuotas {
        WorkerQuotas::read_for_workers(self.quota_file.clone())
    }

    pub fn pick_agent(&self, agent: Option<&str>, allow_edits: bool) -> String {
        if let Some(a) = agent.filter(|s| !s.is_empty()) {
            return a.into();
        }
        if allow_edits {
            return self.default_agent.clone();
        }
        let has_ro = match &self.catalog {
            None => true,
            Some(c) => c.agents.iter().any(|a| a.name == self.readonly_agent),
        };
        if has_ro {
            self.readonly_agent.clone()
        } else {
            self.default_agent.clone()
        }
    }

    pub fn worker_model(&self, w: &WorkerEntry) -> String {
        match w.runs {
            WorkerRuns::Claude => format!("{CLAUDE_PROVIDER}/{}", w.model),
            WorkerRuns::Codex => codex_ref(w),
            WorkerRuns::Antigravity => agy_ref(Some(w)),
            WorkerRuns::OpenCode => {
                if !w.model.is_empty() {
                    return w.model.clone();
                }
                if let Some(a) = self
                    .catalog
                    .as_ref()
                    .and_then(|c| c.agents.iter().find(|x| x.name == w.agent))
                {
                    strip_model_tail(&a.model)
                } else {
                    String::new()
                }
            }
        }
    }

    fn source_model_context(&self, r: &str) -> Option<u64> {
        for name in ["opencode.json", "opencode.jsonc"] {
            let file = self.opencode_src.join(name);
            let Ok(text) = fs::read_to_string(file) else {
                continue;
            };
            if let Ok(cfg) = workers_core::jsonc::decode_jsonc(&text) {
                if let Some(ctx) = owner_model_context(&cfg, r) {
                    return Some(ctx);
                }
            }
        }
        None
    }

    fn known_model_limits(&self) -> HashMap<String, u64> {
        let mut out = HashMap::new();
        let Ok(raw) = fs::read_to_string(&self.model_limits_file) else {
            return out;
        };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
            return out;
        };
        for (k, v) in map {
            if let Some(c) = workers_core::json_compat::js_positive_safe_int(&v) {
                out.insert(k.to_ascii_lowercase(), c);
            }
        }
        out
    }

    pub fn open_code_model_window(&self, r: &str) -> Option<u64> {
        if r.is_empty() || !r.contains('/') {
            return None;
        }
        if let Some(ctx) = self.source_model_context(r) {
            return Some(ctx);
        }
        if let Some(&ctx) = self.known_model_limits().get(&r.to_ascii_lowercase()) {
            return Some(ctx);
        }
        self.find_model(r).map(|m| m.context).filter(|&c| c > 0)
    }

    pub fn worker_context_info_with(
        &self,
        w: &WorkerEntry,
        ws: &WorkerSettings,
    ) -> ContextCapResult {
        let cap = effective_max_context(Some(w), ws.max_context);
        let window = match w.runs {
            WorkerRuns::Codex => codex_model_window(&w.model),
            WorkerRuns::OpenCode => self.open_code_model_window(&self.worker_model(w)),
            WorkerRuns::Claude | WorkerRuns::Antigravity => None,
        };
        compute_context_cap(w.runs, &w.model, window, cap, ws.magic)
    }

    #[cfg(test)]
    pub fn worker_line(
        &self,
        w: &WorkerEntry,
        is_default: bool,
        readings: &WorkerQuotas,
    ) -> String {
        self.worker_line_with(w, is_default, readings, &self.workers_cache)
    }

    pub fn worker_line_with(
        &self,
        w: &WorkerEntry,
        is_default: bool,
        readings: &WorkerQuotas,
        ws: &WorkerSettings,
    ) -> String {
        let mut facts: Vec<String> = Vec::new();
        match w.runs {
            WorkerRuns::Claude => {
                facts.push(format!("Claude Code {}", w.model));
                facts.push("uses the Claude plan".into());
                if !w.effort.is_empty() {
                    facts.push(format!("effort {}", w.effort));
                }
            }
            WorkerRuns::Codex => {
                facts.push(if w.model.is_empty() {
                    "Codex CLI".into()
                } else {
                    format!("Codex CLI on {}", w.model)
                });
                facts.push("not the Claude plan".into());
                facts.push("can generate images".into());
                if !w.effort.is_empty() {
                    facts.push(format!("effort {}", w.effort));
                }
            }
            WorkerRuns::Antigravity => {
                facts.push(if w.model.is_empty() {
                    "Antigravity CLI".into()
                } else {
                    format!("Antigravity CLI on {}", w.model)
                });
                facts.push("uses the Antigravity plan".into());
                if !w.agent.is_empty() {
                    facts.push(format!("agent {}", w.agent));
                }
                if !w.effort.is_empty() {
                    facts.push(format!("effort {}", w.effort));
                }
                if w.network {
                    facts.push("read-only URL access".into());
                }
            }
            WorkerRuns::OpenCode => {
                let r = self.worker_model(w);
                let levels = if r.is_empty() {
                    Vec::new()
                } else {
                    self.find_model(&r).map(|m| m.efforts).unwrap_or_default()
                };
                facts.push(if r.is_empty() {
                    format!("OpenCode agent {}", w.agent)
                } else {
                    format!("OpenCode agent {} on {r}", w.agent)
                });
                facts.push("not the Claude plan".into());
                if !levels.is_empty() {
                    facts.push(format!("efforts {}", effort_label(&levels)));
                }
                if !w.effort.is_empty() {
                    facts.push(format!("usually {}", w.effort));
                }
            }
        }
        if w.read_only {
            facts.push("read-only".into());
        }
        if w.runs == WorkerRuns::Codex {
            let scope = if w.network {
                "every job, read-only ones too (read-only is then only an instruction)"
            } else {
                "edit jobs"
            };
            facts.push(format!(
                "can use the network and the user's GitHub sign-in (push, post) in {scope}: say in the task when it must not"
            ));
        }
        let ctx_fact = self.worker_context_info_with(w, ws).fact;
        if !ctx_fact.is_empty() {
            facts.push(ctx_fact);
        }
        let model_opt = if w.model.is_empty() {
            None
        } else {
            Some(w.model.as_str())
        };
        if let Some(q) = readings.tightest(w.runs, model_opt) {
            facts.push(quota_text(&q, false));
        }
        if is_default {
            facts.push("the default".into());
        }
        let desc = if w.description.is_empty() {
            String::new()
        } else {
            format!(": {}", w.description)
        };
        format!("{} ({}){desc}", w.name, facts.join(", "))
    }

    pub fn worker_lines(
        &mut self,
        live_list: bool,
        include: impl Fn(&WorkerEntry) -> bool,
    ) -> Vec<String> {
        let ws = self.worker_set();
        // MCP clients can retain tool descriptions for the entire conversation.
        let readings = if live_list && ws.quota_reserve > 0.0 {
            self.read_quotas()
        } else {
            WorkerQuotas::default()
        };
        ws.workers
            .iter()
            .filter(|w| include(w))
            .map(|w| self.worker_line_with(w, w.name == ws.def, &readings, &ws))
            .collect()
    }

    pub fn worker_efforts(&mut self) -> Vec<String> {
        let ws = self.worker_set();
        let mut used: HashSet<String> = HashSet::new();
        for w in &ws.workers {
            match w.runs {
                WorkerRuns::Claude => {
                    for &e in &WORKER_EFFORTS {
                        used.insert(e.into());
                    }
                }
                WorkerRuns::Codex => {
                    for &e in &CODEX_EFFORTS {
                        used.insert(e.into());
                    }
                }
                WorkerRuns::Antigravity => {
                    for &e in &AGY_EFFORTS {
                        used.insert(e.into());
                    }
                }
                WorkerRuns::OpenCode => {
                    let r = self.worker_model(w);
                    if let Some(m) = self.find_model(&r) {
                        for e in m.efforts {
                            used.insert(e);
                        }
                    }
                }
            }
        }
        let levels: Vec<String> = EFFORT_LADDER
            .iter()
            .filter(|&&l| used.contains(l))
            .map(|&l| l.into())
            .collect();
        if levels.is_empty() {
            FALLBACK_EFFORTS.iter().map(|&l| l.into()).collect()
        } else {
            levels
        }
    }

    pub fn effort_enum(&mut self) -> Vec<String> {
        let mut used: HashSet<String> = HashSet::new();
        for m in self.shown_models() {
            for e in m.efforts {
                used.insert(e);
            }
        }
        let levels: Vec<String> = EFFORT_LADDER
            .iter()
            .filter(|&&l| used.contains(l))
            .map(|&l| l.into())
            .collect();
        if levels.is_empty() {
            FALLBACK_EFFORTS.iter().map(|&l| l.into()).collect()
        } else {
            levels
        }
    }

    pub fn models_text(&mut self) -> String {
        let models = self.shown_models();
        if models.is_empty() {
            return if self.catalog_error.is_empty() {
                String::new()
            } else {
                format!(
                    " (Model list unavailable: {}; pass provider/id anyway.)",
                    self.catalog_error
                )
            };
        }
        struct ProviderGroup {
            provider: String,
            local: bool,
            offline: bool,
            groups: Vec<(String, Vec<String>)>,
        }
        let mut by_provider: Vec<ProviderGroup> = Vec::new();
        for m in models {
            let p =
                if let Some(existing) = by_provider.iter_mut().find(|g| g.provider == m.provider) {
                    existing.local = existing.local && m.local;
                    existing.offline = existing.offline && m.offline;
                    existing
                } else {
                    by_provider.push(ProviderGroup {
                        provider: m.provider.clone(),
                        local: m.local,
                        offline: m.offline,
                        groups: Vec::new(),
                    });
                    by_provider.last_mut().expect("pushed")
                };
            let key = effort_label(&m.efforts);
            if let Some((_, ids)) = p.groups.iter_mut().find(|(k, _)| k == &key) {
                ids.push(m.id);
            } else {
                p.groups.push((key, vec![m.id]));
            }
        }
        let lines: Vec<String> = by_provider
            .into_iter()
            .map(|p| {
                let tag = if p.local {
                    if p.offline {
                        " (local, OFFLINE at startup)"
                    } else {
                        " (local)"
                    }
                } else {
                    ""
                };
                let groups: Vec<String> = p
                    .groups
                    .into_iter()
                    .map(|(lvl, ids)| format!("[{lvl}] {}", compact_ids(&ids).join(" ")))
                    .collect();
                format!("{}{tag}: {}", p.provider, groups.join("; "))
            })
            .collect();
        format!(
            "\nModels (provider/id; {{,-fast}} = id and id-fast; `effort` must be one of the levels in brackets):\n{}",
            lines.join("\n")
        )
    }

    pub fn agents_text(&self) -> String {
        let Some(cat) = &self.catalog else {
            return String::new();
        };
        let agents: Vec<String> = cat
            .agents
            .iter()
            .filter(|a| !a.hidden)
            .map(|a| {
                let edit_only = if a.guarded == Some(false) {
                    ", edit jobs only"
                } else {
                    ""
                };
                let desc = if a.description.is_empty() {
                    String::new()
                } else {
                    format!(": {}", a.description)
                };
                format!("{} ({}, {}{edit_only}){desc}", a.name, a.mode, a.model)
            })
            .collect();
        if agents.is_empty() {
            String::new()
        } else {
            format!("\nOpenCode agents:\n{}", agents.join("\n"))
        }
    }

    pub fn workers_text(&mut self) -> String {
        let claude = self.claude_workers();
        let codex = self.codex_workers();
        let readings = WorkerQuotas::default();
        let ws = self.worker_set();
        let agy: Vec<String> = ws
            .workers
            .iter()
            .filter(|w| w.runs == WorkerRuns::Antigravity)
            .map(|w| self.worker_line_with(w, false, &readings, &ws))
            .collect();
        if claude.is_empty() && codex.is_empty() && agy.is_empty() {
            return String::new();
        }
        let mut lines = agy;
        for w in claude.into_iter().chain(codex) {
            let head = if w.runs == WorkerRuns::Codex {
                format!(
                    "Codex {}",
                    if w.model.is_empty() {
                        "default"
                    } else {
                        w.model.as_str()
                    }
                )
            } else {
                w.model.clone()
            };
            let eff = if w.effort.is_empty() {
                String::new()
            } else {
                format!(" {}", w.effort)
            };
            let ro = if w.read_only { ", read-only" } else { "" };
            let net = if w.runs == WorkerRuns::Codex {
                if w.network {
                    ", network + GitHub sign-in in every job"
                } else {
                    ", network + GitHub sign-in in edit jobs"
                }
            } else {
                ""
            };
            let ctx = self.worker_context_info_with(&w, &ws).fact;
            let ctx_part = if ctx.is_empty() {
                String::new()
            } else {
                format!(", {ctx}")
            };
            let desc: String = if w.description.is_empty() {
                String::new()
            } else {
                format!(": {}", w.description.chars().take(90).collect::<String>())
            };
            lines.push(format!("{} ({head}{eff}{ro}{net}{ctx_part}){desc}", w.name));
        }
        format!(
            "NAMED WORKERS: when the user names one of these, call this tool with its name as `agent` (no `model` needed; `effort` overrides its default). They use the CLI indicated below:\n{}\n\n",
            lines.join("\n")
        )
    }

    pub fn switched_off(&mut self, r: &str) -> String {
        if let Some(ref err) = self.exclude_error {
            return err.clone();
        }
        let reason = self.off_reason(r);
        let provider = r.split('/').next().unwrap_or("");
        let shown = self.shown_models();
        let same: Vec<_> = shown
            .iter()
            .filter(|x| x.model_ref.split('/').next().unwrap_or("") == provider)
            .collect();
        let pool = if same.is_empty() {
            shown.iter().collect::<Vec<_>>()
        } else {
            same
        };
        let left: Vec<&str> = pool
            .into_iter()
            .take(6)
            .map(|x| x.model_ref.as_str())
            .collect();
        let tail = if left.is_empty() {
            String::new()
        } else {
            format!(". Use one of: {}", left.join(", "))
        };
        format!("model \"{r}\" is switched off on this machine ({reason}){tail}")
    }

    pub fn quota_problem(
        &mut self,
        runner: WorkerRuns,
        allow_edits: bool,
        model: Option<&str>,
    ) -> String {
        let ws = self.worker_set();
        if ws.quota_reserve <= 0.0 || runner == WorkerRuns::OpenCode {
            return String::new();
        }
        let readings = self.read_quotas();
        let blocked = |kind: WorkerRuns, mdl: Option<&str>| {
            let q = readings.tightest(kind, mdl)?;
            if q.rejected || q.remaining < ws.quota_reserve / 100.0 {
                Some(q)
            } else {
                None
            }
        };
        let Some(quota) = blocked(runner, model) else {
            return String::new();
        };
        let available = |r: WorkerRuns| match r {
            WorkerRuns::OpenCode => !self.opencode_exe.is_empty(),
            WorkerRuns::Claude => !self.claude_exe.is_empty(),
            WorkerRuns::Codex => !self.codex_exe.is_empty(),
            WorkerRuns::Antigravity => !self.agy_exe.is_empty(),
        };
        let plan = quota_plan(runner, model);
        let alternatives: Vec<&str> = ws
            .workers
            .iter()
            .filter(|w| {
                let wm = (!w.model.is_empty()).then_some(w.model.as_str());
                quota_plan(w.runs, wm) != plan
                    && available(w.runs)
                    && !worker_declines_edits(Some(w), allow_edits)
                    && blocked(w.runs, wm).is_none()
            })
            .map(|w| w.name.as_str())
            .collect();
        let reason = if quota.rejected {
            "plan limit reached".to_string()
        } else {
            format!("below the {}% reserve", js_num(ws.quota_reserve))
        };
        let suffix = if alternatives.is_empty() {
            "Choose a worker on another plan.".to_string()
        } else {
            format!("Try a worker on another plan: {}.", alternatives.join(", "))
        };
        format!("{} ({reason}). {suffix}", quota_text(&quota, true))
    }

    /// Ports `server.mjs:kindOf`.
    pub fn kind_of(
        &mut self,
        resolved_worker: Option<&WorkerEntry>,
        model: Option<&str>,
        agent: Option<&str>,
        session: Option<&str>,
        session_runner: impl Fn(&str) -> Option<WorkerRuns>,
    ) -> WorkerRuns {
        if let Some(w) = resolved_worker {
            return w.runs;
        }
        if let Some(m) = model.filter(|s| !s.is_empty()) {
            let r = runner_from_model(m);
            if r != WorkerRuns::OpenCode {
                return r;
            }
        }
        if let Some(a) = agent.filter(|s| !s.is_empty()) {
            if self.agy_worker(a).is_some() {
                return WorkerRuns::Antigravity;
            }
            if self.codex_workers().iter().any(|w| w.name == a) {
                return WorkerRuns::Codex;
            }
            if self.claude_workers().iter().any(|w| w.name == a) {
                return WorkerRuns::Claude;
            }
        }
        let Some(ses) = session.filter(|s| is_uuid(s)) else {
            return WorkerRuns::OpenCode;
        };
        session_runner(ses).unwrap_or(WorkerRuns::Claude)
    }

    /// Ports `server.mjs:resolveModel`.
    pub fn resolve_model(
        &mut self,
        resolved_worker: Option<&WorkerEntry>,
        model: Option<&str>,
        agent: Option<&str>,
        session: Option<&str>,
        allow_edits: bool,
        session_runner: impl Fn(&str) -> Option<WorkerRuns>,
    ) -> String {
        if let Some(m) = model.filter(|s| !s.is_empty()) {
            return m.split('#').next().unwrap_or(m).into();
        }
        if let Some(w) = resolved_worker {
            if w.runs == WorkerRuns::Codex {
                return codex_ref(w);
            }
            if w.runs == WorkerRuns::Antigravity {
                return agy_ref(Some(w));
            }
        }
        let agy_w = agent.and_then(|a| self.agy_worker(a));
        if agy_w.is_some()
            || session.is_some_and(|s| session_runner(s) == Some(WorkerRuns::Antigravity))
        {
            return agy_ref(resolved_worker.or(agy_w.as_ref()));
        }
        if let Some(a) = agent {
            if let Some(cx) = self.codex_workers().into_iter().find(|w| w.name == a) {
                return codex_ref(&cx);
            }
            if let Some(cw) = self.claude_workers().into_iter().find(|w| w.name == a) {
                return format!("{CLAUDE_PROVIDER}/{}", cw.model);
            }
        }
        let name = self.pick_agent(agent, allow_edits);
        if let Some(a) = self
            .catalog
            .as_ref()
            .and_then(|c| c.agents.iter().find(|x| x.name == name))
        {
            return strip_model_tail(&a.model);
        }
        if name == self.default_agent || name == self.readonly_agent {
            self.default_model.clone()
        } else {
            self.catalog
                .as_ref()
                .and_then(|c| c.default_model.clone())
                .unwrap_or_else(|| self.default_model.clone())
        }
    }
}

/// Ports `server.mjs:checkArgs`. Mutates `args` in place (clearing empty/null optional
/// strings, coercing string booleans for `allow_edits`, resolving `directory` and `files`).
pub fn check_args(args: &mut Map<String, Value>) -> String {
    let prompt_ok = args
        .get("prompt")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if !prompt_ok {
        return "prompt is required (a string)".into();
    }
    for k in [
        "worker",
        "agent",
        "model",
        "effort",
        "session",
        "directory",
        "label",
    ] {
        let Some(val) = args.get(k) else {
            continue;
        };
        if val.is_null() || val.as_str() == Some("") {
            args.shift_remove(k);
            continue;
        }
        let Some(s) = val.as_str() else {
            return format!("`{k}` must be a string");
        };
        if k != "label" && has_control_char(s) {
            return format!("`{k}` holds a control character");
        }
        if k != "label" && k != "directory" && s.trim_start().starts_with('-') {
            return format!("`{k}` may not begin with a dash");
        }
    }
    if let Some(ses) = args.get("session").and_then(Value::as_str) {
        if !is_valid_session_id(ses) {
            let short: String = ses.chars().take(60).collect();
            return format!(
                "\"{short}\" is not a session id; pass the id from a reply's `session:` line"
            );
        }
    }
    if let Some(eff) = args.get("effort").and_then(Value::as_str) {
        if !is_valid_effort_token(eff) {
            let short: String = eff.chars().take(20).collect();
            return format!("\"{short}\" is not an effort level");
        }
    }
    if let Some(val) = args.get("allow_edits").cloned() {
        if !val.is_null() {
            if let Some(s) = val.as_str() {
                if s == "true" || s == "false" {
                    args.insert("allow_edits".into(), Value::Bool(s == "true"));
                }
            }
            if !args.get("allow_edits").is_some_and(Value::is_boolean) {
                return "`allow_edits` must be true or false".into();
            }
        }
    }
    if let Some(dir) = args
        .get("directory")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        let is_dir = fs::metadata(&dir).is_ok_and(|m| m.is_dir());
        if !is_dir {
            let cwd = env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| ".".into());
            return format!(
                "directory \"{dir}\" does not exist (or is no folder); pass an existing absolute path, or leave it out for {cwd}"
            );
        }
        let resolved = resolve_path(Path::new(&dir));
        args.insert(
            "directory".into(),
            Value::String(resolved.to_string_lossy().into_owned()),
        );
    }
    match args.get("files") {
        None => {}
        Some(Value::Null) => {
            args.shift_remove("files");
        }
        Some(Value::Array(arr)) => {
            let valid = arr.iter().all(|item| {
                item.as_str()
                    .is_some_and(|s| !s.trim().is_empty() && !has_control_char(s))
            });
            if !valid {
                return "`files` must be a list of file paths".into();
            }
            let base = args
                .get("directory")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let resolved: Vec<Value> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(|f| {
                    let p = Path::new(f);
                    let full = if p.is_absolute() {
                        p.to_path_buf()
                    } else {
                        resolve_from(&base, p)
                    };
                    Value::String(full.to_string_lossy().into_owned())
                })
                .collect();
            args.insert("files".into(), Value::Array(resolved));
        }
        Some(_) => return "`files` must be a list of file paths".into(),
    }
    String::new()
}

/// Ports `server.mjs:useWorker`. Returns `Ok(WorkerEntry)` on success or `Err(message)` on refusal.
pub fn use_worker(
    cfg: &mut Config,
    args: &mut Map<String, Value>,
    previous_worker: impl Fn(&str) -> Option<String>,
    session_runner: impl Fn(&str) -> Option<WorkerRuns>,
) -> Result<WorkerEntry, String> {
    let ws = cfg.worker_set();
    let names = ws.names();
    let offer = format!(
        "Workers: {}",
        if names.is_empty() {
            "(none set up; run workers-bridge cli add or use the Claude Workers app)".into()
        } else {
            names.join(", ")
        }
    );
    let arg_worker = args
        .get("worker")
        .and_then(Value::as_str)
        .map(str::to_string);
    let arg_agent = args
        .get("agent")
        .and_then(Value::as_str)
        .map(str::to_string);
    let arg_model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string);
    let arg_session = args
        .get("session")
        .and_then(Value::as_str)
        .map(str::to_string);
    let allow_edits = args
        .get("allow_edits")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut name = arg_worker.clone();
    if let Some(ref n) = name {
        if ws.get(n).is_none() {
            return Err(format!("unknown worker \"{n}\". {offer}"));
        }
    }
    if name.is_none() {
        if let Some(ref a) = arg_agent {
            if ws.get(a).is_some() {
                name = Some(a.clone());
            }
        }
    }
    if name.is_none() && (arg_agent.is_some() || arg_model.is_some()) {
        let what = if let Some(ref m) = arg_model {
            format!("model \"{m}\"")
        } else {
            format!("agent \"{}\"", arg_agent.as_deref().unwrap_or(""))
        };
        return Err(format!(
            "{what} is not a worker. This bridge runs only the workers its user set up; pick one with `worker`. {offer}"
        ));
    }
    if arg_worker.is_some() && arg_model.is_some() {
        return Err(format!(
            "`model` is not accepted: worker \"{}\" decides what it runs on. {offer}",
            name.as_deref().unwrap_or("")
        ));
    }
    if name.is_none() {
        if let Some(ref ses) = arg_session {
            name = previous_worker(ses);
        }
    }
    let resolved_name = match name {
        Some(n) if ws.get(&n).is_some() => n,
        _ => ws.def.clone(),
    };
    let Some(w) = ws.get(&resolved_name).cloned() else {
        return Err(format!("no worker is set up. {offer}"));
    };
    if let Some(ref ses) = arg_session {
        let kind_name = |r: WorkerRuns| match r {
            WorkerRuns::Claude => "Claude Code",
            WorkerRuns::Codex => "Codex",
            WorkerRuns::Antigravity => "Antigravity",
            WorkerRuns::OpenCode => "OpenCode",
        };
        let was = session_runner(ses).unwrap_or_else(|| {
            if is_uuid(ses) {
                if w.runs == WorkerRuns::OpenCode {
                    WorkerRuns::Claude
                } else {
                    w.runs
                }
            } else {
                WorkerRuns::OpenCode
            }
        });
        if was != w.runs {
            let article = if was == WorkerRuns::OpenCode {
                "an"
            } else {
                "a"
            };
            return Err(format!(
                "session {ses} is {article} {} session and worker \"{resolved_name}\" runs {}; pass the worker that started it as `worker`. {offer}",
                kind_name(was),
                kind_name(w.runs)
            ));
        }
    }
    if worker_declines_edits(Some(&w), allow_edits) {
        return Err(format!(
            "worker \"{resolved_name}\" is read-only; run it without allow_edits, or pick another worker. {offer}"
        ));
    }
    if w.runs == WorkerRuns::OpenCode {
        args.insert("agent".into(), Value::String(w.agent.clone()));
        if w.model.is_empty() {
            args.shift_remove("model");
        } else {
            args.insert("model".into(), Value::String(w.model.clone()));
        }
    } else {
        args.shift_remove("agent");
        args.insert("model".into(), Value::String(cfg.worker_model(&w)));
    }
    if args
        .get("effort")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
        && !w.effort.is_empty()
    {
        args.insert("effort".into(), Value::String(w.effort.clone()));
    }
    Ok(w)
}

/// Ports `server.mjs:validate`.
pub fn validate_args(
    cfg: &mut Config,
    args: &mut Map<String, Value>,
    resolved_worker: Option<&WorkerEntry>,
    session_runner: impl Fn(&str) -> Option<WorkerRuns>,
) -> String {
    if let Some(m) = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        if let Some((base, eff)) = m.split_once('#') {
            if args
                .get("effort")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                args.insert("model".into(), Value::String(base.into()));
                args.insert("effort".into(), Value::String(eff.into()));
            }
        }
    }
    if let Some(ref err) = cfg.exclude_error {
        return err.clone();
    }
    if let Some(m) = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        if !cfg.off_reason(&m).is_empty() {
            return cfg.switched_off(&m);
        }
    }
    let model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string);
    let agent = args
        .get("agent")
        .and_then(Value::as_str)
        .map(str::to_string);
    let effort = args
        .get("effort")
        .and_then(Value::as_str)
        .map(str::to_string);
    let session = args
        .get("session")
        .and_then(Value::as_str)
        .map(str::to_string);
    let allow_edits = args
        .get("allow_edits")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let kind = cfg.kind_of(
        resolved_worker,
        model.as_deref(),
        agent.as_deref(),
        session.as_deref(),
        &session_runner,
    );
    if let Some(ref ses) = session {
        if let Some(recorded) = session_runner(ses) {
            if recorded != kind {
                return format!(
                    "that session belongs to {}; continue it with the worker that started it",
                    recorded.as_str()
                );
            }
        }
    }

    match kind {
        WorkerRuns::Antigravity => {
            if cfg.agy_exe.is_empty() {
                return AGY_MISSING.into();
            }
            let w_owned = resolved_worker
                .cloned()
                .or_else(|| agent.as_deref().and_then(|a| cfg.agy_worker(a)));
            if worker_declines_edits(w_owned.as_ref(), allow_edits) {
                let wname = w_owned.as_ref().map(|w| w.name.as_str()).unwrap_or("");
                return format!(
                    "worker \"{wname}\" is read-only; run it without allow_edits, or pick another worker"
                );
            }
            if let Some(ref m) = model {
                if m != &agy_ref(None) && !valid_cli_model(agy_model(m)) {
                    return format!(
                        "\"{m}\" is not an Antigravity model name; pass antigravity/<model>"
                    );
                }
            }
            let full_ref = model.clone().unwrap_or_else(|| agy_ref(w_owned.as_ref()));
            let mdl = agy_model(&full_ref);
            let eff = effort.as_deref().filter(|s| !s.is_empty()).or_else(|| {
                w_owned
                    .as_ref()
                    .map(|w| w.effort.as_str())
                    .filter(|s| !s.is_empty())
            });
            if let Some(e) = eff {
                if !AGY_EFFORTS.contains(&e) {
                    return format!("Antigravity effort levels are {}", AGY_EFFORTS.join(", "));
                }
                if let Some((family, suffix)) = agy_effort_suffix(mdl) {
                    if e != suffix {
                        return format!(
                            "Antigravity model \"{mdl}\" conflicts with effort \"{e}\". Use the bare model family \"{family}\" to set effort separately."
                        );
                    }
                }
            }
            if let Some(ref ses) = session {
                if !is_uuid(ses) {
                    return "Antigravity sessions use conversation UUIDs; continue this session with the worker that started it".into();
                }
            }
            String::new()
        }
        WorkerRuns::Codex => {
            if cfg.codex_exe.is_empty() {
                return "the Codex CLI (codex) was not found; set CODEX_EXE".into();
            }
            let w_owned = resolved_worker.cloned().or_else(|| {
                agent
                    .as_deref()
                    .and_then(|a| cfg.codex_workers().into_iter().find(|w| w.name == a))
            });
            if worker_declines_edits(w_owned.as_ref(), allow_edits) {
                let wname = w_owned.as_ref().map(|w| w.name.as_str()).unwrap_or("");
                return format!(
                    "worker \"{wname}\" is read-only; run it without allow_edits, or pick another worker"
                );
            }
            if let Some(ref m) = model {
                let cm = codex_model(m);
                if !cm.is_empty() && !valid_cli_model(cm) {
                    return format!(
                        "\"{m}\" is not a Codex model name; pass codex/<model>, e.g. codex/gpt-6.2-sol"
                    );
                }
            }
            if let Some(ref e) = effort {
                if !CODEX_EFFORTS.contains(&e.as_str()) {
                    return format!("Codex effort levels are {}", CODEX_EFFORTS.join(", "));
                }
            }
            if let Some(ref ses) = session {
                if !is_uuid(ses) {
                    return "that session is an OpenCode one; continue it with the worker that started it".into();
                }
            }
            String::new()
        }
        WorkerRuns::Claude => {
            if cfg.claude_exe.is_empty() {
                return "Claude Code's CLI (claude) was not found; set CLAUDE_EXE".into();
            }
            let claude_list = cfg.claude_workers();
            let w = agent
                .as_deref()
                .and_then(|a| claude_list.iter().find(|w| w.name == a));
            if let Some(ref a) = agent {
                if w.is_none() {
                    let names: Vec<&str> = claude_list.iter().map(|x| x.name.as_str()).collect();
                    let list_str = if names.is_empty() {
                        "(none defined)".into()
                    } else {
                        names.join(", ")
                    };
                    return format!(
                        "\"{a}\" is an OpenCode agent; a claude-code/* job runs Claude Code itself. Claude workers: {list_str}"
                    );
                }
            }
            if worker_declines_edits(w, allow_edits) {
                return format!(
                    "worker \"{}\" is read-only; run it without allow_edits, or pick another worker",
                    agent.as_deref().unwrap_or("")
                );
            }
            if let Some(ref m) = model {
                if cfg.find_model(m).is_none() {
                    let refs: Vec<String> = cfg
                        .claude_models()
                        .into_iter()
                        .map(|x| x.model_ref)
                        .collect();
                    return format!(
                        "unknown model \"{m}\". Claude Code models: {}",
                        refs.join(", ")
                    );
                }
            }
            if let Some(ref e) = effort {
                if !WORKER_EFFORTS.contains(&e.as_str()) {
                    return format!(
                        "Claude Code effort levels are {}",
                        WORKER_EFFORTS.join(", ")
                    );
                }
            }
            if let Some(ref ses) = session {
                if !is_uuid(ses) {
                    return "that session is an OpenCode one; continue it without a claude-code model".into();
                }
            }
            String::new()
        }
        WorkerRuns::OpenCode => {
            let Some(cat) = cfg.catalog.clone() else {
                return String::new();
            };
            if let Some(ref a) = agent {
                if !cat.agents.iter().any(|x| x.name == *a) {
                    let visible: Vec<&str> = cat
                        .agents
                        .iter()
                        .filter(|x| !x.hidden)
                        .map(|x| x.name.as_str())
                        .collect();
                    return format!("unknown agent \"{a}\". Agents: {}", visible.join(", "));
                }
            }
            let picked = cfg.pick_agent(agent.as_deref(), allow_edits);
            if let Some(info) = cat.agents.iter().find(|x| x.name == picked) {
                if !allow_edits && info.guarded == Some(false) {
                    let how = if resolved_worker.is_some() {
                        "pick another worker"
                    } else {
                        "leave `agent` out and choose the model with `model` instead"
                    };
                    return format!(
                        "agent \"{}\" can edit files and run commands without asking, so it can't run a read-only job. Pass allow_edits: true, or {how}.",
                        info.name
                    );
                }
            }
            let r = cfg.resolve_model(
                resolved_worker,
                model.as_deref(),
                agent.as_deref(),
                session.as_deref(),
                allow_edits,
                &session_runner,
            );
            let found = cfg.find_model(&r);
            let check_ref = found.as_ref().map(|m| m.model_ref.as_str()).unwrap_or(&r);
            if !cfg.off_reason(check_ref).is_empty() {
                return cfg.switched_off(check_ref);
            }
            if let Some(ref m_arg) = model {
                if found.is_none() {
                    let parts: Vec<String> = m_arg
                        .to_lowercase()
                        .split(['/', '-', '.'])
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect();
                    let mut scored: Vec<(usize, String)> = cfg
                        .shown_models()
                        .into_iter()
                        .filter_map(|x| {
                            let lower = x.model_ref.to_lowercase();
                            let xparts: Vec<&str> = lower.split(['/', '-', '.']).collect();
                            let n = parts
                                .iter()
                                .filter(|p| xparts.contains(&p.as_str()))
                                .count();
                            (n > 0).then_some((n, x.model_ref))
                        })
                        .collect();
                    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
                    let near: Vec<String> = scored.into_iter().take(5).map(|(_, r)| r).collect();
                    let tail = if near.is_empty() {
                        String::new()
                    } else {
                        format!(". Close matches: {}", near.join(", "))
                    };
                    return format!("unknown model \"{m_arg}\"{tail}");
                }
            }
            if let Some(m) = found {
                if model.is_some() {
                    args.insert("model".into(), Value::String(m.model_ref.clone()));
                }
                if let Some(ref e) = effort {
                    if !m.efforts.iter().any(|x| x == e) {
                        return if m.efforts.is_empty() {
                            format!("{} has no effort levels; leave `effort` out", m.model_ref)
                        } else {
                            format!(
                                "{} has effort levels {}; \"{e}\" is not one of them",
                                m.model_ref,
                                m.efforts.join(", ")
                            )
                        };
                    }
                }
            }
            String::new()
        }
    }
}

fn agy_effort_suffix(model: &str) -> Option<(&str, &str)> {
    for suffix in ["low", "medium", "high", "xhigh"] {
        if let Some(family) = model.strip_suffix(&format!("-{suffix}")) {
            return Some((family, suffix));
        }
    }
    None
}

// ---- Effort label & model compaction helpers (server.mjs:999-1059) ----

pub fn effort_label(levels: &[String]) -> String {
    if levels.is_empty() {
        return "no effort levels".into();
    }
    let has_minimal = levels.iter().any(|l| l == "minimal");
    let ladder: Vec<&str> = if has_minimal {
        EFFORT_LADDER.to_vec()
    } else {
        EFFORT_LADDER
            .iter()
            .copied()
            .filter(|&l| l != "minimal")
            .collect()
    };
    let idx: Vec<Option<usize>> = levels
        .iter()
        .map(|l| ladder.iter().position(|&x| x == l))
        .collect();
    let contiguous = idx.iter().enumerate().all(|(i, v)| {
        let Some(pos) = *v else {
            return false;
        };
        i == 0 || idx[i - 1].is_some_and(|prev| pos == prev + 1)
    });
    if contiguous && levels.len() > 2 {
        format!("{}-{}", levels[0], levels[levels.len() - 1])
    } else {
        levels.join(",")
    }
}

const SPEED_SUFFIXES: &[&str] = &[
    "-fast",
    "-flex",
    "-ultrafast",
    "-turbo",
    "-mini",
    "-nano",
    "-lite",
];

pub fn compact_ids(ids: &[String]) -> Vec<String> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    for id in ids {
        let base = SPEED_SUFFIXES
            .iter()
            .find_map(|&sfx| id.strip_suffix(sfx))
            .unwrap_or(id.as_str());
        let suffix = &id[base.len()..];
        if !groups.contains_key(base) {
            order.push(base.to_string());
        }
        groups
            .entry(base.to_string())
            .or_default()
            .push(suffix.to_string());
    }
    order
        .into_iter()
        .map(|base| {
            let sfx = &groups[&base];
            if sfx.len() == 1 {
                format!("{base}{}", sfx[0])
            } else {
                format!("{base}{{{}}}", sfx.join(","))
            }
        })
        .collect()
}

struct ModelLine {
    key: String,
    version: Vec<u64>,
    date: u64,
}

fn line_of(m: &CatalogModel) -> ModelLine {
    let mut line = Vec::new();
    let mut version = Vec::new();
    let mut date = 0u64;
    for t in m.id.split('-') {
        if t.len() == 8 && t.bytes().all(|b| b.is_ascii_digit()) {
            date = t.parse().unwrap_or(0);
        } else if is_version_token(t) {
            let stripped = t.strip_prefix(['v', 'V']).unwrap_or(t);
            for part in stripped.split('.') {
                version.push(part.parse().unwrap_or(0));
            }
        } else {
            line.push(t);
        }
    }
    ModelLine {
        key: format!("{}/{}", m.provider, line.join("-")),
        version,
        date,
    }
}

fn is_version_token(t: &str) -> bool {
    let s = t.strip_prefix(['v', 'V']).unwrap_or(t);
    !s.is_empty()
        && s.split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

fn newer(a: &ModelLine, b: &ModelLine) -> bool {
    let max_len = a.version.len().max(b.version.len());
    for i in 0..max_len {
        let av = a.version.get(i).copied().unwrap_or(0);
        let bv = b.version.get(i).copied().unwrap_or(0);
        if av != bv {
            return av > bv;
        }
    }
    if a.version.len() != b.version.len() {
        a.version.len() > b.version.len()
    } else {
        a.date == 0 && b.date != 0
    }
}

fn latest_only(models: Vec<CatalogModel>) -> Vec<CatalogModel> {
    let mut best: HashMap<String, (usize, ModelLine)> = HashMap::new();
    for (idx, m) in models.iter().enumerate() {
        if m.local {
            continue;
        }
        let l = line_of(m);
        let replace = match best.get(&l.key) {
            None => true,
            Some((_, cur)) => newer(&l, cur),
        };
        if replace {
            best.insert(l.key.clone(), (idx, l));
        }
    }
    let keep: HashSet<usize> = best.into_values().map(|(idx, _)| idx).collect();
    models
        .into_iter()
        .enumerate()
        .filter(|(idx, m)| m.local || keep.contains(idx))
        .map(|(_, m)| m)
        .collect()
}

fn strip_model_tail(s: &str) -> String {
    let end = s
        .find(|c: char| c == '#' || c.is_whitespace())
        .unwrap_or(s.len());
    s[..end].to_string()
}

// ---- Path & executable discovery ----

/// Matches Node's `os.tmpdir()` precedence (`TEMP` before `TMP` on Windows; `TMPDIR`, `TMP`, `TEMP`, `/tmp` on Unix).
pub fn node_tmpdir_with<F>(get_env: F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    let non_empty = |name: &str| get_env(name).filter(|s| !s.is_empty());
    #[cfg(windows)]
    {
        let mut path = non_empty("TEMP")
            .or_else(|| non_empty("TMP"))
            .or_else(|| {
                non_empty("SystemRoot")
                    .or_else(|| non_empty("windir"))
                    .map(|root| format!("{root}\\temp"))
            })
            .unwrap_or_else(|| env::temp_dir().to_string_lossy().into_owned());
        if path.len() > 1 && path.ends_with('\\') && !path.ends_with(":\\") {
            path.pop();
        }
        PathBuf::from(path)
    }
    #[cfg(not(windows))]
    {
        let mut path = non_empty("TMPDIR")
            .or_else(|| non_empty("TMP"))
            .or_else(|| non_empty("TEMP"))
            .unwrap_or_else(|| "/tmp".to_string());
        if path.len() > 1 && path.ends_with('/') {
            path.pop();
        }
        PathBuf::from(path)
    }
}

pub fn resolve_default_state_dir_with<F>(get_env: F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(explicit) = get_env("WORKERS_STATE_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(explicit);
    }
    node_tmpdir_with(get_env).join("claude-workers")
}

const JS_WHITESPACE_INNER: &str =
    " \\t\\n\\r\\x0c\\x0b\\u{00A0}\\u{1680}\\u{2000}-\\u{200A}\\u{2028}\\u{2029}\\u{202F}\\u{205F}\\u{3000}\\u{FEFF}";

fn push_escaped_class_byte(out: &mut String, b: u8) {
    match b {
        b'\\' | b']' | b'[' | b'-' | b'^' | b'&' | b'~' => {
            out.push('\\');
            out.push(b as char);
        }
        0x09 => out.push_str("\\t"),
        0x0a => out.push_str("\\n"),
        0x0d => out.push_str("\\r"),
        0x0c => out.push_str("\\x0c"),
        0x0b => out.push_str("\\x0b"),
        c if c < 0x20 || c == 0x7f => {
            use std::fmt::Write as _;
            let _ = write!(out, "\\x{c:02x}");
        }
        c => out.push(c as char),
    }
}

fn push_icase_class_byte(out: &mut String, b: u8) {
    push_escaped_class_byte(out, b);
    if b.is_ascii_alphabetic() {
        push_escaped_class_byte(out, b ^ 0x20);
    }
}

/// Validates and translates a JavaScript `new RegExp(pat, "i")` pattern into a case-sensitive
/// Rust `fancy-regex` pattern with exact ECMA-262 matching semantics for the supported subset.
///
/// Any construct whose Rust `fancy-regex` behavior can diverge from JavaScript (non-ASCII
/// characters and Unicode case folding, backreferences `\1`..`\9` / `\k<...>`, legacy JS identity
/// escapes like `\e`, character-class set operations `&&`/`--`/`~~`, nested/POSIX classes,
/// inline flags, atomic groups, possessive quantifiers, negated shorthands inside classes) is
/// explicitly rejected so an exclusion can never silently become weaker than Node's.
fn translate_js_icase_regex(pat: &str) -> Result<String, String> {
    if !pat.is_ascii() {
        return Err(
            "non-ASCII characters in exclusion regex have different case-folding semantics in JavaScript RegExp"
                .into(),
        );
    }
    let bytes = pat.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len * 2);
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        match b {
            b'\\' => {
                let Some(&c) = bytes.get(i + 1) else {
                    return Err("trailing backslash in exclusion regex".into());
                };
                match c {
                    b'^' | b'$' | b'\\' | b'.' | b'*' | b'+' | b'?' | b'(' | b')' | b'[' | b']'
                    | b'{' | b'}' | b'|' | b'-' => {
                        out.push('\\');
                        out.push(c as char);
                    }
                    b'/' => out.push('/'),
                    b't' => out.push_str("\\t"),
                    b'n' => out.push_str("\\n"),
                    b'r' => out.push_str("\\r"),
                    b'f' => out.push_str("\\x0c"),
                    b'v' => out.push_str("\\x0b"),
                    b'd' => out.push_str("[0-9]"),
                    b'D' => out.push_str("[^0-9]"),
                    b'w' => out.push_str("[A-Za-z0-9_]"),
                    b'W' => out.push_str("[^A-Za-z0-9_]"),
                    b's' => {
                        out.push('[');
                        out.push_str(JS_WHITESPACE_INNER);
                        out.push(']');
                    }
                    b'S' => {
                        out.push_str("[^");
                        out.push_str(JS_WHITESPACE_INNER);
                        out.push(']');
                    }
                    b'b' => {
                        out.push_str("(?:(?<=[A-Za-z0-9_])(?![A-Za-z0-9_])|(?<![A-Za-z0-9_])(?=[A-Za-z0-9_]))");
                    }
                    b'B' => {
                        out.push_str("(?:(?<=[A-Za-z0-9_])(?=[A-Za-z0-9_])|(?<![A-Za-z0-9_])(?![A-Za-z0-9_]))");
                    }
                    b'1'..=b'9' => {
                        return Err(format!(
                            "backreference \\{} has different unmatched-capture semantics in JavaScript RegExp",
                            c as char
                        ));
                    }
                    _ => {
                        return Err(format!(
                            "escape \\{} has divergent or unsupported semantics in JavaScript RegExp",
                            c as char
                        ));
                    }
                }
                i += 2;
            }
            b'[' => {
                i += 1;
                let negated = if bytes.get(i) == Some(&b'^') {
                    i += 1;
                    true
                } else {
                    false
                };
                if bytes.get(i) == Some(&b']') {
                    return Err(
                        "character class starting with ']' has different semantics in JavaScript RegExp and Rust regex"
                            .into(),
                    );
                }

                #[derive(Copy, Clone)]
                enum ClassAtom {
                    Byte(u8),
                    Shorthand(&'static str),
                }

                let parse_class_atom = |idx: &mut usize| -> Result<ClassAtom, String> {
                    let ch = bytes[*idx];
                    if ch == b'[' {
                        return Err(
                            "unescaped '[' inside character class (nested or POSIX class) has different semantics in JavaScript RegExp; escape it as \\["
                                .into(),
                        );
                    }
                    if *idx + 1 < len && bytes[*idx + 1] == ch && matches!(ch, b'&' | b'-' | b'~') {
                        return Err(format!(
                            "character class operator '{0}{0}' has different semantics in JavaScript RegExp and Rust regex; escape '{0}' as \\{0}",
                            ch as char
                        ));
                    }
                    if ch == b'\\' {
                        let Some(&esc) = bytes.get(*idx + 1) else {
                            return Err("unterminated escape inside character class".into());
                        };
                        *idx += 2;
                        return match esc {
                            b'^' | b'$' | b'\\' | b'.' | b'*' | b'+' | b'?' | b'(' | b')'
                            | b'[' | b']' | b'{' | b'}' | b'|' | b'/' | b'-' | b'&' | b'~' => {
                                Ok(ClassAtom::Byte(esc))
                            }
                            b't' => Ok(ClassAtom::Byte(0x09)),
                            b'n' => Ok(ClassAtom::Byte(0x0a)),
                            b'r' => Ok(ClassAtom::Byte(0x0d)),
                            b'f' => Ok(ClassAtom::Byte(0x0c)),
                            b'v' => Ok(ClassAtom::Byte(0x0b)),
                            b'd' => Ok(ClassAtom::Shorthand("0-9")),
                            b'w' => Ok(ClassAtom::Shorthand("A-Za-z0-9_")),
                            b's' => Ok(ClassAtom::Shorthand(JS_WHITESPACE_INNER)),
                            _ => Err(format!(
                                "escape \\{} inside a character class has divergent or unsupported semantics in JavaScript RegExp",
                                esc as char
                            )),
                        };
                    }
                    *idx += 1;
                    Ok(ClassAtom::Byte(ch))
                };

                out.push('[');
                if negated {
                    out.push('^');
                }
                let mut closed = false;
                while i < len {
                    if bytes[i] == b']' {
                        i += 1;
                        closed = true;
                        break;
                    }
                    let first = parse_class_atom(&mut i)?;
                    if i + 1 < len && bytes[i] == b'-' && bytes[i + 1] != b']' {
                        if bytes[i + 1] == b'-' {
                            return Err(
                                "character class operator '--' has different semantics in JavaScript RegExp and Rust regex; escape '-' as \\-"
                                    .into(),
                            );
                        }
                        i += 1; // consume '-'
                        let second = parse_class_atom(&mut i)?;
                        match (first, second) {
                            (ClassAtom::Byte(lo), ClassAtom::Byte(hi)) if lo <= hi => {
                                for c in lo..=hi {
                                    push_icase_class_byte(&mut out, c);
                                }
                            }
                            _ => {
                                return Err(
                                    "invalid or shorthand character-class range has divergent JavaScript RegExp semantics"
                                        .into(),
                                );
                            }
                        }
                    } else {
                        match first {
                            ClassAtom::Byte(c) => push_icase_class_byte(&mut out, c),
                            ClassAtom::Shorthand(s) => out.push_str(s),
                        }
                    }
                }
                if !closed {
                    return Err("unterminated character class".into());
                }
                out.push(']');
            }
            b'(' => {
                if bytes.get(i + 1) == Some(&b'?') {
                    match bytes.get(i + 2).copied() {
                        Some(b':' | b'=' | b'!') => {
                            out.push('(');
                            out.push('?');
                            out.push(bytes[i + 2] as char);
                            i += 3;
                        }
                        Some(b'<') => {
                            if matches!(bytes.get(i + 3).copied(), Some(b'=' | b'!')) {
                                out.push_str("(?<");
                                out.push(bytes[i + 3] as char);
                                i += 4;
                            } else if bytes.get(i + 3).copied().is_some_and(|ch| {
                                ch.is_ascii_alphabetic() || ch == b'_' || ch == b'$'
                            }) {
                                let start = i + 3;
                                let mut j = start + 1;
                                while j < len
                                    && (bytes[j].is_ascii_alphanumeric()
                                        || bytes[j] == b'_'
                                        || bytes[j] == b'$')
                                {
                                    j += 1;
                                }
                                if bytes.get(j) != Some(&b'>') {
                                    return Err(
                                        "unsupported or malformed named group syntax in exclusion regex"
                                            .into(),
                                    );
                                }
                                out.push_str("(?<");
                                out.push_str(&pat[start..j]);
                                out.push('>');
                                i = j + 1;
                            } else {
                                return Err(
                                    "unsupported group syntax '(?...' whose JavaScript RegExp semantics cannot be guaranteed"
                                        .into(),
                                );
                            }
                        }
                        _ => {
                            return Err(
                                "unsupported group syntax '(?...' whose JavaScript RegExp semantics cannot be guaranteed"
                                    .into(),
                            );
                        }
                    }
                } else {
                    out.push('(');
                    i += 1;
                }
            }
            b'.' => {
                out.push_str("[^\\n\\r\\u{2028}\\u{2029}]");
                i += 1;
            }
            b'*' | b'+' | b'?' => {
                if bytes.get(i + 1) == Some(&b'+') {
                    return Err("possessive quantifier is not valid in JavaScript RegExp".into());
                }
                out.push(b as char);
                i += 1;
            }
            b'}' => {
                if bytes.get(i + 1) == Some(&b'+') && bytes[..i].iter().rev().any(|&ch| ch == b'{')
                {
                    return Err("possessive quantifier is not valid in JavaScript RegExp".into());
                }
                out.push('}');
                i += 1;
            }
            b'a'..=b'z' | b'A'..=b'Z' => {
                let lo = b.to_ascii_lowercase() as char;
                let hi = b.to_ascii_uppercase() as char;
                out.push('[');
                out.push(lo);
                out.push(hi);
                out.push(']');
                i += 1;
            }
            _ => {
                out.push(b as char);
                i += 1;
            }
        }
    }
    Ok(out)
}

pub fn compile_exclude_regex(pat: &str) -> (Option<fancy_regex::Regex>, Option<String>) {
    let translated = match translate_js_icase_regex(pat) {
        Ok(t) => t,
        Err(reason) => {
            return (
                None,
                Some(format!(
                    "Invalid WORKERS_OPENCODE_MODEL_EXCLUDE regex ({pat:?}): {reason}"
                )),
            );
        }
    };
    match fancy_regex::Regex::new(&translated) {
        Ok(re) => (Some(re), None),
        Err(e) => (
            None,
            Some(format!(
                "Invalid WORKERS_OPENCODE_MODEL_EXCLUDE regex ({pat:?}): {e}"
            )),
        ),
    }
}

fn init_state_dir() -> PathBuf {
    let dir = resolve_default_state_dir_with(|k| env::var(k).ok());
    #[cfg(unix)]
    {
        let explicit = env::var("WORKERS_STATE_DIR").is_ok_and(|v| !v.is_empty());
        if private_dir(&dir, !explicit).is_ok() {
            return dir;
        }
        if !explicit {
            let fallback = dir.with_file_name(format!(
                "claude-workers-{}",
                rustix::process::geteuid().as_raw()
            ));
            if private_dir(&fallback, true).is_ok() {
                return fallback;
            }
        }
        eprintln!("Unsafe or inaccessible worker state directory {}. Set WORKERS_STATE_DIR to a private directory (0700) owned by you.",dir.display());
        std::process::exit(1);
    }
    #[cfg(not(unix))]
    {
        let _ = fs::create_dir_all(&dir);
        dir
    }
}

#[cfg(unix)]
pub fn private_dir(dir: &Path, managed: bool) -> std::io::Result<()> {
    use rustix::fs::{open, Mode, OFlags};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let fd = open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let file = fs::File::from(fd);
    let meta = file.metadata()?;
    // Never adopt a directory into which another user could already have planted entries.
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o022 != 0 {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    if meta.mode() & 0o077 != 0 {
        if !managed {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        file.set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
#[test]
fn private_state_refuses_links_and_writable_directories() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("state");
    private_dir(&dir, true).unwrap();
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let link = root.path().join("alias");
    symlink(&dir, &link).unwrap();
    assert!(private_dir(&link, true).is_err());
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(private_dir(&dir, false).is_err());
    private_dir(&dir, true).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(private_dir(&dir, true).is_err());
}

pub fn resolve_path(p: &Path) -> PathBuf {
    let base = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    resolve_from(&base, p)
}

fn resolve_from(base: &Path, p: &Path) -> PathBuf {
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn mtime_ms(path: &Path) -> u64 {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn find_opencode(home: &Path) -> String {
    if let Ok(exe) = env::var("OPENCODE_EXE") {
        if !exe.is_empty() {
            return exe;
        }
    }
    let exe = if cfg!(windows) {
        "opencode.exe"
    } else {
        "opencode"
    };
    let mut dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|p| env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.push(home.join(".local").join("bin"));
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for file in [
            dir.join("node_modules")
                .join("@opencode")
                .join("cli")
                .join("bin")
                .join(exe),
            dir.join(exe),
        ] {
            if file.exists() {
                return file.to_string_lossy().into_owned();
            }
        }
    }
    exe.into()
}

fn find_claude(home: &Path) -> String {
    if env::var("WORKERS_CLAUDE").as_deref() == Ok("0") {
        return String::new();
    }
    if let Ok(exe) = env::var("CLAUDE_EXE") {
        if !exe.is_empty() {
            return exe;
        }
    }
    let name = if cfg!(windows) {
        "claude.exe"
    } else {
        "claude"
    };
    let mut dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|p| env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.push(home.join(".local").join("bin"));
    dirs.push(home.join(".claude").join("local"));
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if candidate.exists() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    String::new()
}

fn find_codex(home: &Path) -> String {
    if env::var("WORKERS_CODEX").as_deref() == Ok("0") {
        return String::new();
    }
    if let Ok(exe) = env::var("CODEX_EXE") {
        if !exe.is_empty() {
            return exe;
        }
    }
    let name = if cfg!(windows) { "codex.exe" } else { "codex" };
    let mut dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|p| env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.push(home.join(".local").join("bin"));
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        dirs.push(
            PathBuf::from(local)
                .join("Programs")
                .join("OpenAI")
                .join("Codex")
                .join("bin"),
        );
    }
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if candidate.exists() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    String::new()
}

fn find_agy() -> String {
    let name = if cfg!(windows) { "agy.exe" } else { "agy" };
    let dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|p| {
            env::split_paths(&p)
                .filter(|d| !d.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut candidates = Vec::new();
    if let Ok(explicit) = env::var("AGY_EXE") {
        if !explicit.is_empty() {
            candidates.push(PathBuf::from(&explicit));
            for dir in &dirs {
                candidates.push(dir.join(&explicit));
            }
        }
    }
    if candidates.is_empty() {
        for dir in &dirs {
            candidates.push(dir.join(name));
        }
        if cfg!(windows) {
            if let Some(local) = env::var_os("LOCALAPPDATA") {
                candidates.push(PathBuf::from(local).join("agy").join("bin").join(name));
            }
        }
    }
    candidates
        .into_iter()
        .find(|c| fs::metadata(c).is_ok_and(|m| m.is_file()))
        .map(|p| resolve_path(&p).to_string_lossy().into_owned())
        .unwrap_or_default()
}

// ---- Minimal pure-Rust SHA-1 (RFC 3174) for pool/catalog hash parity with Node ----

pub fn sha1_hex(data: &[u8]) -> String {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    format!(
        "{:08x}{:08x}{:08x}{:08x}{:08x}",
        h[0], h[1], h[2], h[3], h[4]
    )
}

pub fn local_pool(model_ref: &str) -> String {
    let hash = sha1_hex(model_ref.to_lowercase().as_bytes());
    format!("local-{}", &hash[..12])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn env_number_matches_node_tests() {
        assert_eq!(env_number(Some("abc"), 10.0, 1.0), 10.0);
        assert_eq!(env_number(Some(""), 10.0, 1.0), 10.0);
        assert_eq!(env_number(None, 10.0, 1.0), 10.0);
        assert_eq!(env_number(Some("0"), 10.0, 0.0), 0.0);
        assert_eq!(env_number(Some("0"), 10.0, 1.0), 10.0);
        assert_eq!(env_number(Some("7"), 10.0, 1.0), 7.0);
        assert_eq!(env_number(Some("-3"), 10.0, 0.0), 10.0);
        assert_eq!(env_number(Some("Infinity"), 10.0, 0.0), 10.0);
    }

    #[test]
    fn sha1_matches_standard_vector() {
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn check_args_validates_and_normalizes() {
        let mut a = Map::new();
        assert_eq!(check_args(&mut a), "prompt is required (a string)");

        let mut a: Map<String, Value> =
            serde_json::from_value(json!({"prompt": "hi", "session": "--auto"})).unwrap();
        assert_eq!(check_args(&mut a), "`session` may not begin with a dash");

        let mut a: Map<String, Value> =
            serde_json::from_value(json!({"prompt": "hi", "session": "bad id!"})).unwrap();
        assert!(check_args(&mut a).contains("is not a session id"));

        let mut a: Map<String, Value> =
            serde_json::from_value(json!({"prompt": "hi", "effort": "123"})).unwrap();
        assert!(check_args(&mut a).contains("is not an effort level"));

        let mut a: Map<String, Value> =
            serde_json::from_value(json!({"prompt": "hi", "allow_edits": "true", "worker": ""}))
                .unwrap();
        assert_eq!(check_args(&mut a), "");
        assert_eq!(a.get("allow_edits"), Some(&Value::Bool(true)));
        assert!(!a.contains_key("worker"));

        let mut a: Map<String, Value> =
            serde_json::from_value(json!({"prompt": "hi", "agent": "foo\nbar"})).unwrap();
        assert_eq!(check_args(&mut a), "`agent` holds a control character");
    }

    #[test]
    fn agy_suffix_effort_conflict_detected() {
        let mut cfg = Config::from_env();
        cfg.agy_exe = "agy.exe".into();
        let w = WorkerEntry {
            name: "agy-hi".into(),
            runs: WorkerRuns::Antigravity,
            read_only: false,
            description: String::new(),
            model: "gemini-4-hydrogen-high".into(),
            effort: String::new(),
            agent: String::new(),
            instructions: String::new(),
            network: false,
            max_context: None,
        };
        let mut args: Map<String, Value> = serde_json::from_value(json!({
            "prompt": "hi",
            "model": "antigravity/gemini-4-hydrogen-high",
            "effort": "low"
        }))
        .unwrap();
        let err = validate_args(&mut cfg, &mut args, Some(&w), |_| None);
        assert_eq!(
            err,
            "Antigravity model \"gemini-4-hydrogen-high\" conflicts with effort \"low\". Use the bare model family \"gemini-4-hydrogen\" to set effort separately."
        );

        // Matching effort is allowed
        args.insert("effort".into(), json!("high"));
        assert_eq!(validate_args(&mut cfg, &mut args, Some(&w), |_| None), "");
    }

    #[test]
    fn effort_label_and_compact_ids() {
        let lvls: Vec<String> = ["low", "medium", "high", "xhigh", "max"]
            .iter()
            .map(|s| (*s).into())
            .collect();
        assert_eq!(effort_label(&lvls), "low-max");
        let two: Vec<String> = ["low", "high"].iter().map(|s| (*s).into()).collect();
        assert_eq!(effort_label(&two), "low,high");

        let ids: Vec<String> = ["gpt-6-sol", "gpt-6-sol-fast", "gpt-6-sol-flex"]
            .iter()
            .map(|s| (*s).into())
            .collect();
        assert_eq!(compact_ids(&ids), vec!["gpt-6-sol{,-fast,-flex}"]);
    }

    #[cfg(windows)]
    #[test]
    fn default_state_dir_prefers_temp_before_tmp_on_windows() {
        let dir = resolve_default_state_dir_with(|k| match k {
            "TEMP" => Some(r"C:\TempA\".into()),
            "TMP" => Some(r"C:\TmpB".into()),
            _ => None,
        });
        assert_eq!(dir, PathBuf::from(r"C:\TempA").join("claude-workers"));

        let fallback_tmp = resolve_default_state_dir_with(|k| match k {
            "TMP" => Some(r"C:\TmpOnly".into()),
            _ => None,
        });
        assert_eq!(
            fallback_tmp,
            PathBuf::from(r"C:\TmpOnly").join("claude-workers")
        );

        let fallback_sys = resolve_default_state_dir_with(|k| match k {
            "SystemRoot" => Some(r"C:\Windows".into()),
            _ => None,
        });
        assert_eq!(
            fallback_sys,
            PathBuf::from(r"C:\Windows\temp").join("claude-workers")
        );

        let explicit = resolve_default_state_dir_with(|k| match k {
            "WORKERS_STATE_DIR" => Some(r"D:\explicit-state".into()),
            "TEMP" => Some(r"C:\TempA".into()),
            _ => None,
        });
        assert_eq!(explicit, PathBuf::from(r"D:\explicit-state"));
    }

    #[test]
    fn model_exclude_supports_js_lookaround_and_never_drops_invalid_regex() {
        let mut cfg = Config::from_env();
        let (re, err) = compile_exclude_regex(r"^claude-code/(?!opus$)");
        assert!(err.is_none());
        cfg.exclude_re = re;
        cfg.exclude_error = err;

        assert_eq!(
            cfg.off_reason("claude-code/sonnet"),
            "WORKERS_OPENCODE_MODEL_EXCLUDE"
        );
        assert_eq!(
            cfg.off_reason("CLAUDE-CODE/HAIKU"),
            "WORKERS_OPENCODE_MODEL_EXCLUDE"
        );
        assert_eq!(cfg.off_reason("claude-code/opus"), "");
        assert_eq!(cfg.off_reason("openai/gpt-5"), "");

        for pat in [
            r"^claude-code/..$",
            r"^claude-code/[^/]{2}$",
            r"^claude-code/\S\S$",
        ] {
            (cfg.exclude_re, cfg.exclude_error) = compile_exclude_regex(pat);
            assert!(cfg.exclude_error.is_none());
            assert_eq!(
                cfg.off_reason("claude-code/😀"),
                "WORKERS_OPENCODE_MODEL_EXCLUDE"
            );
            assert_eq!(cfg.off_reason("claude-code/a"), "");
        }
        // Invalid regex must NEVER silently disable exclusions: fail closed with clear error.
        let (re2, err2) = compile_exclude_regex("[unclosed");
        assert!(re2.is_none());
        assert!(err2.is_some());
        cfg.exclude_re = re2;
        cfg.exclude_error = err2;
        assert_eq!(
            cfg.off_reason("claude-code/opus"),
            "WORKERS_OPENCODE_MODEL_EXCLUDE"
        );
        assert!(cfg
            .switched_off("claude-code/opus")
            .contains("Invalid WORKERS_OPENCODE_MODEL_EXCLUDE"));

        // Expressions whose Rust regex semantics diverge from JS RegExp must be rejected
        // (fail-closed with a clear error) rather than silently relaxing exclusions.
        for divergent in [
            r"^claude-code/[a-z&&s]+$",
            r"^claude-code/[a-z--o]+$",
            r"^claude-code/[a-z~~s]+$",
            r"^claude-code/[[:alpha:]]+$",
            r"^claude-code/[a[b]]+$",
            r"^claude-code/[]$",
            r"^claude-code/[^]+$",
            r"(?-i)^claude-code/opus$",
            r"(?>claude-code/opus)",
            r"\Aclaude-code/opus",
            r"^claude-code/a++$",
            r"^(foo)?\1claude-code/sonnet$",
            r"^claude-code/sonn\et$",
            "^claude-code/(?!\u{017f}onnet$)",
            r"^claude-code/(?<g>foo)\k<g>$",
            r"^claude-code/[\b]$",
            r"^claude-code/[\W]+$",
        ] {
            let (re_d, err_d) = compile_exclude_regex(divergent);
            assert!(
                re_d.is_none(),
                "divergent pattern {divergent:?} must not compile silently"
            );
            assert!(
                err_d.is_some(),
                "divergent pattern {divergent:?} must produce an explicit error"
            );
            cfg.exclude_re = re_d;
            cfg.exclude_error = err_d;
            assert_eq!(
                cfg.off_reason("claude-code/sonnet"),
                "WORKERS_OPENCODE_MODEL_EXCLUDE"
            );
        }

        // Escaped '&' inside character class is unambiguous and accepted.
        let (re_ok, err_ok) = compile_exclude_regex(r"^claude-code/[a-z\&]+$");
        assert!(err_ok.is_none());
        assert!(re_ok.unwrap().is_match("claude-code/sonnet").unwrap());

        // ASCII negative lookahead must NOT fold Unicode 'ſ' (U+017F) to 's' (matching JS RegExp).
        let (re_neg, err_neg) = compile_exclude_regex(r"^claude-code/(?!sonnet$)");
        assert!(err_neg.is_none());
        let re_neg = re_neg.unwrap();
        assert!(!re_neg.is_match("claude-code/sonnet").unwrap());
        assert!(!re_neg.is_match("CLAUDE-CODE/SONNET").unwrap());
        assert!(
            re_neg.is_match("claude-code/\u{017f}onnet").unwrap(),
            "U+017F must not fold to ASCII 's'"
        );
    }

    #[test]
    fn context_cap_computation_matches_node_per_runner() {
        assert_eq!(parse_max_context_input("400k"), Some(400_000));
        assert_eq!(parse_max_context_input("1m"), Some(1_000_000));
        assert_eq!(parse_max_context_input("0"), Some(0));
        assert_eq!(parse_max_context_input("-10"), None);
        assert_eq!(parse_max_context_input("abc"), None);

        let cx_sol = compute_context_cap(
            WorkerRuns::Codex,
            "gpt-6.2-sol",
            Some(500_000),
            400_000,
            false,
        );
        assert!(cx_sol.applied);
        assert_eq!(cx_sol.codex_limit, Some(400_000));
        assert_eq!(cx_sol.fact, "context 500k, compacts at 400k");

        let cx_small = compute_context_cap(
            WorkerRuns::Codex,
            "gpt-6.3-astra",
            Some(272_000),
            400_000,
            false,
        );
        assert!(!cx_small.applied);
        assert_eq!(cx_small.codex_limit, None);
        assert_eq!(cx_small.fact, "context 272k");

        let cc_opus = compute_context_cap(WorkerRuns::Claude, "opus", None, 400_000, false);
        assert!(cc_opus.applied);
        assert_eq!(
            cc_opus.env,
            vec![("CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(), "400000".into())]
        );
        assert_eq!(cc_opus.fact, "context 1M, compacts at 400k");

        let cc_low = compute_context_cap(WorkerRuns::Claude, "haiku", None, 80_000, false);
        assert_eq!(
            cc_low.env,
            vec![
                ("CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(), "100000".into()),
                ("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE".into(), "80".into()),
            ]
        );

        let agy = compute_context_cap(
            WorkerRuns::Antigravity,
            "gemini-4-neon",
            None,
            400_000,
            false,
        );
        assert!(!agy.supported);
        assert_eq!(agy.fact, "context cap not supported by agy");
    }

    #[test]
    fn group_window_ms_bounds_and_fallbacks() {
        assert_eq!(group_window_ms(None), DEFAULT_GROUP_MS);
        assert_eq!(group_window_ms(Some("")), DEFAULT_GROUP_MS);
        assert_eq!(group_window_ms(Some("-5")), DEFAULT_GROUP_MS);
        assert_eq!(group_window_ms(Some("abc")), DEFAULT_GROUP_MS);
        assert_eq!(group_window_ms(Some("0")), 0);
        assert_eq!(group_window_ms(Some("1200")), 1200);
        assert_eq!(group_window_ms(Some("999999")), MAX_GROUP_MS);
        assert_eq!(group_window_ms(Some("1e25")), MAX_GROUP_MS);
    }
}
