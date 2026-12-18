use super::{
    config::{default_model, text, ModelRef},
    workers::{effective_max_context, format_context_tokens, worker_service, WorkerRuns, WorkerService},
    CatalogModel, LocalPaths,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

/// Context windows and default model read from Codex's local home directory, plus known
/// OpenCode model limits cached by the bridge in `job-service/model-limits.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexContextCatalog {
    pub windows: BTreeMap<String, u64>,
    pub default_model: Option<String>,
    pub opencode_model_limits: BTreeMap<String, u64>,
}

fn load_opencode_model_limits(file: &Path) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    let Ok(bytes) = fs::read(file) else {
        return out;
    };
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) else {
        return out;
    };
    for (k, v) in map {
        if let Some(ctx) = workers_core::json_compat::js_positive_safe_int(&v) {
            out.insert(k.to_ascii_lowercase(), ctx);
        }
    }
    out
}

impl CodexContextCatalog {
    pub fn load(paths: &LocalPaths) -> Self {
        let dir = env::var_os("CODEX_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| paths.home().join(".codex"));
        let mut cat = Self::from_dir(&dir);
        let root = paths.settings_dir.join("job-service");
        #[cfg(unix)]
        let root = {
            let private = paths.settings_dir.join("job-service-private");
            if private.is_dir() { private } else { root }
        };
        let limits_file = root.join("model-limits.json");
        cat.opencode_model_limits = load_opencode_model_limits(&limits_file);
        cat
    }

    pub fn from_dir(codex_home: &Path) -> Self {
        let mut windows = BTreeMap::new();
        if let Ok(bytes) = fs::read(codex_home.join("models_cache.json")) {
            if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                for model in value["models"].as_array().into_iter().flatten() {
                    if let (Some(slug), Some(ctx)) = (
                        model["slug"].as_str(),
                        workers_core::json_compat::js_positive_safe_int(&model["context_window"]),
                    ) {
                        let slug = slug.trim();
                        if !slug.is_empty() {
                            windows.insert(slug.to_ascii_lowercase(), ctx);
                        }
                    }
                }
            }
        }
        let default_model = fs::read_to_string(codex_home.join("config.toml"))
            .ok()
            .and_then(|contents| parse_codex_default_model(&contents));
        Self { windows, default_model, opencode_model_limits: BTreeMap::new() }
    }

    pub fn window_for(&self, model: Option<&str>) -> Option<u64> {
        let id = model.map(str::trim).filter(|s| !s.is_empty()).or(self.default_model.as_deref())?;
        self.windows.get(&id.to_ascii_lowercase()).copied()
    }
}

fn parse_codex_default_model(contents: &str) -> Option<String> {
    for raw in contents.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            break;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        if key.trim() != "model" {
            continue;
        }
        let value = value.trim();
        let unquoted = value
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))?;
        let trimmed = unquoted.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerContextInfo {
    pub window: Option<u64>,
    pub cap: Option<u64>,
    pub effective_cap: Option<u64>,
    pub supported: bool,
    pub unsupported_reason: Option<&'static str>,
}

impl WorkerContextInfo {
    /// Compact label for the Workers table column.
    pub fn list_label(&self) -> String {
        if let Some(cap) = self.cap {
            if !self.supported {
                return match (self.window, self.unsupported_reason) {
                    (Some(w), Some(reason)) if reason.contains("personal") => {
                        if w > cap {
                            format!("{} (not capped)", format_context_tokens(w))
                        } else {
                            format_context_tokens(w)
                        }
                    }
                    (Some(w), _) => format!("{} · cap not supported", format_context_tokens(w)),
                    (None, _) => "cap not supported".into(),
                };
            }
            if let Some(effective) = self.effective_cap {
                return match self.window {
                    Some(w) if w > effective => format!("{} → {}", format_context_tokens(w), format_context_tokens(effective)),
                    Some(w) => format_context_tokens(w),
                    None => format!("unknown → {}", format_context_tokens(effective)),
                };
            }
        }
        self.window.map_or_else(|| "unknown".into(), format_context_tokens)
    }

    /// Detailed label for Selected worker facts and the worker editor.
    pub fn detail_label(&self) -> String {
        if let Some(cap) = self.cap {
            if !self.supported {
                let reason = self.unsupported_reason.unwrap_or("cap not supported");
                return match self.window {
                    Some(w) if reason.contains("personal") && w <= cap => format_context_tokens(w),
                    Some(w) => format!("{} · {reason}", format_context_tokens(w)),
                    None => format!("unknown · {reason}"),
                };
            }
            if let Some(effective) = self.effective_cap {
                return match self.window {
                    Some(w) if w > effective => format!("{} → {}", format_context_tokens(w), format_context_tokens(effective)),
                    Some(w) => format!("{} (within {} cap)", format_context_tokens(w), format_context_tokens(cap)),
                    None => format!("unknown → {}", format_context_tokens(effective)),
                };
            }
            if let Some(w) = self.window {
                return format!("{} (within {} cap)", format_context_tokens(w), format_context_tokens(cap));
            }
        }
        self.window.map_or_else(|| "unknown".into(), format_context_tokens)
    }
}

fn claude_alias_window(model: &str) -> Option<u64> {
    match model.trim().to_ascii_lowercase().as_str() {
        "fable" | "opus" | "sonnet" | "" => Some(1_000_000),
        "haiku" => Some(200_000),
        _ => None,
    }
}

fn opencode_model_window(
    opencode: &Value,
    catalog: &[CatalogModel],
    known_limits: &BTreeMap<String, u64>,
    target: &ModelRef,
) -> Option<u64> {
    if target.provider.is_empty() || target.model.is_empty() {
        return None;
    }
    for container in ["providers", "provider"] {
        if let Some(ctx) = workers_core::json_compat::js_positive_safe_int(
            &opencode[container][&target.provider]["models"][&target.model]["limit"]["context"],
        ) {
            return Some(ctx);
        }
    }
    if let Some(ctx) = catalog
        .iter()
        .find(|m| m.provider.eq_ignore_ascii_case(&target.provider) && m.id.eq_ignore_ascii_case(&target.model))
        .and_then(|m| m.context)
    {
        return Some(ctx);
    }
    let key = format!("{}/{}", target.provider, target.model).to_ascii_lowercase();
    known_limits.get(&key).copied()
}

pub fn resolve_worker_context(
    opencode: &Value,
    workers_file: &Value,
    worker: &Value,
    catalog: &[CatalogModel],
    codex: &CodexContextCatalog,
) -> WorkerContextInfo {
    let cap = effective_max_context(workers_file, worker);
    let model = text(&worker["model"]);
    match WorkerRuns::of(worker) {
        Some(WorkerRuns::Codex) => {
            let window = codex.window_for((!model.is_empty()).then_some(model));
            let effective_cap = cap.filter(|c| window.is_none_or(|w| w > *c));
            WorkerContextInfo { window, cap, effective_cap, supported: true, unsupported_reason: None }
        }
        Some(WorkerRuns::OpenCode) => {
            let agent = text(&worker["agent"]);
            let mut target = if model.is_empty() {
                let plural = ModelRef::parse(&opencode["agents"][agent]["model"]);
                if !plural.base().is_empty() {
                    plural
                } else {
                    ModelRef::parse(&opencode["agent"][agent]["model"])
                }
            } else {
                ModelRef::parse(&json!(model))
            };
            if target.base().is_empty() {
                target = default_model(opencode);
            }
            let window = opencode_model_window(opencode, catalog, &codex.opencode_model_limits, &target);
            if worker_service(workers_file) == WorkerService::Personal {
                return WorkerContextInfo {
                    window,
                    cap,
                    effective_cap: None,
                    supported: false,
                    unsupported_reason: Some("not capped (personal OpenCode service)"),
                };
            }
            let effective_cap = cap.filter(|c| window.is_some_and(|w| w > *c));
            WorkerContextInfo { window, cap, effective_cap, supported: true, unsupported_reason: None }
        }
        Some(WorkerRuns::Claude) => {
            let window = claude_alias_window(model);
            let effective_cap = cap.filter(|c| window.is_none_or(|w| w > *c));
            WorkerContextInfo { window, cap, effective_cap, supported: true, unsupported_reason: None }
        }
        Some(WorkerRuns::Antigravity) => WorkerContextInfo {
            window: None,
            cap,
            effective_cap: None,
            supported: false,
            unsupported_reason: Some("cap not supported by agy"),
        },
        None => WorkerContextInfo { window: None, cap, effective_cap: None, supported: false, unsupported_reason: None },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_codex() -> CodexContextCatalog {
        let mut windows = BTreeMap::new();
        windows.insert("gpt-6.2-sol".into(), 500_000);
        windows.insert("gpt-6.3-astra".into(), 272_000);
        CodexContextCatalog {
            windows,
            default_model: Some("gpt-6.2-sol".into()),
            opencode_model_limits: BTreeMap::new(),
        }
    }

    #[test]
    fn codex_catalog_reads_models_cache_and_config_toml() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-6.2-sol","context_window":500000},{"slug":"gpt-6.3-astra","context_window":272000}]}"#,
        )
        .unwrap();
        fs::write(dir.path().join("config.toml"), "# comment\nmodel = \"gpt-6.2-sol\"\n[features]\nmodel = \"other\"\n")
            .unwrap();
        let cat = CodexContextCatalog::from_dir(dir.path());
        assert_eq!(cat.default_model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(cat.window_for(None), Some(500_000));
        assert_eq!(cat.window_for(Some("gpt-6.3-astra")), Some(272_000));
        assert_eq!(cat.window_for(Some("unknown-model")), None);
    }

    #[test]
    fn context_resolution_formats_each_runner_and_override() {
        let opencode = json!({
            "providers": {
                "local": { "models": { "gpt-6.2-sol": { "limit": { "context": 500_000 } } } }
            },
            "agents": {
                "sol": { "model": "local/gpt-6.2-sol" },
                "flash": { "model": "deepseek/deepseek-flash" }
            }
        });
        let catalog = vec![CatalogModel {
            provider: "deepseek".into(),
            id: "deepseek-flash".into(),
            context: Some(128_000),
            ..Default::default()
        }];
        let codex = sample_codex();
        let workers = json!({ "maxContext": 400_000, "workers": {} });

        let sol = resolve_worker_context(&opencode, &workers, &json!({"runs":"codex","model":"gpt-6.2-sol"}), &catalog, &codex);
        assert_eq!(sol.list_label(), "500k → 400k");
        assert_eq!(sol.detail_label(), "500k → 400k");

        let astra = resolve_worker_context(&opencode, &workers, &json!({"runs":"codex","model":"gpt-6.3-astra"}), &catalog, &codex);
        assert_eq!(astra.list_label(), "272k");
        assert_eq!(astra.detail_label(), "272k (within 400k cap)");

        let uncapped_override =
            resolve_worker_context(&opencode, &workers, &json!({"runs":"codex","model":"gpt-6.2-sol","maxContext":0}), &catalog, &codex);
        assert_eq!(uncapped_override.list_label(), "500k");
        assert_eq!(uncapped_override.detail_label(), "500k");

        let oc_sol = resolve_worker_context(&opencode, &workers, &json!({"runs":"opencode","agent":"sol"}), &catalog, &codex);
        assert_eq!(oc_sol.list_label(), "500k → 400k");

        let oc_flash = resolve_worker_context(&opencode, &workers, &json!({"runs":"opencode","agent":"flash"}), &catalog, &codex);
        assert_eq!(oc_flash.list_label(), "128k");

        let personal = json!({ "maxContext": 400_000, "magicContextInJobs": true, "workers": {} });
        let oc_personal = resolve_worker_context(&opencode, &personal, &json!({"runs":"opencode","agent":"sol"}), &catalog, &codex);
        assert_eq!(oc_personal.list_label(), "500k (not capped)");
        assert!(oc_personal.detail_label().contains("personal OpenCode"));

        let claude_opus = resolve_worker_context(&opencode, &workers, &json!({"runs":"claude","model":"opus"}), &catalog, &codex);
        assert_eq!(claude_opus.list_label(), "1M → 400k");

        let claude_haiku = resolve_worker_context(&opencode, &workers, &json!({"runs":"claude","model":"haiku"}), &catalog, &codex);
        assert_eq!(claude_haiku.list_label(), "200k");

        let agy = resolve_worker_context(&opencode, &workers, &json!({"runs":"antigravity","model":"gemini-4-neon"}), &catalog, &codex);
        assert_eq!(agy.list_label(), "cap not supported");
        assert_eq!(agy.detail_label(), "unknown · cap not supported by agy");

        let no_cap = json!({ "workers": {} });
        let agy_nocap = resolve_worker_context(&opencode, &no_cap, &json!({"runs":"antigravity"}), &catalog, &codex);
        assert_eq!(agy_nocap.list_label(), "unknown");
    }

    #[test]
    fn opencode_context_preview_supports_singular_agent_and_known_model_limits() {
        let opencode = json!({
            "agent": {
                "solo": { "model": "vendor/big-model" }
            }
        });
        let mut codex = sample_codex();
        codex.opencode_model_limits.insert("vendor/big-model".into(), 500_000);
        let workers = json!({ "maxContext": 250_000, "workers": {} });
        let info = resolve_worker_context(&opencode, &workers, &json!({"runs":"opencode","agent":"solo"}), &[], &codex);
        assert_eq!(info.window, Some(500_000));
        assert_eq!(info.effective_cap, Some(250_000));
        assert_eq!(info.list_label(), "500k → 250k");
    }
}
