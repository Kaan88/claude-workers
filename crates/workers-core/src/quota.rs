use crate::{
    lock::{write_private_atomic, LockError, WorkerFileLock},
    paths::{registered_mcp_command, LocalPaths},
    workers::WorkerRuns,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Default, Clone, Deserialize, Serialize)]
#[serde(transparent)]
pub struct WorkerQuotas(Map<String, Value>);

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlanReading {
    read_at: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    group_name: Option<String>,
    windows: Vec<QuotaWindow>,
}

fn decode_plan_read_at(val: &Value) -> Option<f64> {
    val.as_object()?
        .get("readAt")?
        .as_f64()
        .filter(|v| v.is_finite())
}

fn decode_plan_reading(val: &Value) -> Option<PlanReading> {
    let obj = val.as_object()?;
    let read_at = obj.get("readAt")?.as_f64().filter(|v| v.is_finite())?;
    let group_name = obj
        .get("groupName")
        .and_then(Value::as_str)
        .map(str::to_string);
    let raw_windows = obj.get("windows")?.as_array()?;
    let windows = raw_windows
        .iter()
        .filter_map(|w| {
            let wo = w.as_object()?;
            let remaining = wo.get("remaining")?.as_f64().filter(|v| v.is_finite())?;
            let resets_at = wo.get("resetsAt")?.as_f64().filter(|v| v.is_finite())?;
            let rejected = wo.get("rejected").and_then(Value::as_bool).unwrap_or(false);
            let name = wo
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let reset_label = wo
                .get("resetLabel")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Some(QuotaWindow {
                name,
                remaining,
                resets_at,
                rejected,
                reset_label,
            })
        })
        .collect();
    Some(PlanReading {
        read_at,
        group_name,
        windows,
    })
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindow {
    pub name: String,
    pub remaining: f64,
    pub resets_at: f64,
    pub rejected: bool,
    pub reset_label: String,
}

#[derive(Debug, Clone)]
pub struct QuotaEntry {
    pub plan: String,
    pub group_name: Option<String>,
    pub windows: Vec<QuotaWindow>,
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
    /// Apply login invalidation only to consumers, never to the writer's read-modify-write.
    pub fn read_for_workers(file: PathBuf) -> Self {
        let home = env::var_os("CODEX_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::paths::home_path().join(".codex"));
        let mut quotas = Self::read(file);
        // A login or token refresh can replace auth.json. Only inspect its timestamp.
        if let Some(changed) = fs::metadata(home.join("auth.json"))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        {
            quotas.0.retain(|key, reading| {
                !(key == "codex" || key.starts_with("codex/"))
                    || decode_plan_read_at(reading)
                        .is_some_and(|ms| ms >= changed.as_millis() as f64)
            });
        }
        quotas
    }

    pub fn read(file: PathBuf) -> Self {
        fs::read_to_string(file)
            .ok()
            .and_then(|raw| crate::json_compat::parse_node_json_value(&raw).ok())
            .and_then(|v| match v {
                Value::Object(map) => Some(Self(map)),
                _ => None,
            })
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
        let (plan_key, raw_plan) = {
            let agy_keys = if runs == WorkerRuns::Antigravity {
                Some(match model {
                    Some(model) if !model.is_empty() && !model.starts_with("gemini-") => {
                        ["antigravity/3p", "antigravity/claude-and-gpt-models"]
                    }
                    _ => ["antigravity/gemini", "antigravity/gemini-models"],
                })
            } else {
                None
            };
            // Match Node's `Object.entries(readings).filter(...).sort(([, a], [, b]) => b.readAt - a.readAt)[0]`:
            // iterate in JSON insertion order and keep the first entry on equal `readAt` timestamps.
            let mut best: Option<(String, &Value, f64)> = None;
            for (key, v) in &self.0 {
                let matched = if let Some(keys) = agy_keys {
                    keys.contains(&key.as_str())
                } else {
                    key.as_str() == runner
                        || key.split_once('/').is_some_and(|(kind, _)| kind == runner)
                };
                if !matched {
                    continue;
                }
                let Some(ra) = decode_plan_read_at(v) else {
                    continue;
                };
                if best.as_ref().is_none_or(|b| ra > b.2) {
                    best = Some((key.clone(), v, ra));
                }
            }
            best.map(|(k, v, _)| (k, v))?
        };
        let plan = decode_plan_reading(raw_plan)?;
        // A weekly reset can be days away even after the account has changed.
        let age_ms = now_secs * 1000.0 - plan.read_at.floor();
        if !(0.0..900_000.0).contains(&age_ms) {
            return None;
        }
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

    pub fn has_recent_antigravity_quota(&self, now_ms: u64, max_age_ms: u64) -> bool {
        let now = now_ms as f64;
        let max_age = max_age_ms as f64;
        self.0.iter().any(|(plan, reading)| {
            plan.starts_with("antigravity/")
                && decode_plan_read_at(reading)
                    .is_some_and(|read_at| read_at <= now && now - read_at < max_age)
        })
    }

    fn label_at(&self, runs: WorkerRuns, model: Option<&str>, now: f64) -> Option<String> {
        let tight = self.tightest_at(runs, model, now)?;
        Some(quota_text(&tight, false))
    }
}

const CODEX_PLANS: &[&str] = &[
    "free",
    "go",
    "plus",
    "pro",
    "team",
    "business",
    "enterprise",
    "edu",
];

fn claude_window_name(raw: &str) -> &'static str {
    match raw {
        "five_hour" => "5-hour",
        "seven_day" => "weekly",
        "seven_day_overage_included" => "weekly with overage",
        "seven_day_sonnet" => "Sonnet weekly",
        "seven_day_opus" => "Opus weekly",
        "overage" => "overage",
        _ => "plan",
    }
}

/// Ports `quota.mjs:codexQuota`.
pub fn parse_codex_quota(frame: &Value) -> Option<QuotaEntry> {
    let rate_limits = frame.get("params")?.get("rateLimits")?.as_object()?;
    let plan_type = rate_limits
        .get("planType")
        .and_then(Value::as_str)
        .unwrap_or("");
    let plan = if CODEX_PLANS.contains(&plan_type) {
        format!("codex/{plan_type}")
    } else {
        "codex".to_string()
    };
    let mut windows = Vec::new();
    for key in ["primary", "secondary"] {
        let Some(obj) = rate_limits.get(key).and_then(Value::as_object) else {
            continue;
        };
        let Some(used_percent) = obj.get("usedPercent").and_then(Value::as_f64) else {
            continue;
        };
        let Some(window_mins) = obj.get("windowDurationMins").and_then(Value::as_f64) else {
            continue;
        };
        let Some(resets_at) = obj.get("resetsAt").and_then(Value::as_f64) else {
            continue;
        };
        if !used_percent.is_finite() || !window_mins.is_finite() || window_mins <= 0.0 {
            continue;
        }
        let name = if window_mins == 300.0 {
            "5-hour".to_string()
        } else if window_mins == 10080.0 {
            "weekly".to_string()
        } else if window_mins.fract() == 0.0 {
            format!("{}-minute", window_mins as i64)
        } else {
            format!("{window_mins}-minute")
        };
        if let Some(w) = make_window(&name, (100.0 - used_percent) / 100.0, resets_at, false) {
            windows.push(w);
        }
    }
    Some(QuotaEntry {
        plan,
        group_name: None,
        windows,
    })
}

/// Ports `quota.mjs:claudeQuota`.
pub fn parse_claude_quota(frame: &Value) -> Option<QuotaEntry> {
    let info = frame.get("rate_limit_info")?.as_object()?;
    let top = info
        .get("rateLimitType")
        .and_then(Value::as_str)
        .unwrap_or("");
    let top_status = info.get("status").and_then(Value::as_str).unwrap_or("");
    let top_resets = info.get("resetsAt").and_then(Value::as_f64);

    let records: Vec<(&str, &serde_json::Map<String, Value>)> = match info
        .get("unifiedWindows")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
    {
        Some(unified) => unified
            .iter()
            .filter_map(|(k, v)| v.as_object().map(|o| (k.as_str(), o)))
            .collect(),
        None => vec![(top, info)],
    };

    let mut windows = Vec::new();
    for &(wtype, entry) in &records {
        let entry_status = entry.get("status").and_then(Value::as_str).unwrap_or("");
        let rejected = entry_status == "rejected" || (wtype == top && top_status == "rejected");
        let remaining = entry
            .get("utilization")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .map_or(f64::NAN, |u| 1.0 - u);
        let resets_at = entry
            .get("resetsAt")
            .and_then(Value::as_f64)
            .or(if wtype == top { top_resets } else { None });
        if let Some(resets) = resets_at {
            if let Some(w) = make_window(claude_window_name(wtype), remaining, resets, rejected) {
                windows.push(w);
            }
        }
    }
    if top_status == "rejected" && !records.iter().any(|&(t, _)| t == top) {
        if let Some(resets) = top_resets {
            if let Some(w) = make_window(claude_window_name(top), 0.0, resets, true) {
                windows.push(w);
            }
        }
    }
    if windows.is_empty() {
        None
    } else {
        Some(QuotaEntry {
            plan: "claude".to_string(),
            group_name: None,
            windows,
        })
    }
}

/// Ports `quota.mjs:antigravityQuota`.
pub fn parse_antigravity_quota(data: &Value) -> Vec<QuotaEntry> {
    let Some(groups) = data
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("groups"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for group in groups {
        let Some(buckets) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        let name = group
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let prefix = buckets
            .iter()
            .filter_map(|b| b.get("id").and_then(Value::as_str))
            .find_map(|id| {
                let (head, tail) = id.rsplit_once('-')?;
                (!head.is_empty() && !tail.is_empty()).then_some(head.to_string())
            });
        let key = prefix.unwrap_or_else(|| slugify_group(name));
        if key.is_empty() {
            continue;
        }
        let mut windows = Vec::new();
        for bucket in buckets {
            if !bucket.is_object() {
                continue;
            }
            let suffix = bucket
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| id.rsplit('-').next())
                .unwrap_or("");
            let raw_win = bucket
                .get("window")
                .and_then(Value::as_str)
                .unwrap_or(suffix);
            let win_name = match raw_win {
                "weekly" => "weekly",
                "5h" => "5-hour",
                "daily" => "daily",
                "hourly" => "hourly",
                _ => "plan",
            };
            let Some(remaining) = bucket.get("remaining_fraction").and_then(Value::as_f64) else {
                continue;
            };
            let Some(reset_str) = bucket.get("reset_time").and_then(Value::as_str) else {
                continue;
            };
            let Some(resets_at) = parse_iso8601_secs(reset_str) else {
                continue;
            };
            if let Some(w) = make_window(win_name, remaining, resets_at, false) {
                windows.push(w);
            }
        }
        let stripped = strip_trailing_models(name);
        let group_name = if stripped.is_empty() {
            key.clone()
        } else {
            stripped
        };
        if !windows.is_empty() {
            out.push(QuotaEntry {
                plan: format!("antigravity/{key}"),
                group_name: Some(group_name),
                windows,
            });
        }
    }
    out
}

/// Records normalized quota entries into `quota.json` under `WorkerFileLock` + atomic write,
/// using the current timestamp. Matches `quota.mjs:quotaStore.record`.
pub fn record_quotas(file: &Path, entries: &[QuotaEntry]) -> io::Result<()> {
    let read_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    record_quotas_at(file, entries, read_at)
}

/// Records normalized quota entries into `quota.json` with an explicit ingestion timestamp
/// `read_at` (milliseconds since UNIX epoch).
pub fn record_quotas_at(file: &Path, entries: &[QuotaEntry], read_at: u64) -> io::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock = WorkerFileLock::acquire_as(file, "bridge quota", Duration::from_secs(5))
        .map_err(|e| io::Error::other(e.to_string()))?;
    lock.commit::<(), LockError>(|| {
        let mut readings = WorkerQuotas::read(file.to_path_buf());
        let mut changed = false;
        for entry in entries {
            if readings
                .0
                .get(&entry.plan)
                .and_then(decode_plan_read_at)
                .is_some_and(|existing_at| existing_at > read_at as f64)
            {
                continue;
            }
            let val = serde_json::json!({
                "readAt": read_at,
                "windows": entry.windows,
            });
            let mut val = val;
            if let Some(ref gn) = entry.group_name {
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("groupName".into(), Value::String(gn.clone()));
                }
            }
            readings.0.insert(entry.plan.clone(), val);
            changed = true;
        }
        if changed {
            let mut bytes = serde_json::to_vec(&readings).map_err(|e| LockError::Io(e.into()))?;
            bytes.push(b'\n');
            write_private_atomic(file, &bytes).map_err(LockError::Io)?;
        }
        Ok(())
    })
    .map_err(|e| io::Error::other(e.to_string()))
}

fn make_window(name: &str, remaining: f64, resets_at: f64, rejected: bool) -> Option<QuotaWindow> {
    if !resets_at.is_finite()
        || !(resets_at * 1000.0).is_finite()
        || (resets_at * 1000.0).abs() > 8.64e15
        || (!rejected && !remaining.is_finite())
    {
        return None;
    }
    let reset_label = format_reset_label(name, resets_at);
    Some(QuotaWindow {
        name: name.to_string(),
        remaining: if rejected {
            0.0
        } else {
            remaining.clamp(0.0, 1.0)
        },
        resets_at,
        rejected,
        reset_label,
    })
}

fn slugify_group(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for c in name.to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn strip_trailing_models(name: &str) -> String {
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with("models") {
        if let Some(prefix) = trimmed.get(..trimmed.len() - 6) {
            if prefix.ends_with(char::is_whitespace) {
                return prefix.trim_end().to_string();
            }
        }
    }
    trimmed.to_string()
}

fn parse_iso8601_secs(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.len() < 19 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    if s.as_bytes().get(4) != Some(&b'-') || s.as_bytes().get(7) != Some(&b'-') {
        return None;
    }
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let sep = *s.as_bytes().get(10)?;
    if sep != b'T' && sep != b't' && sep != b' ' {
        return None;
    }
    let hour: u32 = s.get(11..13)?.parse().ok()?;
    if s.as_bytes().get(13) != Some(&b':') || s.as_bytes().get(16) != Some(&b':') {
        return None;
    }
    let min: u32 = s.get(14..16)?.parse().ok()?;
    let sec: u32 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let mut rest = s.get(19..)?;
    let mut frac = 0.0f64;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len > 0 {
            let digits = &after_dot[..digits_len.min(9)];
            let val: f64 = digits.parse().ok()?;
            frac = val / 10f64.powi(digits.len() as i32);
            rest = &after_dot[digits_len..];
        }
    }
    let tz_offset_secs: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else if rest.starts_with('+') || rest.starts_with('-') {
        let sign = if rest.starts_with('-') { -1 } else { 1 };
        let tz = &rest[1..];
        let (tzh, tzm) = if let Some((h, m)) = tz.split_once(':') {
            (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?)
        } else if tz.len() == 4 && tz.is_ascii() {
            (
                tz.get(0..2)?.parse::<i64>().ok()?,
                tz.get(2..4)?.parse::<i64>().ok()?,
            )
        } else {
            return None;
        };
        sign * (tzh * 3600 + tzm * 60)
    } else {
        return None;
    };
    let days = days_from_civil(year, month, day);
    let total =
        days * 86_400 + (hour as i64) * 3600 + (min as i64) * 60 + (sec as i64) - tz_offset_secs;
    Some((total as f64) + frac)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

fn format_reset_label(name: &str, resets_at_secs: f64) -> String {
    let (month, day, hour, minute) = local_mdhm(resets_at_secs as i64);
    if name == "5-hour" || name == "hourly" {
        format!("{hour:02}:{minute:02}")
    } else {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        let m_str = MONTHS
            .get(month.saturating_sub(1) as usize)
            .copied()
            .unwrap_or("Jan");
        format!("{m_str} {day}")
    }
}

#[cfg(windows)]
fn local_mdhm(epoch_secs: i64) -> (u16, u16, u16, u16) {
    use windows_sys::Win32::{
        Foundation::{FILETIME, SYSTEMTIME},
        System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
    };
    const EPOCH_DIFF: i128 = 116_444_736_000_000_000;
    let ticks = (EPOCH_DIFF + (epoch_secs as i128) * 10_000_000).max(0) as u64;
    let ft = FILETIME {
        dwLowDateTime: (ticks & 0xffff_ffff) as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    // SAFETY: Valid stack-allocated pointers.
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) != 0
        {
            return (local.wMonth, local.wDay, local.wHour, local.wMinute);
        }
    }
    utc_mdhm(epoch_secs)
}

#[cfg(not(windows))]
fn local_mdhm(epoch_secs: i64) -> (u16, u16, u16, u16) {
    utc_mdhm(epoch_secs)
}

fn utc_mdhm(epoch_secs: i64) -> (u16, u16, u16, u16) {
    let days = epoch_secs.div_euclid(86_400);
    let secs_of_day = epoch_secs.rem_euclid(86_400) as u16;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u16;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u16;
    (m, d, secs_of_day / 3600, (secs_of_day % 3600) / 60)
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
            setting("TEMP").or_else(|| setting("TMP")).or_else(|| {
                setting("SystemRoot")
                    .or_else(|| setting("windir"))
                    .map(|root| root.join("temp"))
            })
        } else {
            setting("TMPDIR")
                .or_else(|| setting("TMP"))
                .or_else(|| setting("TEMP"))
                .or_else(|| Some(PathBuf::from("/tmp")))
        };
        temp.unwrap_or_else(env::temp_dir).join("claude-workers")
    });
    state.join("quota.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weekly_rejection_expires_after_fifteen_minutes_even_before_reset() {
        let quotas: WorkerQuotas = serde_json::from_str(
            r#"{"codex/pro":{"readAt":10000,"windows":[{"name":"weekly","remaining":0.0,"resetsAt":500000,"rejected":true,"resetLabel":"later"}]}}"#,
        ).unwrap();
        let quota = |now| quotas.tightest_at(WorkerRuns::Codex, None, now);
        assert!(quota(9.0).is_none());
        assert!(quota(909.9).unwrap().rejected);
        assert!(quota(910.0).is_none());
    }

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

    #[test]
    fn antigravity_quota_parses_prefixes_slugs_and_records_atomically() {
        let data = serde_json::json!({
            "command": {
                "data": {
                    "groups": [
                        {
                            "name": "Other Models",
                            "buckets": [{ "id": "some-group-daily", "window": "daily", "remaining_fraction": 0.5, "reset_time": "2099-12-20T22:14:19Z" }]
                        },
                        {
                            "name": "  Claude and GPT models  ",
                            "buckets": [{ "window": "hourly", "remaining_fraction": 0.5, "reset_time": "2099-12-20T22:14:19Z" }]
                        }
                    ]
                }
            }
        });
        let entries = parse_antigravity_quota(&data);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].plan, "antigravity/some-group");
        assert_eq!(entries[0].windows[0].name, "daily");
        assert_eq!(entries[1].plan, "antigravity/claude-and-gpt-models");
        assert_eq!(entries[1].group_name.as_deref(), Some("Claude and GPT"));
        assert_eq!(entries[1].windows[0].name, "hourly");

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("quota.json");
        record_quotas(&file, &entries).unwrap();
        let loaded = WorkerQuotas::read(file);
        let tight = loaded
            .tightest(WorkerRuns::Antigravity, Some("claude-sonnet-5-5"))
            .unwrap();
        assert_eq!(tight.group_name.as_deref(), Some("Claude and GPT"));
        assert!(loaded
            .tightest(WorkerRuns::Antigravity, Some("gemini-4-neon"))
            .is_none());
    }

    #[test]
    fn codex_and_claude_quota_parsers_match_node() {
        let codex_frame = serde_json::json!({
            "method": "account/rateLimits/updated",
            "params": {
                "rateLimits": {
                    "planType": "pro",
                    "primary": { "usedPercent": 46, "windowDurationMins": 10080, "resetsAt": 4102444800u64 },
                    "secondary": { "usedPercent": 97, "windowDurationMins": 300, "resetsAt": 4102444800u64 }
                }
            }
        });
        let cx = parse_codex_quota(&codex_frame).unwrap();
        assert_eq!(cx.plan, "codex/pro");
        assert_eq!(cx.windows.len(), 2);
        assert_eq!(cx.windows[0].name, "weekly");
        assert!((cx.windows[0].remaining - 0.54).abs() < 1e-9);
        assert_eq!(cx.windows[1].name, "5-hour");
        assert!((cx.windows[1].remaining - 0.03).abs() < 1e-9);

        let claude_frame = serde_json::json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "allowed_warning",
                "resetsAt": 4102444800u64,
                "rateLimitType": "seven_day_overage_included",
                "utilization": 0.97,
                "unifiedWindows": {
                    "five_hour": { "utilization": 0.4, "resetsAt": 4102444800u64, "status": "allowed" },
                    "seven_day": { "utilization": 0.71, "resetsAt": 4102444800u64, "status": "allowed" },
                    "seven_day_overage_included": { "utilization": 0.97, "resetsAt": 4102444800u64, "status": "allowed_warning" }
                }
            }
        });
        let cc = parse_claude_quota(&claude_frame).unwrap();
        assert_eq!(cc.plan, "claude");
        assert_eq!(cc.windows.len(), 3);

        let claude_rejected = serde_json::json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": "rejected",
                "resetsAt": 4102444800u64,
                "rateLimitType": "seven_day_overage_included",
                "utilization": 0.97
            }
        });
        let rej = parse_claude_quota(&claude_rejected).unwrap();
        assert_eq!(rej.windows.len(), 1);
        assert!(rej.windows[0].rejected);
        assert_eq!(rej.windows[0].remaining, 0.0);
        assert_eq!(rej.windows[0].name, "weekly with overage");
    }

    #[test]
    fn malformed_sibling_entry_does_not_hide_valid_readings_or_get_wiped() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("quota.json");
        fs::write(
            &file,
            r#"{
              "claude": {
                "readAt": 1700000000000.5,
                "windows": [
                  { "name": "5-hour", "remaining": 0.01, "resetsAt": 4102444800, "rejected": false, "resetLabel": "18:00" }
                ]
              },
              "future-runner": { "readAt": 1700000000001 }
            }"#,
        )
        .unwrap();

        let quotas = WorkerQuotas::read(file.clone());
        let tightest = quotas
            .tightest_at(WorkerRuns::Claude, None, 1_700_000_000.0)
            .expect("valid claude reading must not be hidden by malformed sibling");
        assert!((tightest.remaining - 0.01).abs() < 1e-9);

        // Recording another plan must preserve BOTH existing claude AND future-runner entries.
        let codex = QuotaEntry {
            plan: "codex/pro".into(),
            group_name: None,
            windows: vec![QuotaWindow {
                name: "weekly".into(),
                remaining: 0.75,
                resets_at: 4_102_444_800.0,
                rejected: false,
                reset_label: "Dec 20".into(),
            }],
        };
        record_quotas(&file, &[codex]).unwrap();

        let raw: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert!(
            raw.get("claude").is_some(),
            "claude reading must be preserved"
        );
        assert!(
            raw.get("future-runner").is_some(),
            "unknown/malformed entry must be preserved"
        );
        assert!(
            raw.get("codex/pro").is_some(),
            "new reading must be written"
        );
    }

    #[test]
    fn unicode_reset_timestamp_and_group_name_do_not_panic() {
        // Multi-byte UTF-8 timezone "+💥" (4 bytes) previously panicked on tz[0..2].
        let val = serde_json::json!({
            "groups": [{
                "name": "é models",
                "remainingFraction": 0.5,
                "resetTime": "2026-12-20T18:00:00+💥"
            }]
        });
        let entries = parse_antigravity_quota(&val);
        assert!(entries.is_empty());
        assert!(parse_iso8601_secs("2026-12-20T18:00:00+💥").is_none());
        assert!(parse_iso8601_secs("2026-12-20T18:00:00+0200").is_some());
    }

    #[test]
    fn equal_timestamp_plans_match_node_first_entry_tie_break() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("quota.json");
        // Plus appears first with 1%, Pro appears second with 80%, identical readAt:
        // Node's stable descending sort picks the first entry ("codex/plus", 1%).
        fs::write(
            &file,
            r#"{
              "codex/plus": {
                "readAt": 1700000000000,
                "windows": [{ "name": "5-hour", "remaining": 0.01, "resetsAt": 4102444800, "rejected": false, "resetLabel": "18:00" }]
              },
              "codex/pro": {
                "readAt": 1700000000000,
                "windows": [{ "name": "5-hour", "remaining": 0.80, "resetsAt": 4102444800, "rejected": false, "resetLabel": "18:00" }]
              }
            }"#,
        )
        .unwrap();
        let q = WorkerQuotas::read(file.clone());
        let picked = q
            .tightest_at(WorkerRuns::Codex, None, 1_700_000_000.0)
            .expect("codex quota");
        assert_eq!(picked.plan, "codex/plus");
        assert!((picked.remaining - 0.01).abs() < 1e-9);

        // Reversed JSON insertion order (Pro first, Plus second): picks "codex/pro".
        fs::write(
            &file,
            r#"{
              "codex/pro": {
                "readAt": 1700000000000,
                "windows": [{ "name": "5-hour", "remaining": 0.80, "resetsAt": 4102444800, "rejected": false, "resetLabel": "18:00" }]
              },
              "codex/plus": {
                "readAt": 1700000000000,
                "windows": [{ "name": "5-hour", "remaining": 0.01, "resetsAt": 4102444800, "rejected": false, "resetLabel": "18:00" }]
              }
            }"#,
        )
        .unwrap();
        let q2 = WorkerQuotas::read(file);
        let picked2 = q2
            .tightest_at(WorkerRuns::Codex, None, 1_700_000_000.0)
            .expect("codex quota");
        assert_eq!(picked2.plan, "codex/pro");
        assert!((picked2.remaining - 0.80).abs() < 1e-9);
    }

    #[test]
    fn lone_surrogate_in_unrelated_quota_value_does_not_invalidate_store() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("quota.json");
        fs::write(
            &file,
            r#"{"claude":{"readAt":1700000000000,"windows":[{"name":"5-hour","remaining":0.01,"resetsAt":4102444800,"rejected":false,"resetLabel":"18:00"}]},"unrelated":{"note":"cut emoji \ud83d"}}"#,
        )
        .unwrap();
        let q = WorkerQuotas::read(file.clone());
        let picked = q
            .tightest_at(WorkerRuns::Claude, None, 1_700_000_000.0)
            .expect("valid claude reading must survive unrelated lone surrogate");
        assert!((picked.remaining - 0.01).abs() < 1e-9);

        // Recording another plan must preserve both claude and the unrelated entry.
        record_quotas_at(
            &file,
            &[QuotaEntry {
                plan: "codex/plus".into(),
                group_name: None,
                windows: vec![QuotaWindow {
                    name: "5-hour".into(),
                    remaining: 0.5,
                    resets_at: 4_102_444_800.0,
                    rejected: false,
                    reset_label: "18:00".into(),
                }],
            }],
            1_700_000_005_000,
        )
        .unwrap();
        let raw: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert!(raw.get("claude").is_some());
        assert!(raw.get("codex/plus").is_some());
        assert!(raw.get("unrelated").is_some());
    }
}
