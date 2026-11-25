//! The phone's key: reading it from a request, checking it, and locking out addresses that guess.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hyper::header::{HeaderMap, AUTHORIZATION};

use crate::secret::Secret;

/// The keys a request presents: `Authorization: Bearer <key>` (OpenAI clients) and
/// `x-api-key: <key>` (Anthropic clients), in that order. A client may send both, one of them a
/// placeholder; the request is let in when either is a key.
pub fn presented(headers: &HeaderMap) -> Vec<&[u8]> {
    let api_key = headers.get("x-api-key").map(|v| v.as_bytes()).filter(|v| !v.is_empty());
    bearer(headers).into_iter().chain(api_key).collect()
}

/// Which header a trusted proxy names the client in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClientIpHeader {
    /// `X-Forwarded-For` (Caddy, nginx, `tailscale serve`): the rightmost address that is not a
    /// trusted proxy.
    #[default]
    ForwardedFor,
    /// `CF-Connecting-IP` (cloudflared): one address, set by Cloudflare's edge.
    CfConnectingIp,
}

/// The address the lockout counts a request against: the peer, or, when the peer is a trusted
/// proxy, the client the proxy names (never read from any other peer). None: the request is not
/// counted at all (a loopback peer that is not a trusted proxy: the bridge's own machine).
pub fn client_ip(peer: IpAddr, headers: &HeaderMap, trusted: &[IpAddr], header: ClientIpHeader) -> Option<IpAddr> {
    if !trusted.contains(&peer) {
        return (!peer.is_loopback()).then_some(peer);
    }
    let named = match header {
        ClientIpHeader::CfConnectingIp => {
            headers.get("cf-connecting-ip").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<IpAddr>().ok())
        }
        ClientIpHeader::ForwardedFor => {
            // Every X-Forwarded-For header, in order, as one list; the rightmost address that is
            // not one of ours is the client (anything left of it was written by the client).
            let all: Vec<IpAddr> = headers
                .get_all("x-forwarded-for")
                .iter()
                .filter_map(|v| v.to_str().ok())
                .flat_map(|v| v.split(','))
                .map(|a| a.trim().parse::<IpAddr>())
                .collect::<Result<_, _>>()
                .unwrap_or_default();
            all.into_iter().rev().find(|a| !trusted.contains(a))
        }
    };
    Some(named.unwrap_or(peer))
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

    /// Counts a wrong key; true when this one locked the address out.
    pub fn failure(&self, ip: IpAddr) -> bool {
        self.failure_at(ip, Instant::now())
    }

    /// How many addresses are locked out now.
    pub fn locked_count(&self) -> usize {
        let now = Instant::now();
        self.entries().values().filter(|e| e.locked_until.is_some_and(|u| now < u)).count()
    }

    pub fn success(&self, ip: IpAddr) {
        self.entries().remove(&ip);
    }

    fn is_locked_at(&self, ip: IpAddr, now: Instant) -> bool {
        self.entries().get(&ip).and_then(|e| e.locked_until).is_some_and(|until| now < until)
    }

    fn failure_at(&self, ip: IpAddr, now: Instant) -> bool {
        let mut entries = self.entries();
        // While locked, more tries neither count nor make the lockout longer.
        if entries.get(&ip).and_then(|e| e.locked_until).is_some_and(|until| now < until) {
            return false;
        }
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
            return true;
        }
        false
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
        assert_eq!(presented(&h), vec![&b"xyz"[..]]);
        h.insert(AUTHORIZATION, HeaderValue::from_static("Bearer abc"));
        assert_eq!(presented(&h), vec![&b"abc"[..], &b"xyz"[..]]);
        assert!(presented(&HeaderMap::new()).is_empty());
    }

    #[test]
    fn finds_the_client_behind_a_trusted_proxy_only() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let mut h = HeaderMap::new();
        h.append("x-forwarded-for", HeaderValue::from_static("6.6.6.6, 203.0.113.9"));
        h.append("x-forwarded-for", HeaderValue::from_static("10.0.0.2"));
        h.insert("cf-connecting-ip", HeaderValue::from_static("198.51.100.4"));
        let proxies = [ip("127.0.0.1"), ip("10.0.0.2")];
        let xff = ClientIpHeader::ForwardedFor;
        // From a trusted proxy: the rightmost untrusted address (6.6.6.6 was the client's own claim).
        assert_eq!(client_ip(ip("127.0.0.1"), &h, &proxies, xff), Some(ip("203.0.113.9")));
        assert_eq!(client_ip(ip("127.0.0.1"), &h, &proxies, ClientIpHeader::CfConnectingIp), Some(ip("198.51.100.4")));
        // From anyone else the headers mean nothing.
        assert_eq!(client_ip(ip("192.168.1.20"), &h, &proxies, xff), Some(ip("192.168.1.20")));
        // Loopback that is not a proxy is not counted; a proxy without the header counts as itself.
        assert_eq!(client_ip(ip("127.0.0.1"), &h, &[], xff), None);
        assert_eq!(client_ip(ip("::1"), &HeaderMap::new(), &[], xff), None);
        assert_eq!(client_ip(ip("10.0.0.2"), &HeaderMap::new(), &proxies, xff), Some(ip("10.0.0.2")));
        let mut bad = HeaderMap::new();
        bad.insert("x-forwarded-for", HeaderValue::from_static("not-an-address"));
        assert_eq!(client_ip(ip("10.0.0.2"), &bad, &proxies, xff), Some(ip("10.0.0.2")));
    }

    #[test]
    fn a_locked_address_is_not_locked_longer_by_more_tries() {
        let lock = Lockout::new(2, Duration::from_secs(60));
        let ip: IpAddr = "10.0.0.7".parse().unwrap();
        let t0 = Instant::now();
        lock.failure_at(ip, t0);
        lock.failure_at(ip, t0);
        assert!(lock.is_locked_at(ip, t0));
        for s in 1..59 {
            lock.failure_at(ip, t0 + Duration::from_secs(s));
        }
        assert!(!lock.is_locked_at(ip, t0 + Duration::from_secs(60)), "the lock ends 60 s after it began");
        // After it ends, the count starts again from zero.
        lock.failure_at(ip, t0 + Duration::from_secs(61));
        assert!(!lock.is_locked_at(ip, t0 + Duration::from_secs(61)));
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
