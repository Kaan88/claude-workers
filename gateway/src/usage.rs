//! What the gateway counts: live figures since the start, and a usage history by key label,
//! model, route, day and hour that is kept in a file across restarts.
//!
//! Nothing here holds content: only labels the operator chose, model names from the gateway's
//! own list, fixed route names, fixed reasons, counts, token numbers and durations. The history
//! is bounded (400 days, 48 hours, 20000 rows) and written atomically with mode 600.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use serde_json::{json, Value};

use crate::stream::Usage;

mod diagnostics;
pub use diagnostics::{DiagnosticEvent, Diagnostics};

/// Percentage of reported input tokens served from cache, rounded to tenths.
pub fn cache_reuse_percent(input: u64, read: u64, creation: u64) -> Option<f64> {
    let total = input as u128 + read as u128 + creation as u128;
    (total != 0).then(|| ((read as u128 * 1000 + total / 2) / total) as f64 / 10.0)
}

pub fn cache_reuse_text(input: u64, read: u64, creation: u64) -> String {
    cache_reuse_percent(input, read, creation).map_or_else(|| "—".into(), |p| format!("{p:.1}%"))
}

/// One row's counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub requests: u64,
    pub runs: u64,
    pub errors: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_creation: u64,
    pub millis: u64,
}

impl Counts {
    pub fn add(&mut self, o: &Counts) {
        self.requests = self.requests.saturating_add(o.requests);
        self.runs = self.runs.saturating_add(o.runs);
        self.errors = self.errors.saturating_add(o.errors);
        self.input = self.input.saturating_add(o.input);
        self.output = self.output.saturating_add(o.output);
        self.cache_read = self.cache_read.saturating_add(o.cache_read);
        self.cache_creation = self.cache_creation.saturating_add(o.cache_creation);
        self.millis = self.millis.saturating_add(o.millis);
    }

    pub fn tokens(&mut self, u: &Usage) {
        self.input = self.input.saturating_add(u.input);
        self.output = self.output.saturating_add(u.output);
        self.cache_read = self.cache_read.saturating_add(u.cache_read);
        self.cache_creation = self.cache_creation.saturating_add(u.cache_creation);
    }

    fn json(&self) -> Value {
        json!({"requests": self.requests, "runs": self.runs, "errors": self.errors, "input": self.input,
            "output": self.output, "cache_read": self.cache_read, "cache_creation": self.cache_creation,
            "millis": self.millis})
    }

    fn summary_json(&self) -> Value {
        let mut v = self.json();
        v["cache_reuse_percent"] = json!(cache_reuse_percent(self.input, self.cache_read, self.cache_creation));
        v
    }

    fn of(v: &Value) -> Counts {
        let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
        Counts {
            requests: n("requests"),
            runs: n("runs"),
            errors: n("errors"),
            input: n("input"),
            output: n("output"),
            cache_read: n("cache_read"),
            cache_creation: n("cache_creation"),
            millis: n("millis"),
        }
    }
}

/// A row: the period (`YYYY-MM-DD` or `YYYY-MM-DDTHH`), the key label, the model, the route.
type Row = (String, String, String, String);

const MAX_DAYS: usize = 400;
const MAX_HOURS: usize = 48;
const MAX_ROWS: usize = 20_000;

/// The usage history.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct History {
    days: BTreeMap<Row, Counts>,
    hours: BTreeMap<Row, Counts>,
}

fn day_of(secs: u64) -> String {
    crate::log::utc(secs)[..10].to_string()
}

fn hour_of(secs: u64) -> String {
    crate::log::utc(secs)[..13].to_string()
}

/// Keeps the newest `keep` periods of a map, and at most `rows` rows.
fn prune(map: &mut BTreeMap<Row, Counts>, keep: usize, rows: usize) {
    let mut periods: Vec<&String> = map.keys().map(|k| &k.0).collect();
    periods.dedup();
    periods.sort();
    periods.dedup();
    if periods.len() > keep {
        let cut = periods[periods.len() - keep].clone();
        map.retain(|k, _| k.0 >= cut);
    }
    while map.len() > rows {
        let Some(first) = map.keys().next().cloned() else { break };
        map.remove(&first);
    }
}

impl History {
    pub fn record(&mut self, at: u64, label: &str, model: &str, route: &str, counts: &Counts) {
        let (l, m, r) = (label.to_string(), model.to_string(), route.to_string());
        self.days.entry((day_of(at), l.clone(), m.clone(), r.clone())).or_default().add(counts);
        self.hours.entry((hour_of(at), l, m, r)).or_default().add(counts);
        prune(&mut self.days, MAX_DAYS, MAX_ROWS);
        prune(&mut self.hours, MAX_HOURS, MAX_ROWS);
    }

    pub fn to_json(&self) -> Value {
        let rows = |map: &BTreeMap<Row, Counts>, name: &str| -> Vec<Value> {
            map.iter()
                .map(|((p, l, m, r), c)| {
                    let mut v = c.json();
                    v[name] = json!(p);
                    v["key"] = json!(l);
                    v["model"] = json!(m);
                    v["route"] = json!(r);
                    v
                })
                .collect()
        };
        json!({"version": 1, "days": rows(&self.days, "day"), "hours": rows(&self.hours, "hour")})
    }

    pub fn from_json(v: &Value) -> History {
        let mut h = History::default();
        let read = |list: Option<&Value>, name: &str, map: &mut BTreeMap<Row, Counts>| {
            for item in list.and_then(Value::as_array).into_iter().flatten().take(MAX_ROWS) {
                let s = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or("").chars().take(64).collect();
                let row: Row = (s(name), s("key"), s("model"), s("route"));
                if !row.0.is_empty() {
                    map.entry(row).or_default().add(&Counts::of(item));
                }
            }
        };
        read(v.get("days"), "day", &mut h.days);
        read(v.get("hours"), "hour", &mut h.hours);
        prune(&mut h.days, MAX_DAYS, MAX_ROWS);
        prune(&mut h.hours, MAX_HOURS, MAX_ROWS);
        h
    }

    /// Reads the history; a missing or unreadable file gives an empty one (and says so).
    pub fn load(path: &Path) -> (History, Option<String>) {
        match std::fs::read_to_string(path) {
            Ok(text) if text.len() <= 32 << 20 => match serde_json::from_str::<Value>(&text) {
                Ok(v) => (History::from_json(&v), None),
                Err(_) => (History::default(), Some("the usage file is not valid JSON; starting a new one".into())),
            },
            Ok(_) => (History::default(), Some("the usage file is too large; starting a new one".into())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (History::default(), None),
            Err(_) => (History::default(), Some("the usage file cannot be read; starting a new one".into())),
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        crate::keys::write_private(path, self.to_json().to_string().as_bytes())
    }

    /// The usage of the last `days` days (today and the `days - 1` days before it, in UTC, as
    /// seen at `now`): the total and the totals by key, model, route and day, all over those
    /// days only; and by hour for the last 24 hours.
    pub fn summary(&self, days: usize, now: u64) -> Value {
        let days = days.clamp(1, MAX_DAYS) as u64;
        let first_day = day_of(now.saturating_sub((days - 1) * 86_400));
        let first_hour = hour_of(now.saturating_sub(23 * 3600));
        let mut by: [BTreeMap<String, Counts>; 3] = Default::default();
        let mut total = Counts::default();
        let mut by_day: BTreeMap<String, Counts> = BTreeMap::new();
        for ((d, l, m, r), c) in self.days.iter().filter(|((d, ..), _)| *d >= first_day) {
            total.add(c);
            by[0].entry(l.clone()).or_default().add(c);
            by[1].entry(m.clone()).or_default().add(c);
            by[2].entry(r.clone()).or_default().add(c);
            by_day.entry(d.clone()).or_default().add(c);
        }
        let mut by_hour: BTreeMap<String, Counts> = BTreeMap::new();
        for ((h, ..), c) in self.hours.iter().filter(|((h, ..), _)| *h >= first_hour) {
            by_hour.entry(h.clone()).or_default().add(c);
        }
        let list = |m: &BTreeMap<String, Counts>| -> Vec<Value> {
            m.iter()
                .map(|(k, c)| {
                    let mut v = c.summary_json();
                    v["name"] = json!(k);
                    v
                })
                .collect()
        };
        json!({
            "days": days,
            "total": total.summary_json(),
            "by_key": list(&by[0]),
            "by_model": list(&by[1]),
            "by_route": list(&by[2]),
            "by_day": list(&by_day),
            "by_hour": list(&by_hour),
        })
    }
}

/// Live figures since the start.
#[derive(Debug)]
pub struct Stats {
    pub started: Instant,
    pub requests: AtomicU64,
    pub busy: AtomicU64,
    pub runs_started: AtomicU64,
    inner: Mutex<StatsInner>,
}

#[derive(Debug, Default)]
struct StatsInner {
    errors: BTreeMap<&'static str, u64>,
    run_ends: BTreeMap<&'static str, u64>,
    models: HashMap<String, u64>,
    occupied: u64,
    peak_slots: u64,
    claude_safety_stops: u64,
    totals: Counts,
    recent: std::collections::VecDeque<DiagnosticEvent>,
}

impl Default for Stats {
    fn default() -> Self {
        Stats {
            started: Instant::now(),
            requests: AtomicU64::new(0),
            busy: AtomicU64::new(0),
            runs_started: AtomicU64::new(0),
            inner: Mutex::new(StatsInner::default()),
        }
    }
}

impl Stats {
    fn inner(&self) -> std::sync::MutexGuard<'_, StatsInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn request(&self) {
        self.requests.fetch_add(1, Ordering::Relaxed);
    }

    /// An error answer, by its fixed kind.
    pub fn error(&self, kind: &'static str) {
        if kind == "rate_limit_exceeded" {
            self.busy.fetch_add(1, Ordering::Relaxed);
        }
        *self.inner().errors.entry(kind).or_default() += 1;
    }

    pub fn run_started(&self, model: &str) {
        self.runs_started.fetch_add(1, Ordering::Relaxed);
        let mut inner = self.inner();
        // Model names come from the gateway's own list; bounded anyway.
        if inner.models.len() < 256 || inner.models.contains_key(model) {
            *inner.models.entry(model.to_string()).or_default() += 1;
        }
    }

    pub fn run_ended(&self, reason: &'static str) {
        *self.inner().run_ends.entry(reason).or_default() += 1;
    }

    pub fn json(&self) -> Value {
        let inner = self.inner();
        let mut models: Vec<(&String, &u64)> = inner.models.iter().collect();
        models.sort();
        json!({
            "uptime_secs": self.started.elapsed().as_secs(),
            "requests": self.requests.load(Ordering::Relaxed),
            "busy_429": self.busy.load(Ordering::Relaxed),
            "runs_started": self.runs_started.load(Ordering::Relaxed),
            "errors": inner.errors,
            "run_ends": inner.run_ends,
            "runs_by_model": models.into_iter().map(|(k, v)| json!({"name": k, "runs": v})).collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400;

    #[test]
    fn reuse_is_weighted_by_input_including_writes() {
        assert_eq!(cache_reuse_text(2057, 58942, 0), "96.6%");
        assert_eq!(cache_reuse_text(0, 0, 0), "—");
        assert_eq!(cache_reuse_text(0, 0, 1), "0.0%");
        assert_eq!(cache_reuse_text(u64::MAX, u64::MAX, u64::MAX), "33.3%");
        let mut h = History::default();
        let t = 1_795_000_000;
        h.record(t, "a", "one", "chat", &Counts { cache_read: 3, ..Counts::default() });
        h.record(t, "b", "two", "chat", &Counts { input: 5, cache_creation: 2, output: 99, ..Counts::default() });
        let summary = h.summary(1, t);
        assert_eq!(summary["total"]["cache_reuse_percent"], 30.0);
        assert_eq!(summary["by_model"][0]["cache_reuse_percent"], 100.0);
        assert_eq!(summary["by_route"][0]["cache_reuse_percent"], 30.0);
        assert!(!h.to_json().to_string().contains("cache_reuse_percent"));
        assert!(crate::ctl::usage_text(&summary).contains("30.0%"));
    }

    #[test]
    fn records_by_day_hour_and_reads_back() {
        let mut h = History::default();
        let t = 1_795_000_000;
        let c = Counts { requests: 1, runs: 1, input: 10, output: 5, millis: 100, ..Counts::default() };
        h.record(t, "phone", "haiku", "messages", &c);
        h.record(t + 10, "phone", "haiku", "messages", &c);
        h.record(t + 3600, "laptop", "sonnet", "chat", &c);
        let s = h.summary(14, t + 3600);
        assert_eq!(s["total"]["requests"], 3);
        assert_eq!(s["total"]["input"], 30);
        assert_eq!(s["by_key"][1]["name"], "phone");
        assert_eq!(s["by_key"][1]["requests"], 2);
        assert_eq!(s["by_hour"].as_array().unwrap().len(), 2);
        let back = History::from_json(&h.to_json());
        assert_eq!(back, h);
    }

    #[test]
    fn stays_bounded() {
        let mut h = History::default();
        let c = Counts { requests: 1, ..Counts::default() };
        for d in 0..450 {
            h.record(1_700_000_000 + d * DAY, "k", "m", "r", &c);
        }
        let last = 1_700_000_000 + 449 * DAY;
        let s = h.summary(1000, last);
        assert_eq!(s["by_day"].as_array().unwrap().len(), MAX_DAYS);
        assert_eq!(s["by_hour"].as_array().unwrap().len(), 1, "one request in the last 24 hours");
        // Sums never overflow.
        let mut big = Counts { input: u64::MAX, ..Counts::default() };
        big.add(&Counts { input: 5, ..Counts::default() });
        assert_eq!(big.input, u64::MAX);
    }

    #[test]
    fn the_summary_counts_only_the_days_asked_for() {
        let mut h = History::default();
        let now = 1_795_000_000; // 2026-11-18T11:06:40Z
        let one = Counts { requests: 1, runs: 1, input: 10, output: 5, ..Counts::default() };
        // Today, yesterday, a week ago and a hundred days ago, with different keys and models.
        h.record(now, "phone", "haiku", "chat", &one);
        h.record(now - DAY, "phone", "sonnet", "chat", &one);
        h.record(now - 7 * DAY, "laptop", "haiku", "messages", &one);
        h.record(now - 100 * DAY, "old", "opus", "responses", &one);
        let names = |v: &Value| -> Vec<String> {
            v.as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap().to_string()).collect()
        };
        let s = h.summary(1, now);
        assert_eq!((s["days"].as_u64(), s["total"]["requests"].as_u64()), (Some(1), Some(1)));
        assert_eq!(names(&s["by_key"]), ["phone"]);
        assert_eq!(names(&s["by_model"]), ["haiku"]);
        assert_eq!(names(&s["by_day"]), ["2026-11-18"]);
        let s = h.summary(2, now);
        assert_eq!(s["total"]["requests"], 2);
        assert_eq!(names(&s["by_model"]), ["haiku", "sonnet"]);
        // Seven days end six days back: the request of a week ago is on the eighth day.
        assert_eq!(h.summary(7, now)["total"]["requests"], 2);
        let s = h.summary(8, now);
        assert_eq!(s["total"]["requests"], 3);
        assert_eq!(s["total"]["input"], 30);
        assert_eq!(names(&s["by_key"]), ["laptop", "phone"]);
        assert_eq!(names(&s["by_route"]), ["chat", "messages"]);
        assert_eq!(h.summary(100, now)["total"]["requests"], 3);
        let s = h.summary(400, now);
        assert_eq!(s["total"]["requests"], 4);
        assert_eq!(names(&s["by_key"]), ["laptop", "old", "phone"]);
        assert_eq!(names(&s["by_day"]).len(), 4);
        // Zero is read as one day; the hours are the last 24, whatever the days.
        assert_eq!(h.summary(0, now)["total"]["requests"], 1);
        h.record(now - 3600, "phone", "haiku", "chat", &one);
        h.record(now - 30 * 3600, "phone", "haiku", "chat", &one);
        assert_eq!(names(&h.summary(1, now)["by_hour"]), ["2026-11-18T10", "2026-11-18T11"]);
    }

    #[test]
    fn saves_privately_and_loads() {
        let dir = std::env::temp_dir().join(format!("gateway-usage-{}", crate::secret::random_hex(6).unwrap()));
        let path = dir.join("usage.json");
        let mut h = History::default();
        h.record(1_795_000_000, "a", "haiku", "chat", &Counts { requests: 2, ..Counts::default() });
        h.save(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let (back, note) = History::load(&path);
        assert_eq!(back, h);
        assert!(note.is_none());
        std::fs::write(&path, "{nope").unwrap();
        assert!(History::load(&path).1.is_some());
        assert!(History::load(&dir.join("missing.json")).1.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn live_figures() {
        let s = Stats::default();
        s.request();
        s.error("rate_limit_exceeded");
        s.error("NotFound");
        s.run_started("haiku");
        s.run_ended("finished");
        let v = s.json();
        assert_eq!(v["busy_429"], 1);
        assert_eq!(v["errors"]["NotFound"], 1);
        assert_eq!(v["runs_by_model"][0]["name"], "haiku");
        assert_eq!(v["run_ends"]["finished"], 1);
    }
}
