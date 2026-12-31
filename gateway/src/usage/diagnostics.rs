//! Bounded, in-memory diagnostics for the operator. Never collect raw errors,
//! request paths, headers, user content or tool arguments.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{cache_reuse_percent, Counts, Stats};

const RECENT: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Diagnostics {
    pub peak_slots: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub claude_safety_stops: u64,
    pub cache_reuse_percent: Option<f64>,
    pub rss_bytes: Option<u64>,
    pub service_bytes: Option<u64>,
    pub restarts: BTreeMap<String, u64>,
    pub recent: Vec<DiagnosticEvent>,
}

/// A refused HTTP request or an abnormal run ending (which can happen
/// after a streaming 200). The two streams of events are not additive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticEvent {
    pub at: u64,
    pub reason: String,
    pub status: Option<u16>,
    pub route: Option<String>,
    pub run_id: Option<String>,
    pub model: Option<String>,
    pub duration_secs: Option<u64>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Stats {
    pub(crate) fn claude_safety_stops(&self, n: u64) {
        self.inner().claude_safety_stops += n;
    }

    pub(crate) fn acquire_slot(&self) {
        let mut inner = self.inner();
        inner.occupied += 1;
        inner.peak_slots = inner.peak_slots.max(inner.occupied);
    }

    pub(crate) fn release_slot(&self) {
        self.inner().occupied -= 1;
    }

    pub(crate) fn occupied(&self) -> u64 {
        self.inner().occupied
    }

    pub(crate) fn add_usage(&self, counts: &Counts) {
        self.inner().totals.add(counts);
    }

    fn remember(&self, event: DiagnosticEvent) {
        let mut inner = self.inner();
        if inner.recent.len() == RECENT {
            inner.recent.pop_back();
        }
        inner.recent.push_front(event);
    }

    pub(crate) fn http_failure(&self, kind: &'static str, route: &'static str, status: u16) {
        self.remember(DiagnosticEvent {
            at: crate::keys::now(),
            reason: kind.into(),
            status: Some(status),
            route: Some(route.into()),
            run_id: None,
            model: None,
            duration_secs: None,
        });
    }

    pub(crate) fn run_failure(&self, reason: &'static str, short_id: &str, model: &str, duration_secs: u64) {
        self.remember(DiagnosticEvent {
            at: crate::keys::now(),
            reason: reason.into(),
            status: None,
            route: None,
            run_id: Some(short_id.chars().take(8).collect()),
            model: Some(model.chars().take(128).collect()),
            duration_secs: Some(duration_secs),
        });
    }

    pub(crate) fn diagnostics(&self, restarts: BTreeMap<String, u64>) -> Diagnostics {
        let (rss_bytes, service_bytes) = memory();
        let inner = self.inner();
        let t = inner.totals;
        Diagnostics {
            peak_slots: inner.peak_slots,
            claude_safety_stops: inner.claude_safety_stops,
            cache_reuse_percent: cache_reuse_percent(t.input, t.cache_read, t.cache_creation),
            rss_bytes,
            service_bytes,
            restarts,
            recent: inner.recent.iter().cloned().collect(),
        }
    }
}

#[cfg(target_os = "linux")]
fn memory() -> (Option<u64>, Option<u64>) {
    use std::fs::read_to_string;
    let rss = read_to_string("/proc/self/status").ok().and_then(|s| {
        let kb = s.lines().find_map(|line| line.strip_prefix("VmRSS:"))?;
        kb.split_whitespace().next()?.parse::<u64>().ok()?.checked_mul(1024)
    });
    // Only report a dedicated gateway unit. An interactive shell's cgroup
    // or a container root could include completely unrelated processes.
    let service = read_to_string("/proc/self/cgroup").ok().and_then(|s| {
        let path = s.lines().find_map(|line| line.strip_prefix("0::/"))?;
        if path.split('/').any(|p| p == "..") || path.rsplit('/').next()? != "model-gateway.service" {
            return None;
        }
        read_to_string(format!("/sys/fs/cgroup/{path}/memory.current")).ok()?.trim().parse().ok()
    });
    (rss, service)
}

#[cfg(windows)]
fn memory() -> (Option<u64>, Option<u64>) {
    (workers_core::identity::working_set_bytes(), None)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn memory() -> (Option<u64>, Option<u64>) {
    (None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_are_bounded_weighted_and_since_start() {
        let stats = Stats::default();
        let snapshot = || stats.diagnostics(BTreeMap::new());
        assert_eq!(snapshot().cache_reuse_percent, None);
        for _ in 0..4 {
            stats.acquire_slot();
        }
        stats.release_slot();
        assert_eq!(stats.occupied(), 3);
        stats.add_usage(&Counts { cache_read: 3, ..Counts::default() });
        stats.add_usage(&Counts { input: 5, cache_creation: 2, ..Counts::default() });
        for _ in 0..RECENT {
            stats.http_failure("not_found", "(other)", 404);
        }
        stats.run_failure("timeout", "12345678abcdef", "test-model", 12);
        let d = snapshot();
        assert_eq!(d.cache_reuse_percent, Some(30.0));
        assert_eq!(d.peak_slots, 4);
        assert_eq!(d.recent.len(), RECENT);
        assert_eq!(d.recent[0].run_id.as_deref(), Some("12345678"));
        assert_eq!(d.recent[0].duration_secs, Some(12));
        assert_eq!(d.recent[1].status, Some(404));
        assert!(d.recent[1].model.is_none());
    }
}
