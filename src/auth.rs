//! The phone's key: reading it from a request, checking it, and locking out addresses that guess.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hyper::header::{HeaderMap, AUTHORIZATION};

use crate::secret::Secret;

/// The key a request presents: `Authorization: Bearer <key>` (OpenAI clients) or
/// `x-api-key: <key>` (Anthropic clients). The bearer token wins when both are there.
pub fn presented(headers: &HeaderMap) -> Option<&[u8]> {
    bearer(headers).or_else(|| headers.get("x-api-key").map(|v| v.as_bytes()).filter(|v| !v.is_empty()))
}

/// Whether `candidate` is one of `keys`. Every key is compared, in constant time each, so the
/// time taken does not say which key (or how much of one) matched.
pub fn any_matches(keys: &[Secret], candidate: &[u8]) -> bool {
    keys.iter().fold(false, |found, key| found | key.matches(candidate))
}

/// How long every refused request waits before its 401, so that guessing is slow.
pub const REFUSAL_DELAY: Duration = Duration::from_millis(250);

/// The token of an `Authorization: Bearer <token>` header, if there is one.
pub fn bearer(headers: &HeaderMap) -> Option<&[u8]> {
    let value = headers.get(AUTHORIZATION)?.as_bytes();
    let scheme = value.get(..7)?;
    if !scheme.eq_ignore_ascii_case(b"bearer ") {
        return None;
    }
    let token = value.get(7..)?;
    let start = token.iter().position(|b| *b != b' ')?;
    token.get(start..)
}

/// Counts failed keys per address. After `max_failures` failures, each within `window` of the
/// one before, the address is refused for `window`, whatever key it sends.
#[derive(Debug)]
pub struct Lockout {
    max_failures: u32,
    window: Duration,
    entries: Mutex<HashMap<IpAddr, Entry>>,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    failures: u32,
    last: Instant,
    locked_until: Option<Instant>,
}

/// Addresses remembered at most; older entries are dropped first when the table is full.
const MAX_ENTRIES: usize = 4096;

impl Lockout {
    pub fn new(max_failures: u32, window: Duration) -> Self {
        Lockout { max_failures: max_failures.max(1), window, entries: Mutex::new(HashMap::new()) }
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, Entry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_locked(&self, ip: IpAddr) -> bool {
        self.is_locked_at(ip, Instant::now())
    }

    pub fn failure(&self, ip: IpAddr) {
        self.failure_at(ip, Instant::now())
    }

    pub fn success(&self, ip: IpAddr) {
        self.entries().remove(&ip);
    }

    fn is_locked_at(&self, ip: IpAddr, now: Instant) -> bool {
        self.entries().get(&ip).and_then(|e| e.locked_until).is_some_and(|until| now < until)
    }

    fn failure_at(&self, ip: IpAddr, now: Instant) {
        let mut entries = self.entries();
        if entries.len() >= MAX_ENTRIES && !entries.contains_key(&ip) {
            let window = self.window;
            entries
                .retain(|_, e| now.duration_since(e.last) < window || e.locked_until.is_some_and(|until| now < until));
            if entries.len() >= MAX_ENTRIES {
                // Still full of live entries: forget the oldest one.
                if let Some(oldest) = entries.iter().min_by_key(|(_, e)| e.last).map(|(ip, _)| *ip) {
                    entries.remove(&oldest);
                }
            }
        }
        let entry = entries.entry(ip).or_insert(Entry { failures: 0, last: now, locked_until: None });
        if entry.locked_until.is_some_and(|until| now >= until) || now.duration_since(entry.last) >= self.window {
            *entry = Entry { failures: 0, last: now, locked_until: None };
        }
        entry.failures = entry.failures.saturating_add(1);
        entry.last = now;
        if entry.failures >= self.max_failures {
            entry.locked_until = Some(now + self.window);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::header::HeaderValue;

    fn headers(v: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(AUTHORIZATION, HeaderValue::from_str(v).unwrap());
        h
    }

    #[test]
    fn reads_bearer_tokens() {
        assert_eq!(bearer(&headers("Bearer abc")), Some(&b"abc"[..]));
        assert_eq!(bearer(&headers("bearer  abc")), Some(&b"abc"[..]));
        assert_eq!(bearer(&headers("Basic abc")), None);
        assert_eq!(bearer(&headers("Bearer ")), None);
        assert_eq!(bearer(&HeaderMap::new()), None);
        let mut h = HeaderMap::new();
        h.insert("x-api-key", HeaderValue::from_static("xyz"));
        assert_eq!(presented(&h), Some(&b"xyz"[..]));
        h.insert(AUTHORIZATION, HeaderValue::from_static("Bearer abc"));
        assert_eq!(presented(&h), Some(&b"abc"[..]));
    }

    #[test]
    fn matches_any_of_several_keys() {
        let keys = vec![Secret::new("first-key".into()), Secret::new("second-key".into())];
        assert!(any_matches(&keys, b"first-key"));
        assert!(any_matches(&keys, b"second-key"));
        assert!(!any_matches(&keys, b"third-key"));
        assert!(!any_matches(&[], b"first-key"));
    }

    #[test]
    fn locks_after_repeated_failures_and_expires() {
        let lock = Lockout::new(3, Duration::from_secs(60));
        let ip: IpAddr = "10.0.0.7".parse().unwrap();
        let other: IpAddr = "10.0.0.8".parse().unwrap();
        let t0 = Instant::now();
        lock.failure_at(ip, t0);
        lock.failure_at(ip, t0);
        assert!(!lock.is_locked_at(ip, t0));
        lock.failure_at(ip, t0);
        assert!(lock.is_locked_at(ip, t0 + Duration::from_secs(59)));
        assert!(!lock.is_locked_at(other, t0));
        assert!(!lock.is_locked_at(ip, t0 + Duration::from_secs(61)));
        // Failures far apart never add up.
        lock.success(ip);
        lock.failure_at(ip, t0);
        lock.failure_at(ip, t0 + Duration::from_secs(70));
        lock.failure_at(ip, t0 + Duration::from_secs(140));
        assert!(!lock.is_locked_at(ip, t0 + Duration::from_secs(140)));
    }
}
