use super::{paths::registered_mcp_command, LocalPaths, WorkerRuns};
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

impl WorkerQuotas {
    pub fn read(file: PathBuf) -> Self {
        fs::read(file).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
    }

    pub fn worker_label(&self, runs: Option<WorkerRuns>) -> Option<String> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs_f64();
        self.label_at(runs?, now)
    }

    fn label_at(&self, runs: WorkerRuns, now: f64) -> Option<String> {
        let runner = runs.as_str();
        let title = match runs {
            WorkerRuns::Codex => "Codex",
            WorkerRuns::Claude => "Claude",
            WorkerRuns::Antigravity => "Antigravity",
            WorkerRuns::OpenCode => return None,
        };
        let plan = self.0.iter()
            .filter(|(key, _)| key.as_str() == runner || key.split_once('/').is_some_and(|(kind, _)| kind == runner))
            .max_by_key(|(_, plan)| plan.read_at)?
            .1;
        let window = plan.windows.iter().filter(|window| window.resets_at > now && window.remaining.is_finite())
            .min_by(|a, b| b.rejected.cmp(&a.rejected).then(a.remaining.total_cmp(&b.remaining)))?;
        let percent = (window.remaining * 10_000.0).round() / 100.0;
        Some(format!("{title} {} limit {percent}% left, resets {}", window.name, window.reset_label))
    }
}

/// Match the bridge's Windows state directory, including a registration-level
/// environment override. A desktop app launched in another shell can still
/// read the same state as the registered bridge.
pub fn worker_quota_file(paths: &LocalPaths) -> PathBuf {
    let command = registered_mcp_command(paths).ok();
    let setting = |name: &str| {
        command.as_ref().and_then(|command| command.get_envs()
            .find(|(key, _)| key.to_string_lossy().eq_ignore_ascii_case(name))
            .and_then(|(_, value)| value.map(PathBuf::from)))
            .or_else(|| env::var_os(name).map(PathBuf::from))
            .filter(|path| !path.as_os_str().is_empty())
    };
    let state = setting("WORKERS_STATE_DIR").unwrap_or_else(|| {
        let temp = if cfg!(windows) { setting("TEMP").or_else(|| setting("TMP")) }
            else { setting("TMPDIR").or_else(|| setting("TMP")).or_else(|| setting("TEMP")) };
        temp.unwrap_or_else(env::temp_dir).join("claude-workers")
    });
    state.join("quota.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tightest_fresh_window_is_shown_for_the_latest_plan() {
        let quotas: WorkerQuotas = serde_json::from_str(r#"{
            "codex/plus":{"readAt":1,"windows":[{"name":"weekly","remaining":0.01,"resetsAt":1000,"rejected":false,"resetLabel":"Dec 20"}]},
            "codex/pro":{"readAt":2,"windows":[
                {"name":"weekly","remaining":0.54,"resetsAt":1000,"rejected":false,"resetLabel":"Dec 20"},
                {"name":"5-hour","remaining":0.12,"resetsAt":500,"rejected":false,"resetLabel":"18:00"}
            ]}
        }"#).unwrap();
        assert_eq!(quotas.label_at(WorkerRuns::Codex, 10.0).as_deref(), Some("Codex 5-hour limit 12% left, resets 18:00"));
        assert_eq!(quotas.label_at(WorkerRuns::Codex, 500.0).as_deref(), Some("Codex weekly limit 54% left, resets Dec 20"));
        assert!(quotas.label_at(WorkerRuns::Codex, 1000.0).is_none());
        assert!(quotas.label_at(WorkerRuns::OpenCode, 10.0).is_none());
    }
}
