use crate::{
    paths::{registered_mcp_command, LocalPaths},
    workers::WorkerRuns,
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    env, fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Default, Deserialize)]
#[serde(transparent)]
pub struct WorkerQuotas(BTreeMap<String, PlanReading>);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlanReading {
    read_at: u64,
    group_name: Option<String>,
    windows: Vec<QuotaWindow>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuotaWindow {
    name: String,
    remaining: f64,
    resets_at: f64,
    rejected: bool,
    reset_label: String,
}

#[derive(Debug, Clone)]
pub struct TightestQuota {
    pub plan: String,
    pub runner: WorkerRuns,
    pub group_name: Option<String>,
    pub name: String,
    pub remaining: f64,
    pub resets_at: f64,
    pub rejected: bool,
    pub reset_label: String,
}

pub fn quota_plan(runs: WorkerRuns, model: Option<&str>) -> &'static str {
    if runs != WorkerRuns::Antigravity {
        return runs.as_str();
    }
    match model {
        Some(m) if !m.is_empty() && !m.starts_with("gemini-") => "antigravity/3p",
        _ => "antigravity/gemini",
    }
}

pub fn quota_text(entry: &TightestQuota, show_plan: bool) -> String {
    let title = match entry.runner {
        WorkerRuns::Codex => "Codex",
        WorkerRuns::Claude => "Claude",
        WorkerRuns::Antigravity => "Antigravity",
        WorkerRuns::OpenCode => "",
    };
    let tier = if entry.runner == WorkerRuns::Antigravity {
        entry.group_name.as_deref()
    } else if show_plan {
        entry.plan.split_once('/').map(|(_, t)| t)
    } else {
        None
    };
    let percent = ((entry.remaining * 10_000.0).round() / 100.0) + 0.0;
    let tier_part = tier
        .filter(|t| !t.is_empty())
        .map_or_else(String::new, |t| format!(" {t}"));
    format!(
        "{title}{tier_part} {} limit {percent}% left, resets {}",
        entry.name, entry.reset_label
    )
}

impl WorkerQuotas {
    pub fn read(file: PathBuf) -> Self {
        fs::read(file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn worker_label(&self, runs: Option<WorkerRuns>, model: Option<&str>) -> Option<String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_secs_f64();
        self.label_at(runs?, model, now)
    }

    pub fn tightest(&self, runs: WorkerRuns, model: Option<&str>) -> Option<TightestQuota> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_secs_f64();
        self.tightest_at(runs, model, now)
    }

    pub fn tightest_at(
        &self,
        runs: WorkerRuns,
        model: Option<&str>,
        now_secs: f64,
    ) -> Option<TightestQuota> {
        let runner = runs.as_str();
        if runs == WorkerRuns::OpenCode {
            return None;
        }
        let (plan_key, plan) = if runs == WorkerRuns::Antigravity {
            let keys = match model {
                Some(model) if !model.is_empty() && !model.starts_with("gemini-") => {
                    ["antigravity/3p", "antigravity/claude-and-gpt-models"]
                }
                _ => ["antigravity/gemini", "antigravity/gemini-models"],
            };
            keys.iter()
                .filter_map(|key| self.0.get(*key).map(|p| ((*key).to_string(), p)))
                .max_by_key(|(_, plan)| plan.read_at)?
        } else {
            self.0
                .iter()
                .filter(|(key, _)| {
                    key.as_str() == runner
                        || key.split_once('/').is_some_and(|(kind, _)| kind == runner)
                })
                .max_by_key(|(_, plan)| plan.read_at)
                .map(|(k, p)| (k.clone(), p))?
        };
        let window = plan
            .windows
            .iter()
            .filter(|window| window.resets_at > now_secs && window.remaining.is_finite())
            .min_by(|a, b| {
                b.rejected
                    .cmp(&a.rejected)
                    .then(a.remaining.total_cmp(&b.remaining))
            })?;
        Some(TightestQuota {
            plan: plan_key,
            runner: runs,
            group_name: plan.group_name.clone(),
            name: window.name.clone(),
            remaining: window.remaining,
            resets_at: window.resets_at,
            rejected: window.rejected,
            reset_label: window.reset_label.clone(),
        })
    }

    fn label_at(&self, runs: WorkerRuns, model: Option<&str>, now: f64) -> Option<String> {
        let tight = self.tightest_at(runs, model, now)?;
        Some(quota_text(&tight, false))
    }
}

/// Match the bridge's Windows state directory, including a registration-level
/// environment override. A desktop app launched in another shell can still
/// read the same state as the registered bridge.
pub fn worker_quota_file(paths: &LocalPaths) -> PathBuf {
    let command = registered_mcp_command(paths).ok();
    let setting = |name: &str| {
        command
            .as_ref()
            .and_then(|command| {
                command
                    .get_envs()
                    .find(|(key, _)| key.to_string_lossy().eq_ignore_ascii_case(name))
                    .and_then(|(_, value)| value.map(PathBuf::from))
            })
            .or_else(|| env::var_os(name).map(PathBuf::from))
            .filter(|path| !path.as_os_str().is_empty())
    };
    let state = setting("WORKERS_STATE_DIR").unwrap_or_else(|| {
        let temp = if cfg!(windows) {
            setting("TEMP").or_else(|| setting("TMP"))
        } else {
            setting("TMPDIR")
                .or_else(|| setting("TMP"))
                .or_else(|| setting("TEMP"))
        };
        temp.unwrap_or_else(env::temp_dir).join("claude-workers")
    });
    state.join("quota.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tightest_fresh_window_is_shown_for_the_latest_plan() {
        let quotas: WorkerQuotas = serde_json::from_str(
            r#"{
            "codex/plus":{"readAt":1,"windows":[{"name":"weekly","remaining":0.01,"resetsAt":1000,"rejected":false,"resetLabel":"Dec 20"}]},
            "codex/pro":{"readAt":2,"windows":[
                {"name":"weekly","remaining":0.54,"resetsAt":1000,"rejected":false,"resetLabel":"Dec 20"},
                {"name":"5-hour","remaining":0.12,"resetsAt":500,"rejected":false,"resetLabel":"18:00"}
            ]}
        }"#,
        )
        .unwrap();
        assert_eq!(
            quotas.label_at(WorkerRuns::Codex, None, 10.0).as_deref(),
            Some("Codex 5-hour limit 12% left, resets 18:00")
        );
        assert_eq!(
            quotas.label_at(WorkerRuns::Codex, None, 500.0).as_deref(),
            Some("Codex weekly limit 54% left, resets Dec 20")
        );
        assert!(quotas.label_at(WorkerRuns::Codex, None, 1000.0).is_none());
        assert!(quotas.label_at(WorkerRuns::OpenCode, None, 10.0).is_none());
    }

    #[test]
    fn antigravity_workers_show_their_own_groups_tightest_window() {
        let quotas: WorkerQuotas = serde_json::from_str(
            r#"{
            "antigravity/gemini":{"readAt":1,"groupName":"Gemini","windows":[
                {"name":"weekly","remaining":0.9989,"resetsAt":1000,"rejected":false,"resetLabel":"Dec 21"},
                {"name":"5-hour","remaining":1,"resetsAt":500,"rejected":false,"resetLabel":"18:00"}
            ]},
            "antigravity/claude-and-gpt-models":{"readAt":2,"groupName":"Claude and GPT","windows":[
                {"name":"5-hour","remaining":0.04,"resetsAt":500,"rejected":false,"resetLabel":"18:00"},
                {"name":"weekly","remaining":0.65,"resetsAt":1000,"rejected":false,"resetLabel":"Dec 21"}
            ]}
        }"#,
        )
        .unwrap();
        let label = |model, now| quotas.label_at(WorkerRuns::Antigravity, model, now);
        for model in [Some("gemini-4-hydrogen-high"), Some(""), None] {
            assert_eq!(
                label(model, 10.0).as_deref(),
                Some("Antigravity Gemini weekly limit 99.89% left, resets Dec 21")
            );
        }
        for model in [Some("claude-sonnet-5-5-high"), Some("gpt-model")] {
            assert_eq!(
                label(model, 10.0).as_deref(),
                Some("Antigravity Claude and GPT 5-hour limit 4% left, resets 18:00")
            );
            assert_eq!(
                label(model, 500.0).as_deref(),
                Some("Antigravity Claude and GPT weekly limit 65% left, resets Dec 21")
            );
        }
    }

    #[test]
    fn antigravity_readings_without_a_group_are_ignored() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            file.path(),
            r#"{
            "antigravity":{"readAt":2,"windows":[{"name":"weekly","remaining":0.04,"resetsAt":500,"rejected":false,"resetLabel":"Dec 20"}]},
            "claude":{"readAt":1,"windows":[{"name":"weekly","remaining":0.54,"resetsAt":1000,"rejected":false,"resetLabel":"Dec 21"}]}
        }"#,
        )
        .unwrap();
        let quotas = WorkerQuotas::read(file.path().to_path_buf());
        assert!(quotas
            .label_at(WorkerRuns::Antigravity, None, 10.0)
            .is_none());
        assert!(quotas
            .label_at(
                WorkerRuns::Antigravity,
                Some("claude-sonnet-5-5-high"),
                10.0
            )
            .is_none());
        assert_eq!(
            quotas.label_at(WorkerRuns::Claude, None, 10.0).as_deref(),
            Some("Claude weekly limit 54% left, resets Dec 21")
        );
    }
}
