use crate::config::{
    is_short_job_id, is_uuid, is_valid_job_id, js_num, local_pool, mtime_ms, runner_from_model,
    Config, CLAUDE_PROVIDER, LOST_KEEP_MS, MESSAGE_RELAY_MS, SLOT_STALE_MS,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use workers_core::{
    identity::{alive, check_match, kill_verified_tree, ChildJob, ProcessMatch},
    quota::{record_quotas_at, QuotaEntry},
    workers::WorkerRuns,
};

enum QuotaWriteCmd {
    Record {
        entries: Vec<QuotaEntry>,
        read_at: u64,
    },
    Flush(tokio::sync::oneshot::Sender<()>),
}

/// Ordered per-bridge quota writer matching `quota.mjs:quotaStore`.
/// Timestamps readings at ingestion, serializes file-locked writes in FIFO order off the
/// Tokio executor (`spawn_blocking`), and provides a `flush()` barrier for admission and
/// job completion.
#[derive(Clone)]
pub struct QuotaWriter {
    file: PathBuf,
    tx: Option<tokio::sync::mpsc::UnboundedSender<QuotaWriteCmd>>,
}

impl QuotaWriter {
    pub fn new(file: PathBuf) -> Self {
        let tx = if tokio::runtime::Handle::try_current().is_ok() {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<QuotaWriteCmd>();
            let path = file.clone();
            tokio::spawn(async move {
                while let Some(cmd) = rx.recv().await {
                    match cmd {
                        QuotaWriteCmd::Record { entries, read_at } => {
                            let qf = path.clone();
                            match tokio::task::spawn_blocking(move || {
                                record_quotas_at(&qf, &entries, read_at)
                            })
                            .await
                            {
                                Ok(Ok(())) => {}
                                Ok(Err(e)) => eprintln!("Could not persist worker quota: {e}"),
                                Err(e) => eprintln!("Quota writer failed: {e}"),
                            }
                        }
                        QuotaWriteCmd::Flush(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            });
            Some(tx)
        } else {
            None
        };
        Self { file, tx }
    }

    /// Enqueues quota entries with the ingestion timestamp captured immediately.
    pub fn record(&self, entries: Vec<QuotaEntry>) {
        if entries.is_empty() {
            return;
        }
        let read_at = now_ms();
        if let Some(ref tx) = self.tx {
            if tx.send(QuotaWriteCmd::Record { entries, read_at }).is_err() {
                eprintln!("Quota writer stopped before recording a reading");
            }
        } else {
            if let Err(e) = record_quotas_at(&self.file, &entries, read_at) {
                eprintln!("Could not persist worker quota: {e}");
            }
        }
    }

    /// Waits until all quota writes enqueued before this call have completed.
    pub async fn flush(&self) {
        if let Some(ref tx) = self.tx {
            let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
            if tx.send(QuotaWriteCmd::Flush(ack_tx)).is_ok() {
                let _ = ack_rx.await;
            }
        }
    }

    /// Bounded variant of `flush()` for process shutdown so pending quota writes are persisted
    /// without hanging indefinitely if the quota lock is stuck.
    pub async fn flush_bounded(&self, limit: Duration) {
        if tokio::time::timeout(limit, self.flush()).await.is_err() {
            eprintln!("Quota flush timed out during shutdown. Recent readings may be missing.");
        }
    }
}

pub const NO_NOTICE: &str =
    "Call `result` again to keep waiting (one call, no status message in between).";
pub const LAST_TEXT_MAX: usize = 2000;

pub use workers_core::json_compat::{parse_node_json, parse_node_json_value};

pub fn base36(mut n: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".into();
    }
    let mut buf = Vec::new();
    while n > 0 {
        buf.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap_or_default()
}

pub fn clamp_ms(seconds: Option<f64>, fallback: u64, max: u64) -> u64 {
    match seconds {
        Some(s) if s.is_finite() && s > 0.0 => ((s * 1000.0) as u64).min(max),
        _ => fallback,
    }
}

/// Strips ANSI escape sequences (`\x1b\[[0-9;?]*[ -/]*[@-~]`).
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            i += 2;
            while i < bytes.len() && matches!(bytes[i], b'0'..=b'9' | b';' | b'?') {
                i += 1;
            }
            while i < bytes.len() && (0x20..=0x2f).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
        } else {
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Ports `server.mjs:clean`: removes `§\d+§ ?` markers and trims.
pub fn clean_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(idx) = rest.find('§') {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + '§'.len_utf8()..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 && after[digits..].starts_with('§') {
            let mut next = &after[digits + '§'.len_utf8()..];
            if let Some(stripped) = next.strip_prefix(' ') {
                next = stripped;
            }
            rest = next;
        } else {
            out.push('§');
            rest = after;
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// Ports `server.mjs:cap`: keeps head and tail when `text` exceeds `max` chars.
pub fn cap(text: &str, max: usize, where_log: &str) -> String {
    let char_count = text.chars().count();
    if char_count <= max {
        return text.to_string();
    }
    let half = max.saturating_sub(200) / 2;
    let head: String = text.chars().take(half).collect();
    let tail: String = text.chars().skip(char_count.saturating_sub(half)).collect();
    let cut = char_count.saturating_sub(2 * half);
    format!("{head}\n\n[… {cut} characters cut; full output in {where_log} …]\n\n{tail}")
}

/// Ports `server.mjs:toolLabel`.
pub fn tool_label(name: &str, command_or_path: Option<&str>) -> String {
    if let Some(what) = command_or_path.filter(|s| !s.trim().is_empty()) {
        let collapsed: String = what
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(80)
            .collect();
        format!("{name} \"{collapsed}\"")
    } else {
        name.to_string()
    }
}

/// Ports `server.mjs:statsLine`.
pub fn stats_line(tools: usize, total_ms: i64, peak_idle_ms: i64, last_tool: &str) -> String {
    let plural = if tools == 1 { "" } else { "s" };
    let lt = if last_tool.is_empty() {
        "(none)"
    } else {
        last_tool
    };
    format!(
        "{tools} tool call{plural} · total {} · peak idle {} · last tool {lt}",
        secs(total_ms),
        secs(peak_idle_ms)
    )
}

/// Ports `server.mjs:resumeNote`.
pub fn resume_note(
    claude_like: bool,
    session: &str,
    interrupted: Option<bool>,
    busy: Option<bool>,
) -> String {
    if session.is_empty() {
        return "resume: no session was created; start a new job".into();
    }
    if claude_like {
        return "resume: its process tree was killed; the session can be continued right away"
            .into();
    }
    match busy {
        Some(false) => format!(
            "resume: OpenCode reports the session idle{}; it can be continued right away",
            if interrupted == Some(true) {
                " (its run was interrupted)"
            } else {
                ""
            }
        ),
        Some(true) => "resume: the session is STILL BUSY in OpenCode after an interrupt request: a tool it started (a build) may still be running, and a continued job would wait behind it in silence. Before continuing, check `list` (\"Sessions still busy\") or call `cancel` on this job again".into(),
        None => format!(
            "resume: OpenCode could not be asked whether the session is still busy{}. If a continued job stays silent, the old run is still going: wait a minute, look at `list`, or call `cancel` on this job again",
            if interrupted == Some(true) {
                " (it accepted the interrupt)"
            } else {
                ""
            }
        ),
    }
}

/// Ports `server.mjs:idleVerdict`.
pub fn idle_verdict(
    quiet_ms: u64,
    idle_ms: u64,
    tool_idle_ms: u64,
    has_flight: bool,
) -> (u64, bool) {
    let limit_ms = if has_flight {
        idle_ms.max(tool_idle_ms)
    } else {
        idle_ms
    };
    (limit_ms, quiet_ms > limit_ms)
}

/// Ports `server.mjs:flightPhrase`.
pub fn flight_phrase(flight: &InFlight, now: u64) -> String {
    let t = secs(now as i64 - flight.since as i64);
    if flight.background == Some(true) {
        format!("{} had been running for {t}", flight.label)
    } else {
        format!("tool {} was in flight for {t}", flight.label)
    }
}

/// Ports `server.mjs:idleReason`.
pub fn idle_reason(limit_ms: u64, flight: Option<&InFlight>, now: u64) -> String {
    let base = format!("no output for {}", secs(limit_ms as i64));
    let Some(f) = flight else {
        return format!("{base}, no tool call in flight");
    };
    if f.unknown == Some(true) {
        return format!(
            "{base} inside an open step (OpenCode could not say which tool was running)"
        );
    }
    format!("{base} while {}", flight_phrase(f, now))
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    let _ = getrandom::fill(&mut buf);
    let mut out = String::with_capacity(bytes * 2);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn random_uuid() -> String {
    let mut b = [0u8; 16];
    let _ = getrandom::fill(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13],
        b[14], b[15]
    )
}

pub fn secs(ms: i64) -> String {
    let s = ((ms as f64) / 1000.0).round().max(0.0) as i64;
    format!("{s}s")
}

/// Formats epoch milliseconds as UTC ISO-8601 (`YYYY-MM-DDTHH:MM:SS.sssZ`), matching `Date.toISOString()`.
pub fn iso_utc(ms: u64) -> String {
    let total_secs = (ms / 1000) as i64;
    let millis = ms % 1000;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let sec = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// Formats epoch milliseconds as local `HH:MM:SS`, matching `new Date(ms).toTimeString().slice(0, 8)`.
#[cfg(windows)]
pub fn clock_local(ms: u64) -> String {
    use windows_sys::Win32::{
        Foundation::{FILETIME, SYSTEMTIME},
        System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
    };
    // 1970-01-01 in 100ns ticks since 1601-01-01
    const EPOCH_DIFF: u64 = 116_444_736_000_000_000;
    let ticks = EPOCH_DIFF.saturating_add(ms.saturating_mul(10_000));
    let ft = FILETIME {
        dwLowDateTime: (ticks & 0xffff_ffff) as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    // SAFETY: Valid pointers to stack-allocated structs.
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) != 0
        {
            return format!(
                "{:02}:{:02}:{:02}",
                local.wHour, local.wMinute, local.wSecond
            );
        }
    }
    clock_utc(ms)
}

#[cfg(not(windows))]
pub fn clock_local(ms: u64) -> String {
    clock_utc(ms)
}

fn clock_utc(ms: u64) -> String {
    let secs_of_day = ((ms / 1000) % 86_400) as u32;
    format!(
        "{:02}:{:02}:{:02}",
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60
    )
}

/// Ports `server.mjs:labelSlug`.
#[allow(dead_code)] // Used in Phase 1b job startup
pub fn label_slug(label: &str) -> String {
    let mut folded = String::with_capacity(label.len());
    for ch in label.chars() {
        // Strip Unicode combining diacritical marks (U+0300..=U+036F)
        if ('\u{0300}'..='\u{036f}').contains(&ch) {
            continue;
        }
        let base = strip_latin_diacritic(ch);
        for c in base.to_lowercase() {
            folded.push(c);
        }
    }
    let mut slug = String::new();
    let mut prev_dash = true;
    for ch in folded.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            slug.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    if slug.len() > 32 {
        slug.truncate(32);
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}

fn strip_latin_diacritic(c: char) -> char {
    match c {
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'Ā' | 'Ă' | 'Ą' => 'A',
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'Ç' | 'Ć' | 'Ĉ' | 'Ċ' | 'Č' => 'C',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
        'Ď' | 'Đ' => 'D',
        'ď' | 'đ' => 'd',
        'È' | 'É' | 'Ê' | 'Ë' | 'Ē' | 'Ĕ' | 'Ė' | 'Ę' | 'Ě' => 'E',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'Ĝ' | 'Ğ' | 'Ġ' | 'Ģ' => 'G',
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => 'g',
        'Ĥ' | 'Ħ' => 'H',
        'ĥ' | 'ħ' => 'h',
        'Ì' | 'Í' | 'Î' | 'Ï' | 'Ĩ' | 'Ī' | 'Ĭ' | 'Į' | 'İ' => 'I',
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' => 'i',
        'Ĵ' => 'J',
        'ĵ' => 'j',
        'Ķ' => 'K',
        'ķ' => 'k',
        'Ĺ' | 'Ļ' | 'Ľ' | 'Ŀ' | 'Ł' => 'L',
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => 'l',
        'Ñ' | 'Ń' | 'Ņ' | 'Ň' => 'N',
        'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ō' | 'Ŏ' | 'Ő' => 'O',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ō' | 'ŏ' | 'ő' => 'o',
        'Ŕ' | 'Ŗ' | 'Ř' => 'R',
        'ŕ' | 'ŗ' | 'ř' => 'r',
        'Ś' | 'Ŝ' | 'Ş' | 'Š' => 'S',
        'ś' | 'ŝ' | 'ş' | 'š' => 's',
        'Ţ' | 'Ť' | 'Ŧ' => 'T',
        'ţ' | 'ť' | 'ŧ' => 't',
        'Ù' | 'Ú' | 'Û' | 'Ü' | 'Ũ' | 'Ū' | 'Ŭ' | 'Ů' | 'Ű' | 'Ų' => 'U',
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'Ŵ' => 'W',
        'ŵ' => 'w',
        'Ý' | 'Ÿ' | 'Ŷ' => 'Y',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'Ź' | 'Ż' | 'Ž' => 'Z',
        'ź' | 'ż' | 'ž' => 'z',
        other => other,
    }
}

fn value_to_u64(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        Some(n)
    } else if let Some(f) = v.as_f64() {
        if f.is_finite() && f >= 0.0 {
            Some(f.round() as u64)
        } else {
            None
        }
    } else if let Some(i) = v.as_i64() {
        u64::try_from(i).ok()
    } else {
        None
    }
}

fn de_u64_tolerant<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Value::deserialize(deserializer)?;
    Ok(value_to_u64(&val).unwrap_or(0))
}

fn de_opt_u64_tolerant<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    Ok(val.as_ref().and_then(value_to_u64))
}

fn de_u32_tolerant<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Value::deserialize(deserializer)?;
    Ok(value_to_u64(&val)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0))
}

fn de_opt_u32_tolerant<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    Ok(val
        .as_ref()
        .and_then(value_to_u64)
        .and_then(|n| u32::try_from(n).ok()))
}

fn de_opt_usize_tolerant<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    Ok(val
        .as_ref()
        .and_then(value_to_u64)
        .and_then(|n| usize::try_from(n).ok()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InFlight {
    #[serde(default)]
    pub label: String,
    #[serde(default, deserialize_with = "de_u64_tolerant")]
    pub since: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_opt_usize_tolerant"
    )]
    pub count: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobMessage {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub delivered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withdrawn: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unconfirmed: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobState {
    #[serde(default)]
    pub id: String,
    #[serde(default, deserialize_with = "de_u32_tolerant")]
    pub owner: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    pub status: String,
    #[serde(default, deserialize_with = "de_u64_tolerant")]
    pub started: u64,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_opt_u64_tolerant"
    )]
    pub running: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_opt_u64_tolerant"
    )]
    pub finished: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_opt_u64_tolerant"
    )]
    pub last_event: Option<u64>,
    #[serde(default)]
    pub directory: String,
    #[serde(default)]
    pub session: String,
    #[serde(default, deserialize_with = "de_u64_tolerant")]
    pub timeout_ms: u64,
    #[serde(default, deserialize_with = "de_u64_tolerant")]
    pub idle_ms: u64,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_opt_u64_tolerant"
    )]
    pub tool_idle_ms: Option<u64>,
    #[serde(default)]
    pub last_tool: String,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub reply: String,
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub log: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    #[serde(default)]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_default: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_pool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_memory: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_opt_u32_tolerant"
    )]
    pub child_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_birth: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight: Option<InFlight>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub magic_context: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_relay: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<JobMessage>>,
    /// Preserves any extra fields written by Node or future versions.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl JobState {
    pub fn is_pending(&self) -> bool {
        self.status == "running" || self.status == "queued"
    }

    pub fn opencode_pending_count(&self) -> usize {
        if self.service_mode.is_none() {
            return 0;
        }
        self.messages
            .as_ref()
            .map(|list| {
                list.iter()
                    .filter(|m| !m.delivered && m.withdrawn != Some(true))
                    .count()
            })
            .unwrap_or(0)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SlotInfo {
    pub pid: u32,
    #[serde(default)]
    pub job: String,
}

pub fn slot_is_stale(owner_alive: bool, job_status: &str) -> bool {
    if !owner_alive {
        return true;
    }
    !job_status.is_empty() && job_status != "running" && job_status != "queued"
}

#[allow(dead_code)] // Used in Phase 1b job admission
pub fn format_mem(bytes: u64) -> String {
    let mb = (bytes as f64) / (1024.0 * 1024.0);
    if mb < 1024.0 {
        return format!("{} MB", mb.round() as u64);
    }
    let gb = mb / 1024.0;
    let s = format!("{gb:.1}");
    let trimmed = s.strip_suffix(".0").unwrap_or(&s);
    format!("{trimmed} GB")
}

#[allow(dead_code)] // Used in Phase 1b job admission
pub fn memory_wait(free_bytes: u64, min_free_mb: u64, active_jobs: usize) -> String {
    if min_free_mb == 0 || active_jobs == 0 {
        return String::new();
    }
    let need_bytes = min_free_mb.saturating_mul(1024 * 1024);
    if free_bytes >= need_bytes {
        return String::new();
    }
    format!(
        "waiting for free memory ({} free, needs {})",
        format_mem(free_bytes),
        format_mem(need_bytes)
    )
}

#[allow(dead_code)] // Used in Phase 1b job admission
#[cfg(windows)]
pub fn system_free_memory_bytes() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: status.dwLength is initialized to the struct size.
    if unsafe { GlobalMemoryStatusEx(&mut status) } != 0 {
        status.ullAvailPhys
    } else {
        u64::MAX
    }
}

#[cfg(not(windows))]
pub fn system_free_memory_bytes() -> u64 {
    if let Ok(text) = fs::read_to_string("/proc/meminfo") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemAvailable:") {
                if let Some(kb) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    return kb.saturating_mul(1024);
                }
            }
        }
    }
    u64::MAX
}

#[allow(dead_code)] // Used in Phase 1b job admission
pub fn free_memory_bytes(test_free_mb: Option<&str>) -> u64 {
    if let Some(raw) = test_free_mb.filter(|s| !s.is_empty()) {
        let val = if raw.trim().parse::<f64>().is_ok() {
            raw.trim().to_string()
        } else {
            match fs::read_to_string(raw) {
                Ok(s) => s.trim().to_string(),
                Err(_) => return system_free_memory_bytes(),
            }
        };
        if let Ok(mb) = val.parse::<f64>() {
            if mb.is_finite() && mb >= 0.0 {
                return (mb * 1024.0 * 1024.0) as u64;
            }
        }
    }
    system_free_memory_bytes()
}

pub fn message_progress(s: &JobState) -> String {
    let Some(msgs) = s.messages.as_ref().filter(|m| !m.is_empty()) else {
        return String::new();
    };
    let delivered = msgs.iter().filter(|m| m.delivered).count();
    let withdrawn = msgs.iter().filter(|m| m.withdrawn == Some(true)).count();
    let unconfirmed = msgs.iter().filter(|m| m.unconfirmed == Some(true)).count();
    let pending = msgs
        .len()
        .saturating_sub(delivered + withdrawn + unconfirmed);
    let mut out = format!("messages: {delivered} delivered, {pending} pending");
    if withdrawn > 0 {
        out.push_str(&format!(", {withdrawn} withdrawn"));
    }
    if unconfirmed > 0 {
        out.push_str(&format!(", {unconfirmed} unconfirmed"));
    }
    out
}

pub fn resume_line(reply: &str) -> &str {
    reply
        .lines()
        .find(|line| line.starts_with("resume: "))
        .unwrap_or("")
}

pub fn oc_session(s: &JobState) -> &str {
    if !s.session.is_empty()
        && !is_uuid(&s.session)
        && !s.model.starts_with(&format!("{CLAUDE_PROVIDER}/"))
    {
        &s.session
    } else {
        ""
    }
}

/// Attaches a Windows Job Object to a child process spawned directly by this bridge.
/// Returns `None` on non-Windows or if attachment is unavailable.
pub fn attach_child_job(child: &tokio::process::Child) -> Option<ChildJob> {
    #[cfg(windows)]
    {
        child.raw_handle().and_then(ChildJob::attach_raw_handle)
    }
    #[cfg(not(windows))]
    {
        let _ = child;
        None
    }
}

pub fn kill_job_tree(s: &JobState) -> bool {
    let Some(pid) = s.child_pid.filter(|&p| p > 0) else {
        return false;
    };
    let Some(birth) = s.child_birth.as_deref().filter(|b| !b.is_empty()) else {
        return false;
    };
    kill_verified_tree(pid, birth)
}

/// Distinguishes a readable job record from a missing file or an unreadable/unparseable record.
pub enum ReadStateOutcome {
    Found(Box<JobState>),
    Missing,
    Unreadable,
}

/// Shared state directory operations (interop with Node bridges).
pub struct StateStore {
    pub state_dir: PathBuf,
    pub slot_dir: PathBuf,
    pub instance_dir: PathBuf,
    pub pid: u32,
    pub instance: String,
    pub delivered: HashSet<String>,
    pub collected: HashSet<String>,
    pub looked: HashMap<String, u64>,
    pub held: HashMap<PathBuf, String>,
    peer_waiters: Option<(std::time::Instant, Vec<JobState>)>,
}

impl StateStore {
    pub fn new(state_dir: PathBuf) -> Self {
        #[cfg(unix)]
        crate::config::private_dir(&state_dir, true).expect("private worker state directory");
        let slot_dir = state_dir.join("slots");
        let instance_dir = state_dir.join("instances");
        let _ = fs::create_dir_all(&slot_dir);
        let store = Self {
            state_dir,
            slot_dir,
            instance_dir,
            pid: std::process::id(),
            instance: random_hex(8),
            delivered: HashSet::new(),
            collected: HashSet::new(),
            looked: HashMap::new(),
            held: HashMap::new(),
            peer_waiters: None,
        };
        store.beat_instance();
        store
    }

    pub fn instance_path(&self, pid: u32) -> PathBuf {
        self.instance_dir.join(pid.to_string())
    }

    pub fn beat_instance(&self) {
        #[cfg(unix)]
        if crate::config::private_dir(&self.state_dir, false).is_err() {
            return;
        }
        let _ = fs::create_dir_all(&self.instance_dir);
        let _ = fs::write(self.instance_path(self.pid), &self.instance);
    }

    pub fn cleanup_on_exit(&self) {
        let Ok(_guard) = self.slot_guard() else {
            return;
        };
        for (path, job_id) in &self.held {
            if self
                .slot_info(path)
                .is_some_and(|i| i.pid == self.pid && i.job == *job_id)
            {
                let _ = fs::remove_file(path);
            }
        }
        let _ = fs::remove_file(self.instance_path(self.pid));
    }

    pub fn state_path(&self, id: &str) -> PathBuf {
        self.state_dir.join(format!("{id}.json"))
    }

    pub fn log_path(&self, id: &str) -> PathBuf {
        self.state_dir.join(format!("{id}.jsonl"))
    }

    pub fn cancel_path(&self, id: &str) -> PathBuf {
        self.state_dir.join(format!("{id}.cancel"))
    }

    pub fn cancel_asked(&self, id: &str) -> bool {
        self.cancel_path(id).exists()
    }

    pub fn clear_cancel(&self, id: &str) {
        let _ = fs::remove_file(self.cancel_path(id));
    }

    pub fn next_job_start(&self, prefix: &str) -> u64 {
        let mut next = 1u64;
        let head = format!("{prefix}_");
        if let Ok(entries) = fs::read_dir(&self.state_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(f) = name.to_str() else {
                    continue;
                };
                if let Some(rest) = f.strip_prefix(&head) {
                    let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
                    if digits_len > 0
                        && matches!(rest.as_bytes().get(digits_len), Some(b'-' | b'.'))
                    {
                        if let Ok(n) = rest[..digits_len].parse::<u64>() {
                            next = next.max(n + 1);
                        }
                    }
                }
            }
        }
        next
    }

    pub fn message_path(&self, id: &str, request_id: &str) -> PathBuf {
        self.state_dir.join(format!("{id}.{request_id}.message"))
    }

    pub fn owner_alive(&self, s: &JobState, now: u64) -> bool {
        if s.owner == self.pid {
            return s
                .instance
                .as_deref()
                .is_none_or(|inst| inst.is_empty() || inst == self.instance);
        }
        instance_alive(
            &self.state_dir,
            s.owner,
            s.instance.as_deref(),
            SLOT_STALE_MS,
            now,
        )
    }

    pub fn owner_gone(&self, s: &JobState, now: u64) -> bool {
        if self.owner_alive(s, now) {
            return false;
        }
        if s.owner == self.pid || !alive(s.owner) {
            return true;
        }
        match fs::read_to_string(self.instance_path(s.owner)) {
            Ok(token) => {
                let expected = s.instance.as_deref().unwrap_or("");
                !token.is_empty() && token != expected
            }
            Err(e) => e.kind() == ErrorKind::NotFound,
        }
    }

    pub fn read_state_checked(&self, id: &str) -> ReadStateOutcome {
        if !is_valid_job_id(id) {
            return ReadStateOutcome::Missing;
        }
        let raw = match fs::read_to_string(self.state_path(id)) {
            Ok(s) => s,
            Err(e) if e.kind() == ErrorKind::NotFound => return ReadStateOutcome::Missing,
            Err(_) => return ReadStateOutcome::Unreadable,
        };
        let Ok(val) = parse_node_json::<Value>(&raw) else {
            return ReadStateOutcome::Unreadable;
        };
        if !val.is_object() || val.get("status").and_then(Value::as_str).is_none() {
            return ReadStateOutcome::Unreadable;
        }
        match serde_json::from_value::<JobState>(val) {
            Ok(s) => ReadStateOutcome::Found(Box::new(s)),
            Err(_) => ReadStateOutcome::Unreadable,
        }
    }

    pub fn read_state(&self, id: &str) -> Option<JobState> {
        match self.read_state_checked(id) {
            ReadStateOutcome::Found(s) => Some(*s),
            ReadStateOutcome::Missing | ReadStateOutcome::Unreadable => None,
        }
    }

    pub fn save_state(&self, state: &JobState) -> bool {
        #[cfg(unix)]
        if crate::config::private_dir(&self.state_dir, false).is_err() {
            return false;
        }
        let target = self.state_path(&state.id);
        let tmp = PathBuf::from(format!("{}.{}.tmp", target.display(), self.pid));
        let Ok(payload) = serde_json::to_vec(state) else {
            return false;
        };
        for attempt in 0..2 {
            if let Err(e) = fs::write(&tmp, &payload) {
                if e.kind() == ErrorKind::NotFound && attempt == 0 {
                    #[cfg(unix)]
                    let _ = crate::config::private_dir(&self.state_dir, false);
                    #[cfg(not(unix))]
                    let _ = fs::create_dir_all(&self.state_dir);
                    continue;
                }
                let _ = fs::remove_file(&tmp);
                return false;
            }
            match rename_with_retry(&tmp, &target) {
                Ok(()) => return true,
                Err(_) => {
                    let _ = fs::remove_file(&tmp);
                    return false;
                }
            }
        }
        false
    }

    #[allow(dead_code)]
    pub fn full_id(&self, id: &str) -> String {
        if !is_short_job_id(id) || self.state_path(id).exists() {
            return id.to_string();
        }
        let prefix = format!("{id}-");
        let mut found: HashSet<String> = HashSet::new();
        if let Ok(entries) = fs::read_dir(&self.state_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(s) = name.to_str() else {
                    continue;
                };
                if s.starts_with(&prefix) && s.ends_with(".json") {
                    let stem = &s[..s.len() - 5];
                    if is_valid_job_id(stem) {
                        found.insert(stem.to_string());
                    }
                }
            }
        }
        if found.len() == 1 {
            found.into_iter().next().unwrap_or_else(|| id.to_string())
        } else {
            id.to_string()
        }
    }

    pub fn ask_cancel(&self, id: &str) -> bool {
        fs::write(self.cancel_path(id), self.pid.to_string()).is_ok()
    }

    /// Reconciles a foreign job's state file (marking ownerGone pending jobs as "lost"
    /// and expiring lost records older than `LOST_KEEP_MS`).
    pub fn shared_state(&self, id: &str, now: u64) -> Option<JobState> {
        let s = self.read_state(id)?;
        if (!s.is_pending() && s.status != "lost") || !self.owner_gone(&s, now) {
            return Some(s);
        }
        let path = self.state_path(id);
        let mtime = match fs::metadata(&path) {
            Ok(m) => m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(now),
            Err(e) if e.kind() == ErrorKind::NotFound => return None,
            Err(_) => return Some(s),
        };
        // Re-read in case owner finished or another bridge already reconciled.
        let mut s = self.read_state(id)?;
        if (!s.is_pending() && s.status != "lost") || !self.owner_gone(&s, now) {
            return Some(s);
        }
        let pending = s.is_pending();
        let updated = if pending {
            mtime
        } else {
            s.finished.unwrap_or(mtime)
        };
        if pending {
            s.id = id.to_string();
            s.status = "lost".into();
            s.ok = false;
            s.finished = Some(updated);
            let files_str = if s.files.is_empty() {
                "(none reported)".to_string()
            } else {
                s.files.join(", ")
            };
            s.reply = [
                "status: lost (the bridge that ran it exited)".to_string(),
                format!(
                    "session: {}",
                    if s.session.is_empty() {
                        "(none)"
                    } else {
                        &s.session
                    }
                ),
                format!(
                    "last tool: {}",
                    if s.last_tool.is_empty() {
                        "(none)"
                    } else {
                        &s.last_tool
                    }
                ),
                format!("files edited: {files_str}"),
                format!("log: {}", s.log),
            ]
            .join("\n");
        }
        if now.saturating_sub(updated) >= LOST_KEEP_MS && s.opencode_pending_count() == 0 {
            let _ = fs::remove_file(&path);
            return None;
        }
        if pending {
            self.save_state(&s);
        }
        Some(s)
    }

    pub fn current(&self, id: &str) -> Option<JobState> {
        self.shared_state(id, now_ms())
    }

    pub fn shared_states(&self, now: u64) -> Vec<JobState> {
        let mut out = Vec::new();
        let Ok(entries) = fs::read_dir(&self.state_dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(f) = name.to_str() else {
                continue;
            };
            let Some(id) = f.strip_suffix(".json") else {
                continue;
            };
            if !is_valid_job_id(id) {
                continue;
            }
            if let Some(s) = self.shared_state(id, now) {
                out.push(s);
            }
        }
        out
    }

    pub fn pending_states(&self, shared: &[JobState]) -> Vec<JobState> {
        let mut list: Vec<JobState> = shared.iter().filter(|s| s.is_pending()).cloned().collect();
        // Directory iteration and the local job map have no submission order.
        // Job IDs end in a decimal sequence and an optional "-label".
        list.sort_by(|a, b| {
            fn key(job: &JobState) -> (u64, u32, Option<u64>, &str) {
                let sequence = job
                    .id
                    .split('-')
                    .next()
                    .and_then(|s| s.rsplit_once('_'))
                    .and_then(|(_, n)| n.parse().ok());
                (job.started, job.owner, sequence, &job.id)
            }
            key(a).cmp(&key(b))
        });
        list
    }

    pub fn sweep_lost(&self) {
        let _ = self.shared_states(now_ms());
    }

    pub fn prune_files(&self, keep_days: f64, now: u64) -> usize {
        if keep_days.is_nan() || keep_days <= 0.0 {
            return 0;
        }
        let mut n = 0;
        let seen = self.state_dir.join("clients.jsonl");
        if fs::metadata(&seen).is_ok_and(|m| m.len() > 256 * 1024) {
            let _ = fs::remove_file(&seen);
        }
        let max_age_ms = (keep_days * 24.0 * 60.0 * 60.0 * 1000.0) as u64;
        let Ok(entries) = fs::read_dir(&self.state_dir) else {
            return 0;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(f) = name.to_str() else {
                continue;
            };
            let id = f
                .strip_suffix(".json")
                .or_else(|| f.strip_suffix(".jsonl"))
                .or_else(|| f.strip_suffix(".cancel"));
            let Some(id) = id else {
                continue;
            };
            if !is_valid_job_id(id) {
                continue;
            }
            let p = self.state_dir.join(f);
            let mtime = mtime_ms(&p);
            if mtime > 0 && now.saturating_sub(mtime) > max_age_ms {
                match self.read_state_checked(id) {
                    ReadStateOutcome::Found(s) => {
                        if !self.owner_gone(&s, now)
                            || s.is_pending()
                            || s.status == "lost"
                            || s.opencode_pending_count() > 0
                        {
                            continue;
                        }
                    }
                    ReadStateOutcome::Unreadable => {
                        // Never treat a parse-failed or unreadable record as absent during cleanup.
                        continue;
                    }
                    ReadStateOutcome::Missing => {}
                }
                if fs::remove_file(&p).is_ok() {
                    n += 1;
                }
            }
        }
        n
    }

    /// Ports `server.mjs:pruneCodexTemps`.
    pub fn prune_codex_temps(&self, keep_days: f64, now: u64) {
        if keep_days.is_nan() || keep_days <= 0.0 {
            return;
        }
        let Ok(state_real) = fs::canonicalize(&self.state_dir) else {
            return;
        };
        let parent = state_real.join("codex-tmp");
        let codex_tmp = self.state_dir.join("codex-tmp");
        if fs::canonicalize(&codex_tmp).ok().as_ref() != Some(&parent) {
            return;
        }
        let Ok(entries) = fs::read_dir(&parent) else {
            return;
        };
        let max_age_ms = (keep_days * 24.0 * 60.0 * 60.0 * 1000.0) as u64;
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(s) = name.to_str() else {
                continue;
            };
            let Some((id, tail)) = s.rsplit_once('-') else {
                continue;
            };
            if tail.len() != 6 || !tail.bytes().all(|b| b.is_ascii_alphanumeric()) {
                continue;
            }
            if !is_valid_job_id(id) {
                continue;
            }
            let path = parent.join(s);
            let mtime = mtime_ms(&path);
            if mtime == 0 || now.saturating_sub(mtime) <= max_age_ms {
                continue;
            }
            match self.read_state_checked(id) {
                ReadStateOutcome::Found(st) => {
                    let child_alive = st
                        .child_pid
                        .zip(st.child_birth.as_deref())
                        .is_some_and(|(p, b)| check_match(p, b) != ProcessMatch::Dead);
                    if st.is_pending() || child_alive {
                        continue;
                    }
                }
                ReadStateOutcome::Unreadable => {
                    continue;
                }
                ReadStateOutcome::Missing => {}
            }
            if fs::canonicalize(&path)
                .ok()
                .and_then(|p| p.parent().map(Path::to_path_buf))
                .as_ref()
                == Some(&parent)
            {
                let _ = fs::remove_dir_all(&path);
            }
        }
    }

    pub fn prune_message_requests(&self, now: u64) {
        let Ok(entries) = fs::read_dir(&self.state_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(f) = name.to_str() else {
                continue;
            };
            let Some(rest) = f.strip_suffix(".message") else {
                continue;
            };
            let Some((id, req)) = rest.rsplit_once('.') else {
                continue;
            };
            if !is_valid_job_id(id) || !is_uuid(req) {
                continue;
            }
            let p = self.state_dir.join(f);
            let mtime = mtime_ms(&p);
            if mtime > 0 && now.saturating_sub(mtime) > MESSAGE_RELAY_MS * 2 {
                let _ = fs::remove_file(&p);
            }
        }
    }

    pub fn previous_session(&self, session: &str) -> Option<JobState> {
        let mut best: Option<JobState> = None;
        let Ok(entries) = fs::read_dir(&self.state_dir) else {
            return None;
        };
        let needle = serde_json::to_string(session).ok()?;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(f) = name.to_str() else {
                continue;
            };
            let Some(id) = f.strip_suffix(".json") else {
                continue;
            };
            if !is_valid_job_id(id) {
                continue;
            }
            let Ok(raw) = fs::read_to_string(self.state_dir.join(f)) else {
                continue;
            };
            if !raw.contains(&needle) {
                continue;
            }
            let Ok(s) = parse_node_json::<JobState>(&raw) else {
                continue;
            };
            if s.session == session
                && s.status != "queued"
                && (s.running.is_some() || s.service_mode.is_some() || s.magic_context.is_some())
                && best.as_ref().is_none_or(|b| s.started > b.started)
            {
                best = Some(s);
            }
        }
        best
    }

    pub fn session_runner(&self, session: &str) -> Option<WorkerRuns> {
        let prev = self.previous_session(session)?;
        if prev.model.is_empty() {
            None
        } else {
            Some(runner_from_model(&prev.model))
        }
    }

    // ---- Slot files ----

    // Lock a stable file outside slots/ so replacement of a slot cannot invalidate
    // the lock. All creators, reclaimers and releasers use this same critical section.
    fn slot_guard(&self) -> std::io::Result<fs::File> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.state_dir.join("slot-mutations.lock"))?;
        file.lock()?;
        Ok(file)
    }

    pub fn earlier_waiter(
        &mut self,
        id: &str,
        local: Option<&str>,
        own: &HashMap<String, JobState>,
    ) -> Option<String> {
        // Share the disk scan between jobs in one scheduling tick. Always use
        // current in-memory records for this process, including cancellations.
        if self
            .peer_waiters
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(1))
        {
            let peers = self
                .shared_states(now_ms())
                .into_iter()
                .filter(|s| s.status == "queued" && !own.contains_key(&s.id))
                .collect();
            self.peer_waiters = Some((std::time::Instant::now(), peers));
        }
        let mut queued = self.peer_waiters.as_ref()?.1.clone();
        queued.extend(own.values().filter(|s| s.status == "queued").cloned());
        let waiting = self.pending_states(&queued);
        let pos = waiting.iter().position(|s| s.id == id)?;
        // The runner can still be preparing the CLI after it acquires its slot.
        // Such a job has already been admitted; leave other slots usable.
        let admitted: std::collections::HashSet<_> = fs::read_dir(&self.slot_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("all."))
            .filter_map(|e| self.slot_info(&e.path()).map(|i| i.job))
            .collect();
        waiting[..pos].iter().find_map(|s| {
            if s.status != "queued" || admitted.contains(&s.id) {
                return None;
            }
            let pool = s.wait_pool.as_deref().unwrap_or("all");
            (pool == "all" || Some(pool) == local).then(|| pool.to_owned())
        })
    }

    pub fn slot_info(&self, path: &Path) -> Option<SlotInfo> {
        let raw = fs::read_to_string(path).ok()?;
        parse_node_json(&raw).ok()
    }

    pub fn beat_held_slots(&self) {
        let now = SystemTime::now();
        for path in self.held.keys() {
            if let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
                let _ = file.set_modified(now);
            }
        }
    }

    /// Attempts to claim one exclusive slot file `<slot_dir>/<pool>.<i>`.
    /// Ports `server.mjs:tryTake`.
    pub fn try_take(
        &mut self,
        pool: &str,
        size: usize,
        job_id: &str,
        own_states: &HashMap<String, JobState>,
    ) -> std::io::Result<Option<PathBuf>> {
        use std::io::Write;
        let _guard = self.slot_guard()?;
        let payload = serde_json::json!({ "pid": self.pid, "job": job_id }).to_string();
        let now = now_ms();
        for i in 0..size {
            let path = self.slot_dir.join(format!("{pool}.{i}"));
            for _attempt in 0..2 {
                match fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                {
                    Ok(mut file) => {
                        if let Err(e) = file.write_all(payload.as_bytes()) {
                            drop(file);
                            let _ = fs::remove_file(&path);
                            return Err(e);
                        }
                        drop(file);
                        self.held.insert(path.clone(), job_id.to_string());
                        return Ok(Some(path));
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        fs::create_dir_all(&self.slot_dir)?;
                        continue;
                    }
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                        let Ok(stale_raw) = fs::read(&path) else {
                            break;
                        };
                        if !self.slot_stale_with(&path, now, own_states) {
                            break;
                        }
                        // Re-verify right before deletion that the slot still holds the exact
                        // stale payload we inspected, so we do not delete a peer's fresh slot.
                        if fs::read(&path).ok().as_deref() != Some(stale_raw.as_slice()) {
                            break;
                        }
                        if fs::remove_file(&path).is_err() {
                            break;
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(None)
    }

    pub fn holds_slot_for(&self, job_id: &str) -> bool {
        self.held.values().any(|j| j == job_id)
    }

    /// Releases a single-use slot owned by `(self.pid, job_id)`.
    /// Never removes a slot that was already released or re-acquired by another job.
    pub fn release_slot(&mut self, path: &Path, job_id: &str) -> bool {
        let Ok(_guard) = self.slot_guard() else {
            return false;
        };
        if self.held.get(path).map(String::as_str) != Some(job_id) {
            return false;
        }
        self.held.remove(path);
        if self
            .slot_info(path)
            .is_some_and(|i| i.pid == self.pid && i.job == job_id)
        {
            let _ = fs::remove_file(path);
        }
        true
    }

    pub fn release_job_slots(&mut self, job_id: &str) {
        let paths: Vec<PathBuf> = self
            .held
            .iter()
            .filter(|(_, j)| j.as_str() == job_id)
            .map(|(p, _)| p.clone())
            .collect();
        for p in paths {
            self.release_slot(&p, job_id);
        }
    }

    pub fn in_use(&self, pool: &str, own_states: &HashMap<String, JobState>) -> usize {
        let prefix = format!("{pool}.");
        let now = now_ms();
        let Ok(entries) = fs::read_dir(&self.slot_dir) else {
            return 0;
        };
        entries
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|f| f.starts_with(&prefix))
                    && !self.slot_stale_with(&entry.path(), now, own_states)
            })
            .count()
    }

    pub fn slot_stale_with(
        &self,
        path: &Path,
        now: u64,
        own_states: &HashMap<String, JobState>,
    ) -> bool {
        let Some(info) = self.slot_info(path) else {
            return false;
        };
        if self.held.contains_key(path) {
            return false;
        }
        let state = if info.job.is_empty() {
            None
        } else if let Some(s) = own_states.get(&info.job) {
            Some(s.clone())
        } else {
            match self.read_state_checked(&info.job) {
                ReadStateOutcome::Found(s) => Some(*s),
                // Treat an unreadable job record conservatively (never as finished).
                ReadStateOutcome::Unreadable | ReadStateOutcome::Missing => None,
            }
        };
        let owner_still_there = match &state {
            Some(s) => !self.owner_gone(s, now),
            None => alive(info.pid),
        };
        let status = state.as_ref().map(|s| s.status.as_str()).unwrap_or("");
        slot_is_stale(owner_still_there, status)
    }

    pub fn slot_stale(&self, path: &Path, now: u64) -> bool {
        self.slot_stale_with(path, now, &HashMap::new())
    }

    pub fn free_slots(&self, job_id: &str) -> usize {
        let Ok(_guard) = self.slot_guard() else {
            return 0;
        };
        let mut n = 0;
        let now = now_ms();
        let Ok(entries) = fs::read_dir(&self.slot_dir) else {
            return 0;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(stale_raw) = fs::read(&p) else {
                continue;
            };
            if self.slot_info(&p).is_some_and(|i| i.job == job_id)
                && !self.held.contains_key(&p)
                && self.slot_stale(&p, now)
                && fs::read(&p).ok().as_deref() == Some(stale_raw.as_slice())
                && fs::remove_file(&p).is_ok()
            {
                n += 1;
            }
        }
        n
    }

    pub fn holders(&self, pool: &str, now: u64) -> Vec<String> {
        let prefix = format!("{pool}.");
        let Ok(entries) = fs::read_dir(&self.slot_dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(f) = name.to_str() else {
                continue;
            };
            if !f.starts_with(&prefix) {
                continue;
            }
            let p = entry.path();
            let Some(info) = self.slot_info(&p) else {
                continue;
            };
            if self.slot_stale(&p, now) {
                continue;
            }
            let st = if info.job.is_empty() {
                None
            } else {
                self.read_state(&info.job)
            };
            let age = st
                .as_ref()
                .filter(|s| s.started > 0)
                .map(|s| {
                    format!(
                        " {}s",
                        (now.saturating_sub(s.started) as f64 / 1000.0).round() as u64
                    )
                })
                .unwrap_or_default();
            let job_label = if info.job.is_empty() {
                "unknown job"
            } else {
                &info.job
            };
            let status_label = st.as_ref().map(|s| s.status.as_str()).unwrap_or("no state");
            out.push(format!("{job_label} ({status_label}{age})"));
        }
        out
    }

    pub fn wait_reason(&self, cfg: &Config, pool: &str, now: u64) -> String {
        let who = self.holders(pool, now);
        if who.is_empty() {
            return format!("waiting for a place on {}", pool_name(cfg, pool));
        }
        let where_str = if pool == "all" {
            "jobs already running on this machine"
        } else {
            "job(s) already on this local model"
        };
        format!(
            "waiting: {} {where_str}: {}. `cancel` on one of these ids frees its place",
            who.len(),
            who.join(", ")
        )
    }

    pub fn pool_lines(&self, cfg: &Config, now: u64) -> Vec<String> {
        let mut order: Vec<String> = vec!["all".into()];
        let mut pools: HashMap<String, (Vec<String>, usize)> = HashMap::new();
        pools.insert("all".into(), (Vec::new(), 0));
        if let Ok(entries) = fs::read_dir(&self.slot_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(f) = name.to_str() else {
                    continue;
                };
                let p = entry.path();
                let Some(info) = self.slot_info(&p) else {
                    continue;
                };
                let pool = match f.rsplit_once('.') {
                    Some((head, tail))
                        if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) =>
                    {
                        head.to_string()
                    }
                    _ => f.to_string(),
                };
                if !pools.contains_key(&pool) {
                    order.push(pool.clone());
                    pools.insert(pool.clone(), (Vec::new(), 0));
                }
                let entry_slot = pools.get_mut(&pool).expect("inserted");
                if self.slot_stale(&p, now) {
                    entry_slot.1 += 1;
                } else {
                    entry_slot.0.push(if info.job.is_empty() {
                        "unknown job".into()
                    } else {
                        info.job
                    });
                }
            }
        }
        order
            .into_iter()
            .map(|pool| {
                let (live, stale) = &pools[&pool];
                let held_by = if live.is_empty() {
                    String::new()
                } else {
                    format!(" by {}", live.join(", "))
                };
                let stale_note = if *stale > 0 {
                    format!(" (+{stale} stale, freed on the next take)")
                } else {
                    String::new()
                };
                format!(
                    "{}: {}/{} places held{held_by}{stale_note}",
                    pool_name(cfg, &pool),
                    live.len(),
                    pool_size(cfg, &pool)
                )
            })
            .collect()
    }

    pub fn progress(&self, cfg: &Config, s: &JobState, now: u64) -> String {
        let since = if s.status == "queued" {
            let detail = if let Some(wm) = s.wait_memory.as_deref().filter(|v| !v.is_empty()) {
                format!(" ({wm})")
            } else if let Some(wp) = s.wait_pool.as_deref().filter(|v| !v.is_empty()) {
                format!(" ({})", self.wait_reason(cfg, wp, now))
            } else {
                String::new()
            };
            format!("queued{detail}")
        } else {
            let base = s.running.unwrap_or(s.started);
            format!(
                "running {}s",
                ((now as i64 - base as i64) as f64 / 1000.0).round() as i64
            )
        };
        let quiet = s
            .last_event
            .filter(|&t| t > 0)
            .map(|t| {
                format!(
                    ", last output {}s ago",
                    ((now as i64 - t as i64) as f64 / 1000.0).round() as i64
                )
            })
            .unwrap_or_default();
        let tool = if s.last_tool.is_empty() {
            String::new()
        } else {
            format!(", last tool {}", s.last_tool)
        };
        let flight = s
            .in_flight
            .as_ref()
            .map(|f| {
                format!(
                    ", in flight: {} for {}",
                    f.label,
                    secs(now as i64 - f.since as i64)
                )
            })
            .unwrap_or_default();
        let files = if s.files.is_empty() {
            String::new()
        } else {
            format!(", {} file(s) edited", s.files.len())
        };
        let retry = s
            .retry
            .as_deref()
            .filter(|r| !r.is_empty())
            .map(|r| format!(", provider retrying ({r})"))
            .unwrap_or_default();
        let mut notes = String::new();
        for text in [&s.note, &s.profile_note] {
            if let Some(t) = text.as_deref().filter(|v| !v.is_empty()) {
                notes.push_str(&format!(", NOTE: {t}"));
            }
        }
        let msgs = message_progress(s);
        let msgs_part = if msgs.is_empty() {
            String::new()
        } else {
            format!(", {msgs}")
        };
        let tool_idle = s.tool_idle_ms.unwrap_or(s.idle_ms);
        format!(
            "{} still {since}{quiet}{tool}{flight}{files}{retry}{notes}{msgs_part} (limit {}s, idle {}s, {}s with a tool in flight)",
            s.id,
            js_num(s.timeout_ms as f64 / 1000.0),
            js_num(s.idle_ms as f64 / 1000.0),
            js_num(tool_idle as f64 / 1000.0)
        )
    }

    pub fn progress_short(&self, s: &JobState, now: u64) -> String {
        let head = if s.status == "queued" {
            let wm = s
                .wait_memory
                .as_deref()
                .filter(|v| !v.is_empty())
                .map(|v| format!(", {v}"))
                .unwrap_or_default();
            format!("queued{wm}")
        } else {
            format!(
                "running {}",
                secs(now as i64 - s.running.unwrap_or(s.started) as i64)
            )
        };
        let msgs = message_progress(s);
        let msgs_part = if msgs.is_empty() {
            String::new()
        } else {
            format!(", {msgs}")
        };
        let work = if let Some(ref f) = s.in_flight {
            format!(", {}", f.label)
        } else if !s.last_tool.is_empty() {
            format!(", last tool {}", s.last_tool)
        } else {
            String::new()
        };
        let files = if s.files.is_empty() {
            String::new()
        } else {
            format!(", {} file(s) edited", s.files.len())
        };
        let pnote = s
            .profile_note
            .as_deref()
            .filter(|v| !v.is_empty())
            .map(|v| format!(", {v}"))
            .unwrap_or_default();
        format!("{} {head}{msgs_part}{work}{files}{pnote}", s.id)
    }

    pub fn progress_one(&self, cfg: &Config, s: &JobState, now: u64) -> String {
        format!("{}. {NO_NOTICE}", self.progress(cfg, s, now))
    }

    /// Writes a message relay request file atomically for a foreign job.
    pub fn write_message_relay(
        &self,
        s: &JobState,
        request_id: &str,
        text: &str,
        deadline: u64,
    ) -> bool {
        let file = self.message_path(&s.id, request_id);
        let tmp = PathBuf::from(format!("{}.{}.tmp", file.display(), random_uuid()));
        let payload = serde_json::json!({
            "instance": s.instance.as_deref().unwrap_or(""),
            "deadline": deadline,
            "text": text,
        })
        .to_string()
            + "\n";
        if fs::write(&tmp, payload).is_err() {
            let _ = fs::remove_file(&tmp);
            return false;
        }
        if rename_with_retry(&tmp, &file).is_err() {
            let _ = fs::remove_file(&tmp);
            return false;
        }
        true
    }

    pub fn read_message_reply(&self, id: &str, request_id: &str) -> Option<(String, bool)> {
        let raw = fs::read_to_string(self.message_path(id, request_id)).ok()?;
        let val: Value = parse_node_json(&raw).ok()?;
        let arr = val.get("reply")?.as_array()?;
        let text = arr.first()?.as_str()?.to_string();
        let is_err = arr.get(1).and_then(Value::as_bool).unwrap_or(false);
        Some((text, is_err))
    }

    pub fn read_message_request(&self, path: &Path) -> Option<(String, u64, String)> {
        let raw = fs::read_to_string(path).ok()?;
        let val: Value = parse_node_json(&raw).ok()?;
        let instance = val.get("instance")?.as_str()?.to_string();
        let deadline = val.get("deadline").and_then(value_to_u64)?;
        let text = val.get("text")?.as_str()?.to_string();
        Some((instance, deadline, text))
    }

    pub fn write_message_reply(&self, path: &Path, text: &str, is_err: bool) -> bool {
        if !path.exists() {
            return false;
        }
        let tmp = PathBuf::from(format!("{}.{}.tmp", path.display(), random_uuid()));
        let reply_arr = if is_err {
            serde_json::json!({ "reply": [text, true] })
        } else {
            serde_json::json!({ "reply": [text] })
        };
        let payload = format!("{reply_arr}\n");
        if fs::write(&tmp, payload).is_err() {
            let _ = fs::remove_file(&tmp);
            return false;
        }
        if rename_with_retry(&tmp, path).is_err() {
            let _ = fs::remove_file(&tmp);
            return false;
        }
        true
    }
}

pub fn instance_alive(
    state_dir: &Path,
    owner: u32,
    instance: Option<&str>,
    stale_ms: u64,
    now: u64,
) -> bool {
    if !alive(owner) {
        return false;
    }
    let Some(expected) = instance.filter(|s| !s.is_empty()) else {
        return true;
    };
    let p = state_dir.join("instances").join(owner.to_string());
    let Ok(token) = fs::read_to_string(&p) else {
        return false;
    };
    if token != expected {
        return false;
    }
    let mtime = mtime_ms(&p);
    mtime > 0 && now.saturating_sub(mtime) <= stale_ms
}

pub fn pool_name(cfg: &Config, pool: &str) -> String {
    if pool == "all" {
        return "the machine".into();
    }
    let found = cfg
        .all_models()
        .into_iter()
        .find(|m| m.local && local_pool(&m.model_ref) == pool)
        .map(|m| m.model_ref);
    format!("local model {}", found.as_deref().unwrap_or(pool))
}

pub fn pool_size(cfg: &Config, pool: &str) -> usize {
    if pool == "all" {
        cfg.max_concurrent
    } else {
        cfg.local_concurrent
    }
}

/// Ports `server.mjs:listLine` exactly.
pub fn list_line(cfg: &Config, s: &JobState, queued: &[&JobState], now: u64) -> String {
    let base_model = if s.model.is_empty() {
        "model?"
    } else {
        &s.model
    };
    let model = match s.effort.as_deref().filter(|e| !e.is_empty()) {
        Some(eff) if s.effort_default == Some(true) => format!("{base_model} {eff} (default)"),
        Some(eff) => format!("{base_model} {eff}"),
        None => base_model.to_string(),
    };
    if s.status == "lost" {
        return format!("{} lost · {model} · owner pid {}", s.id, s.owner);
    }
    let owner = format!("owner pid {} alive", s.owner);
    let head = format!(
        "{} {} · {model} · {owner} · started {}",
        s.id,
        s.status,
        clock_local(s.started)
    );
    if s.status == "queued" {
        let q_secs = secs(now as i64 - s.started as i64);
        if let Some(pn) = s.profile_note.as_deref().filter(|v| !v.is_empty()) {
            return format!("{head} · queued {q_secs} · {pn}");
        }
        if let Some(wm) = s.wait_memory.as_deref().filter(|v| !v.is_empty()) {
            return format!("{head} · queued {q_secs} · {wm}");
        }
        let Some(wp) = s.wait_pool.as_deref().filter(|v| !v.is_empty()) else {
            return format!("{head} · queued {q_secs}, about to start");
        };
        let peers: Vec<&&JobState> = queued
            .iter()
            .filter(|q| q.wait_pool.as_deref() == Some(wp))
            .collect();
        let rank = peers
            .iter()
            .position(|q| q.id == s.id)
            .map(|i| i as i64 + 1)
            .unwrap_or(0);
        return format!(
            "{head} · queued {q_secs}, place {rank}/{} waiting for {}",
            peers.len(),
            pool_name(cfg, wp)
        );
    }
    let run_secs = secs(now as i64 - s.running.unwrap_or(s.started) as i64);
    let last_tool = if s.last_tool.is_empty() {
        "(none)"
    } else {
        &s.last_tool
    };
    let last_out = secs(now as i64 - s.last_event.unwrap_or(s.started) as i64);
    let flight = s
        .in_flight
        .as_ref()
        .map(|f| {
            format!(
                " · in flight: {} for {}",
                f.label,
                secs(now as i64 - f.since as i64)
            )
        })
        .unwrap_or_default();
    let session = if s.session.is_empty() {
        String::new()
    } else {
        format!(" · session {}", s.session)
    };
    let pnote = s
        .profile_note
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(|v| format!(" · {v}"))
        .unwrap_or_default();
    let msgs = message_progress(s);
    let msgs_part = if msgs.is_empty() {
        String::new()
    } else {
        format!(" · {msgs}")
    };
    format!(
        "{head} · running {run_secs} · last tool {last_tool} · last output {last_out} ago{flight}{session}{pnote}{msgs_part}"
    )
}

fn rename_with_retry(src: &Path, dst: &Path) -> std::io::Result<()> {
    for n in 0..80u64 {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::PermissionDenied | ErrorKind::WouldBlock
                ) || e.raw_os_error() == Some(32)
                    || e.raw_os_error() == Some(5) =>
            {
                thread::sleep(Duration::from_millis((2 + n).min(25)));
            }
            Err(e) => return Err(e),
        }
    }
    fs::rename(src, dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_deadline_depends_on_in_flight_work() {
        for (quiet, active, expected) in [
            (1199, false, (1200, false)),
            (1200, false, (1200, false)),
            (1201, false, (1200, true)),
            (1201, true, (2700, false)),
            (2701, true, (2700, true)),
        ] {
            assert_eq!(idle_verdict(quiet, 1200, 2700, active), expected);
        }
        assert_eq!(idle_verdict(2800, 3000, 2700, true), (3000, false));
    }

    #[test]
    fn timeout_describes_the_running_tool_or_background_work() {
        assert_eq!(tool_label("task", None), "task");
        assert_eq!(
            tool_label("read", Some(&"x".repeat(120))),
            format!("read \"{}\"", "x".repeat(80))
        );
        let mut tool: InFlight = serde_json::from_value(serde_json::json!({
            "label": tool_label("shell", Some("  cargo\n build  ")), "since": 1000
        }))
        .unwrap();
        assert_eq!(
            idle_reason(1_200_000, None, 0),
            "no output for 1200s, no tool call in flight"
        );
        assert_eq!(
            idle_reason(2_700_000, Some(&tool), 2_711_000),
            "no output for 2700s while tool shell \"cargo build\" was in flight for 2710s"
        );
        tool.background = Some(true);
        assert!(
            idle_reason(2_700_000, Some(&tool), 2_711_000).ends_with("had been running for 2710s")
        );
        tool.unknown = Some(true);
        assert!(idle_reason(2_700_000, Some(&tool), 2_711_000).contains("open step"));
    }

    #[test]
    fn resume_guidance_distinguishes_busy_idle_and_unknown_sessions() {
        assert!(resume_note(false, "", None, None).contains("no session was created"));
        assert!(resume_note(true, "s", None, None).contains("process tree was killed"));
        assert!(resume_note(false, "s", Some(true), Some(false))
            .contains("idle (its run was interrupted)"));
        assert!(resume_note(false, "s", None, None).contains("wait a minute"));
        let busy = resume_note(false, "s", Some(false), Some(true));
        for text in ["STILL BUSY", "list", "cancel"] {
            assert!(busy.contains(text));
        }
    }

    #[test]
    fn owner_identity_requires_a_matching_fresh_heartbeat() {
        let dir = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let token = dir.path().join("instances").join(pid.to_string());
        assert!(instance_alive(dir.path(), pid, None, 30_000, now_ms()));
        assert!(!instance_alive(
            dir.path(),
            pid,
            Some("abc"),
            30_000,
            now_ms()
        ));
        fs::create_dir(token.parent().unwrap()).unwrap();
        fs::write(&token, "abc").unwrap();
        let now = mtime_ms(&token);
        assert!(instance_alive(dir.path(), pid, Some("abc"), 30_000, now));
        assert!(!instance_alive(dir.path(), pid, Some("xyz"), 30_000, now));
        assert!(!instance_alive(
            dir.path(),
            pid,
            Some("abc"),
            30_000,
            now + 30_001
        ));
    }

    fn sample_job(id: &str, status: &str) -> JobState {
        JobState {
            id: id.into(),
            owner: 1234,
            instance: Some("0123456789abcdef".into()),
            status: status.into(),
            started: 1_700_000_000_000,
            running: Some(1_700_000_005_000),
            finished: None,
            last_event: Some(1_700_000_010_000),
            directory: ".".into(),
            session: String::new(),
            timeout_ms: 3_600_000,
            idle_ms: 1_200_000,
            tool_idle_ms: Some(2_700_000),
            last_tool: String::new(),
            files: Vec::new(),
            reply: String::new(),
            ok: false,
            log: "job.jsonl".into(),
            label: None,
            worker: None,
            model: "antigravity/gemini-4-hydrogen".into(),
            effort: None,
            effort_default: None,
            wait_pool: None,
            wait_memory: None,
            child_pid: None,
            child_birth: None,
            in_flight: None,
            retry: None,
            note: None,
            profile_note: None,
            service_mode: None,
            magic_context: None,
            message_relay: None,
            messages: None,
            extra: Map::new(),
        }
    }

    #[test]
    fn pending_states_break_same_millisecond_ties_by_numeric_job_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path().to_owned());
        let mut earlier = sample_job("job_ab_20", "running");
        earlier.started -= 1;
        let mut jobs = vec![
            sample_job("job_ab_10-a-label", "queued"),
            sample_job("job_ab_3", "queued"),
            earlier,
            sample_job("job_ab_2", "queued"),
        ];
        for _ in 0..jobs.len() {
            let pending = store.pending_states(&jobs);
            let ids: Vec<_> = pending.iter().map(|s| s.id.as_str()).collect();
            assert_eq!(
                ids,
                ["job_ab_20", "job_ab_2", "job_ab_3", "job_ab_10-a-label"]
            );
            jobs.rotate_left(1);
        }
    }

    #[test]
    fn label_slug_matches_node_tests() {
        assert_eq!(label_slug("Card fixes"), "card-fixes");
        assert_eq!(label_slug("  --Öğe düzeltme: #2!  "), "oge-duzeltme-2");
        assert_eq!(label_slug(&format!("{} y", "x".repeat(40))), "x".repeat(32));
        assert_eq!(
            label_slug(&format!("{} b c", "a".repeat(31))),
            "a".repeat(31)
        );
        for none in ["", "   ", "!!!"] {
            assert_eq!(label_slug(none), "");
        }
    }

    #[test]
    fn inaccessible_slot_lock_is_not_a_full_pool() {
        let root = tempfile::tempdir().unwrap();
        let mut store = StateStore::new(root.path().into());
        fs::create_dir(root.path().join("slot-mutations.lock")).unwrap();
        assert!(store
            .try_take("all", 1, "job_lock_1", &HashMap::new())
            .is_err());
    }

    #[test]
    fn earlier_shared_waiter_has_priority_until_admitted() {
        let root = tempfile::tempdir().unwrap();
        let mut store = StateStore::new(root.path().into());
        for id in ["job_fifo_10", "job_fifo_9"] {
            let mut job = sample_job(id, "queued");
            job.owner = store.pid;
            job.instance = Some(store.instance.clone());
            assert!(store.save_state(&job));
        }
        assert_eq!(
            store
                .earlier_waiter("job_fifo_10", None, &HashMap::new())
                .as_deref(),
            Some("all")
        );
        assert_eq!(
            store.earlier_waiter("job_fifo_9", None, &HashMap::new()),
            None
        );
        store
            .try_take("all", 2, "job_fifo_9", &HashMap::new())
            .unwrap()
            .unwrap();
        assert_eq!(
            store.earlier_waiter("job_fifo_10", None, &HashMap::new()),
            None
        );
    }

    #[test]
    fn live_slots_survive_clock_jumps() {
        assert!(!slot_is_stale(true, "running"));
        assert!(!slot_is_stale(true, "queued"));
        assert!(!slot_is_stale(true, ""));
        assert!(slot_is_stale(false, "running"));
        let root = tempfile::tempdir().unwrap();
        let mut store = StateStore::new(root.path().into());
        let jobs = HashMap::new();
        let path = store.try_take("all", 1, "job_a_1", &jobs).unwrap().unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
        assert!(store
            .try_take("all", 1, "job_a_2", &jobs)
            .unwrap()
            .is_none());
        assert!(store.release_slot(&path, "job_a_1"));
        assert!(store
            .try_take("all", 1, "job_a_2", &jobs)
            .unwrap()
            .is_some());
        for status in ["done", "failed", "timeout", "cancelled", "lost"] {
            assert!(slot_is_stale(true, status));
        }
    }

    #[test]
    fn list_line_formats_running_queued_wait_memory_and_lost() {
        let cfg = Config::from_env();
        let now = 1_700_000_020_000;

        let mut running = sample_job("job_a_1", "running");
        running.effort = Some("medium".into());
        let line = list_line(&cfg, &running, &[], now);
        assert!(
            line.starts_with("job_a_1 running · antigravity/gemini-4-hydrogen medium · owner pid 1234 alive · started "),
            "got: {line}"
        );
        assert!(line.contains(" · running 15s · last tool (none) · last output 10s ago"));

        let mut q1 = sample_job("job_a_2", "queued");
        q1.wait_pool = Some("all".into());
        let mut q2 = sample_job("job_a_3", "queued");
        q2.wait_pool = Some("all".into());
        let qline = list_line(&cfg, &q2, &[&q1, &q2], now);
        assert!(
            qline.ends_with(" · queued 20s, place 2/2 waiting for the machine"),
            "got: {qline}"
        );

        let mut qmem = sample_job("job_a_4", "queued");
        qmem.wait_memory = Some("waiting for free memory (512 MB free, needs 2 GB)".into());
        let mline = list_line(&cfg, &qmem, &[&qmem], now);
        assert!(
            mline.ends_with(" · queued 20s · waiting for free memory (512 MB free, needs 2 GB)"),
            "got: {mline}"
        );

        let mut lost = sample_job("job_a_5", "lost");
        lost.effort = Some("high".into());
        assert_eq!(
            list_line(&cfg, &lost, &[], now),
            "job_a_5 lost · antigravity/gemini-4-hydrogen high · owner pid 1234"
        );

        let mut def_running = sample_job("job_a_6", "running");
        def_running.model = "antigravity/gemini-4-neon".into();
        def_running.effort = Some("high".into());
        def_running.effort_default = Some(true);
        let dline = list_line(&cfg, &def_running, &[], now);
        assert!(
            dline.starts_with(
                "job_a_6 running · antigravity/gemini-4-neon high (default) · owner pid 1234 alive · started "
            ),
            "got: {dline}"
        );

        let mut def_lost = sample_job("job_a_7", "lost");
        def_lost.model = "codex/gpt-6.3-astra".into();
        def_lost.effort = Some("medium".into());
        def_lost.effort_default = Some(true);
        assert_eq!(
            list_line(&cfg, &def_lost, &[], now),
            "job_a_7 lost · codex/gpt-6.3-astra medium (default) · owner pid 1234"
        );
    }

    #[test]
    fn effort_default_serializes_as_camel_case_only_when_set() {
        let mut s = sample_job("job_e_1", "queued");
        let v_none = serde_json::to_value(&s).unwrap();
        assert!(v_none.get("effort").is_none());
        assert!(v_none.get("effortDefault").is_none());

        s.effort = Some("high".into());
        let v_explicit = serde_json::to_value(&s).unwrap();
        assert_eq!(v_explicit["effort"], "high");
        assert!(v_explicit.get("effortDefault").is_none());

        s.effort_default = Some(true);
        let v_default = serde_json::to_value(&s).unwrap();
        assert_eq!(v_default["effort"], "high");
        assert_eq!(v_default["effortDefault"], true);

        let roundtrip: JobState = serde_json::from_value(v_default).unwrap();
        assert_eq!(roundtrip.effort.as_deref(), Some("high"));
        assert_eq!(roundtrip.effort_default, Some(true));
    }

    #[test]
    fn memory_wait_formats_mb_and_gb() {
        assert_eq!(memory_wait(512 * 1024 * 1024, 2048, 0), "");
        assert_eq!(memory_wait(512 * 1024 * 1024, 0, 2), "");
        assert_eq!(memory_wait(2048 * 1024 * 1024, 2048, 2), "");
        assert_eq!(
            memory_wait(512 * 1024 * 1024, 2048, 1),
            "waiting for free memory (512 MB free, needs 2 GB)"
        );
        assert_eq!(
            memory_wait(1536 * 1024 * 1024, 2048, 1),
            "waiting for free memory (1.5 GB free, needs 2 GB)"
        );
    }

    #[test]
    fn lost_job_reconciliation_persists_lost_status() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path().to_path_buf());
        let mut job = sample_job("job_dead_1", "running");
        job.owner = 999_999_999; // non-existent PID
        job.instance = Some("deadbeefdeadbeef".into());
        assert!(store.save_state(&job));

        let reconciled = store.shared_state("job_dead_1", now_ms()).unwrap();
        assert_eq!(reconciled.status, "lost");
        assert!(!reconciled.ok);
        assert!(reconciled
            .reply
            .contains("status: lost (the bridge that ran it exited)"));

        // Persisted on disk
        let reread = store.read_state("job_dead_1").unwrap();
        assert_eq!(reread.status, "lost");
    }

    #[test]
    fn cap_keeps_head_and_tail_with_cut_notice() {
        assert_eq!(cap("short", 2000, "job.jsonl"), "short");
        let long = format!("{}{}", "A".repeat(1500), "B".repeat(1500));
        let capped = cap(&long, 2000, "C:/tmp/job.jsonl");
        assert!(capped.starts_with(&"A".repeat(900)));
        assert!(capped.ends_with(&"B".repeat(900)));
        assert!(capped.contains("[… 1200 characters cut; full output in C:/tmp/job.jsonl …]"));
    }

    #[test]
    fn stats_line_and_clean_text_match_node() {
        assert_eq!(
            stats_line(1, 5400, 1200, "run_command"),
            "1 tool call · total 5s · peak idle 1s · last tool run_command"
        );
        assert_eq!(
            stats_line(3, 12000, 2000, ""),
            "3 tool calls · total 12s · peak idle 2s · last tool (none)"
        );
        assert_eq!(clean_text("  §12§ hello §3§world  "), "hello world");
    }

    #[test]
    fn fractional_node_timestamps_and_cleanup_protect_unreadable_records() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path().to_path_buf());

        // Node-formatted lost job with fractional finished (statSync.mtimeMs), fractional timeouts,
        // fractional inFlight.since, and pending OpenCode message.
        let node_json = r#"{
            "id": "job_frac_1",
            "owner": 999999,
            "instance": "deadbeef",
            "status": "lost",
            "started": 1797266366100.25,
            "running": 1797266366200.75,
            "finished": 1797266366540.1943,
            "lastEvent": 1797266366400.5,
            "timeoutMs": 60000.5,
            "idleMs": 15000.25,
            "toolIdleMs": 30000.75,
            "serviceMode": "worker",
            "inFlight": { "label": "running bash", "since": 1797266366300.5 },
            "messages": [{ "id": "m1", "delivered": false }]
        }"#;
        fs::write(store.state_path("job_frac_1"), node_json).unwrap();

        let parsed = store
            .read_state("job_frac_1")
            .expect("fractional Node state must parse");
        assert_eq!(parsed.status, "lost");
        assert_eq!(parsed.finished, Some(1_797_266_366_540));
        assert_eq!(parsed.timeout_ms, 60_001);
        assert_eq!(parsed.idle_ms, 15_000);
        assert_eq!(parsed.tool_idle_ms, Some(30_001));
        assert_eq!(parsed.opencode_pending_count(), 1);

        // Unparseable state file must NEVER be treated as absent by prune_files or prune_codex_temps.
        let bad_state = store.state_path("job_bad_1");
        fs::write(&bad_state, "{corrupt json").unwrap();
        let codex_tmp_dir = dir.path().join("codex-tmp").join("job_bad_1-abc123");
        fs::create_dir_all(&codex_tmp_dir).unwrap();

        let far_future = now_ms() + 10 * 24 * 60 * 60 * 1000;
        store.prune_files(1.0, far_future);
        assert!(
            bad_state.exists(),
            "prune_files must not delete an unreadable job record"
        );
        store.prune_codex_temps(1.0, far_future);
        assert!(
            codex_tmp_dir.exists(),
            "prune_codex_temps must not delete temp dir for an unreadable job record"
        );
    }

    #[test]
    fn slot_reclaim_respects_live_and_unreadable_records_and_reclaims_dead() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = StateStore::new(dir.path().to_path_buf());
        let slot = store.slot_dir.join("all.0");

        // Live PID with unreadable job record must NOT be treated as stale.
        fs::write(store.state_path("job_unr_1"), "{corrupt").unwrap();
        fs::write(
            &slot,
            serde_json::json!({ "pid": std::process::id(), "job": "job_unr_1" }).to_string(),
        )
        .unwrap();
        assert!(
            store
                .try_take("all", 1, "job_new_1", &HashMap::new())
                .unwrap()
                .is_none(),
            "live owner slot with unreadable job record must not be reclaimed"
        );

        // Dead PID slot IS reclaimed and replaced with our payload.
        fs::write(
            &slot,
            serde_json::json!({ "pid": 999_999_999u32, "job": "job_dead_9" }).to_string(),
        )
        .unwrap();
        let taken = store
            .try_take("all", 1, "job_new_2", &HashMap::new())
            .unwrap()
            .expect("dead owner slot should be reclaimed");
        assert_eq!(taken, slot);
        let info = store.slot_info(&slot).unwrap();
        assert_eq!(info.pid, std::process::id());
        assert_eq!(info.job, "job_new_2");
    }

    #[test]
    fn slot_release_requires_job_ownership_and_never_frees_successor_slot() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = StateStore::new(dir.path().to_path_buf());

        // Job A takes the only machine slot.
        let slot_a = store
            .try_take("all", 1, "job_a", &HashMap::new())
            .unwrap()
            .expect("job_a takes all.0");
        assert!(store.holds_slot_for("job_a"));

        // Job A is cancelled during preparation -> finish_job releases job_a's slots.
        store.release_job_slots("job_a");
        assert!(!store.holds_slot_for("job_a"));
        assert!(!slot_a.exists());

        // Job B acquires the same slot path all.0 under the same bridge PID.
        let slot_b = store
            .try_take("all", 1, "job_b", &HashMap::new())
            .unwrap()
            .expect("job_b takes all.0");
        assert_eq!(slot_a, slot_b);
        assert!(store.holds_slot_for("job_b"));

        // Job A's delayed runner cleanup tries to release its remembered path and job slots.
        assert!(!store.release_slot(&slot_a, "job_a"));
        store.release_job_slots("job_a");

        // Job B's slot must remain intact on disk and in memory; Job C cannot enter.
        assert!(slot_b.exists(), "job_b slot file must remain on disk");
        assert!(store.holds_slot_for("job_b"));
        assert_eq!(
            store.slot_info(&slot_b).map(|i| i.job),
            Some("job_b".to_string())
        );
        assert!(
            store
                .try_take("all", 1, "job_c", &HashMap::new())
                .unwrap()
                .is_none(),
            "job_c must be blocked while job_b owns the only slot"
        );

        // When Job B finishes, its own release succeeds.
        assert!(store.release_slot(&slot_b, "job_b"));
        assert!(!slot_b.exists());
        assert!(!store.holds_slot_for("job_b"));
    }

    #[tokio::test]
    async fn quota_writer_serializes_fifo_and_blocks_flush_while_locked() {
        use workers_core::{
            lock::WorkerFileLock,
            quota::{QuotaWindow, WorkerQuotas},
        };
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("quota.json");
        let writer = QuotaWriter::new(file.clone());

        // Hold quota.json.lock while enqueueing two readings in FIFO order (80% then 1%).
        let lock = WorkerFileLock::acquire_as(&file, "test-holder", Duration::from_secs(5))
            .expect("acquire quota lock");

        let make_entry = |remaining: f64| QuotaEntry {
            plan: "claude".into(),
            group_name: None,
            windows: vec![QuotaWindow {
                name: "5-hour".into(),
                remaining,
                resets_at: 4_102_444_800.0,
                rejected: false,
                reset_label: "18:00".into(),
            }],
        };
        writer.record(vec![make_entry(0.80)]);
        writer.record(vec![make_entry(0.01)]);

        // Flush must wait while the lock is held.
        let flushed = tokio::time::timeout(Duration::from_millis(120), writer.flush()).await;
        assert!(
            flushed.is_err(),
            "flush must not resolve before contended quota writes finish"
        );

        // Release lock: flush resolves and the later 1% reading wins in FIFO order.
        drop(lock);
        tokio::time::timeout(Duration::from_secs(5), writer.flush())
            .await
            .expect("flush completes after lock release");

        let readings = WorkerQuotas::read(file);
        let tight = readings
            .tightest(WorkerRuns::Claude, None)
            .expect("recorded claude quota");
        assert!(
            (tight.remaining - 0.01).abs() < 1e-9,
            "FIFO order must persist the later 1% reading, got {}",
            tight.remaining
        );
    }

    #[test]
    fn node_json_with_unpaired_surrogates_is_read_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path().to_path_buf());
        let prefix = "a".repeat(79);
        // Simulate Node's `label.trim().slice(0, 80)` cutting an emoji into a lone high surrogate.
        let raw = format!(
            r#"{{"id":"job_surr_1","status":"queued","model":"claude-code/sonnet","started":1700000000000,"label":"{prefix}\ud83d","reply":"valid \ud83d\ude00 lone-lo \ude00 escaped \\ud83d hi+A \ud83d\u0041"}}"#
        );
        fs::write(store.state_path("job_surr_1"), raw).unwrap();
        let state = store
            .read_state("job_surr_1")
            .expect("Node record with lone surrogate in label must be readable");
        assert_eq!(state.status, "queued");
        assert_eq!(state.label, Some(format!("{prefix}\u{FFFD}")));
        assert_eq!(
            state.reply,
            "valid \u{1F600} lone-lo \u{FFFD} escaped \\ud83d hi+A \u{FFFD}A"
        );
    }
}
