//! OpenCode hosts the bridge: namespace explicitly configured workers, using one view
//! for discovery, dispatch and session lookup. Never rewrite workers.json.
use crate::config::WorkerSettings;
use std::{collections::HashSet, fs, path::PathBuf};
use workers_core::{jsonc::decode_jsonc, workers::WorkerRuns};

#[derive(Debug, Clone)]
pub struct Host {
    pub default: Option<String>,
}

impl Host {
    pub fn filter(&self, mut set: WorkerSettings, files: &[PathBuf]) -> WorkerSettings {
        let mut taken = HashSet::new();
        for path in files {
            let text = match fs::read_to_string(path) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    eprintln!("Cannot read {}", path.display());
                    return WorkerSettings::default();
                }
            };
            let Ok(cfg) = decode_jsonc(text.trim_start_matches('\u{feff}')) else {
                eprintln!("Cannot parse {}", path.display());
                return WorkerSettings::default();
            };
            for key in ["agent", "agents", "provider", "providers"] {
                if let Some(entries) = cfg[key].as_object() {
                    taken.extend(entries.keys().cloned());
                }
            }
        }
        let mut preferred = None;
        set.workers.retain_mut(|worker| {
            let prefix = match worker.runs {
                WorkerRuns::OpenCode => "oc-",
                WorkerRuns::Claude => "cc-",
                WorkerRuns::Codex => "codex-",
                WorkerRuns::Antigravity => "agy-",
            };
            let was_default = worker.name == set.def;
            if !worker.name.starts_with(prefix) {
                worker.name.insert_str(0, prefix);
            }
            if was_default {
                preferred = Some(worker.name.clone());
            }
            true
        });
        for worker in &set.workers {
            if !taken.insert(worker.name.clone()) {
                eprintln!("Duplicate OpenCode MCP worker alias: {}", worker.name);
                return WorkerSettings::default();
            }
        }
        set.def = self
            .default
            .clone()
            .filter(|name| set.get(name).is_some())
            .or(preferred)
            .or_else(|| set.workers.first().map(|w| w.name.clone()))
            .unwrap_or_default();
        set
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::worker_settings;
    use serde_json::json;

    #[test]
    fn preserves_settings_and_resolves_alias_defaults() {
        let original = worker_settings(&json!({
            "default":"review", "quotaReserve":17,
            "workers":{
                "native":{"runs":"opencode","agent":"native"},
                "cc-fast":{"runs":"claude","model":"haiku"},
                "review":{"runs":"codex","model":"gpt","readOnly":true,"instructions":"review"},
                "gem":{"runs":"antigravity","model":"gemini"},
                "off":{"runs":"claude","disabled":true}
            }
        }));
        let filtered = Host { default: None }.filter(original.clone(), &[]);
        assert_eq!(
            filtered.names(),
            ["oc-native", "cc-fast", "codex-review", "agy-gem"]
        );
        assert_eq!(filtered.def, "codex-review");
        assert_eq!(filtered.quota_reserve, 17.0);
        let review = filtered.get("codex-review").unwrap();
        assert!(review.read_only);
        assert_eq!(review.instructions, "review");
        let override_view = Host {
            default: Some("agy-gem".into()),
        }
        .filter(original, &[]);
        assert_eq!(override_view.def, "agy-gem");
    }

    #[test]
    fn ambiguous_aliases_fail_closed() {
        let host = Host { default: None };
        let set = worker_settings(&json!({"workers":{
            "review":{"runs":"codex"}, "codex-review":{"runs":"codex"}
        }}));
        assert_eq!(set.workers.len(), 2);
        assert!(host.filter(set, &[]).workers.is_empty());
    }
}
