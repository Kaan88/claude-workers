//! The bridge's log: lines on standard error, never anything of a request or an answer.
//!
//! There are two kinds of line: one per HTTP request (time, method, route, status, duration,
//! bytes) and a few about the bridge itself (start, stop, why a run ended). Callers pass only
//! fixed words and numbers; nothing here takes text that came from a client or from the CLI.

use std::collections::VecDeque;
use std::fmt;
use std::io::Write;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Writes one line, prefixed with the UTC time. A failing standard error is ignored. The last
/// [`KEPT`] lines are also kept in memory for the admin channel's log tail.
pub fn line(args: fmt::Arguments<'_>) {
    let text = format!("{} {}", utc_now(), args);
    {
        let mut err = std::io::stderr().lock();
        let _ = writeln!(err, "{text}");
    }
    let mut ring = RING.lock().unwrap_or_else(|e| e.into_inner());
    ring.next += 1;
    let seq = ring.next;
    if ring.lines.len() >= KEPT {
        ring.lines.pop_front();
    }
    ring.lines.push_back((seq, text));
}

/// Lines kept for the log tail.
pub const KEPT: usize = 1000;

struct Ring {
    next: u64,
    lines: VecDeque<(u64, String)>,
}

static RING: Mutex<Ring> = Mutex::new(Ring { next: 0, lines: VecDeque::new() });

/// The kept lines after number `after`, at most `max`, with their numbers.
pub fn tail(after: u64, max: usize) -> Vec<(u64, String)> {
    let ring = RING.lock().unwrap_or_else(|e| e.into_inner());
    let newer: Vec<&(u64, String)> = ring.lines.iter().filter(|(n, _)| *n > after).collect();
    newer[newer.len().saturating_sub(max)..].iter().map(|(n, t)| (*n, t.clone())).collect()
}

/// The request line: `method route status duration bytes`, and the key's label when the
/// request was let in with a key.
pub fn request(listener: &str, method: &str, route: &str, status: u16, millis: u128, bytes: u64, who: Option<&str>) {
    match who {
        Some(label) if label != "none" => {
            line(format_args!("{listener} {method} {route} {status} {millis}ms {bytes}B key={label}"))
        }
        _ => line(format_args!("{listener} {method} {route} {status} {millis}ms {bytes}B")),
    }
}

/// Now, as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn utc_now() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    utc(secs)
}

/// A Unix time as `YYYY-MM-DDTHH:MM:SSZ` (proleptic Gregorian calendar, UTC).
pub fn utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, (rem % 3600) / 60, rem % 60)
}

// Howard Hinnant's days-to-civil algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_a_tail() {
        line(format_args!("tail test one"));
        line(format_args!("tail test two"));
        let all = tail(0, KEPT);
        let mine: Vec<&String> = all.iter().map(|(_, t)| t).filter(|t| t.contains("tail test")).collect();
        assert!(mine.len() >= 2 && mine[mine.len() - 1].ends_with("tail test two"));
        let last = all.last().unwrap().0;
        assert!(tail(last, 10).is_empty());
        assert_eq!(tail(0, 1).len(), 1);
    }

    #[test]
    fn formats_known_times() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc(1_794_704_400), "2026-11-15T01:00:00Z");
    }
}
