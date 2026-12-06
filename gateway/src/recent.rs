//! Who came through the tunnel lately: the client addresses of the last public requests.
//!
//! The gateway sees these addresses anyway (the lockout counts wrong keys against them). This
//! table keeps the last [`MAX`] of them so the operator can see who is there and block one at
//! the tunnel's edge. It is only ever in memory, is gone at a restart, and holds nothing of a
//! request: the address (an IPv6 /64 counts as one, as in the lockout), how many requests came
//! from it, when the first and the last one came, how many were not let in, and what the last
//! one showed for a key: a key's label, or one of the fixed words below. Never a key.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;

use serde_json::{json, Value};

/// Addresses remembered at most; the one seen longest ago goes first.
pub const MAX: usize = 256;

/// What a request showed for a key when it was not let in with one.
pub const NO_KEY: &str = "no key";
pub const WRONG_KEY: &str = "wrong key";
/// The address was locked out, whatever it sent.
pub const LOCKED: &str = "locked out";
/// Public access was switched off: the request was refused before its key was looked at.
pub const OFF: &str = "public off";
/// A route that asks for no key (the health routes, an unknown path, a preflight).
pub const NOT_ASKED: &str = "not asked";

#[derive(Debug, Clone)]
struct Seen {
    count: u64,
    denied: u64,
    first: u64,
    last: u64,
    /// The order of the last request, so that two in one second still have one.
    order: u64,
    key: String,
    /// The proxy named no client, so this is the proxy's own address.
    proxy: bool,
}

#[derive(Debug, Default)]
struct Inner {
    order: u64,
    seen: HashMap<IpAddr, Seen>,
}

#[derive(Debug, Default)]
pub struct Recent {
    inner: Mutex<Inner>,
}

/// An address as the table names it: an IPv4 address, or the /64 of an IPv6 one.
pub fn name(bucket: IpAddr) -> String {
    match bucket {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("{v6}/64"),
    }
}

impl Recent {
    /// One public request from `client` at `now` (Unix seconds). `key`: the label of the key it
    /// was let in with, or one of the fixed words; `denied`: it was not let in.
    pub fn record(&self, client: IpAddr, now: u64, key: &str, denied: bool, proxy: bool) {
        let bucket = crate::auth::bucket(client);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.order += 1;
        let order = inner.order;
        if inner.seen.len() >= MAX && !inner.seen.contains_key(&bucket) {
            if let Some(oldest) = inner.seen.iter().min_by_key(|(_, s)| s.order).map(|(ip, _)| *ip) {
                inner.seen.remove(&oldest);
            }
        }
        let seen = inner.seen.entry(bucket).or_insert(Seen {
            count: 0,
            denied: 0,
            first: now,
            last: now,
            order,
            key: String::new(),
            proxy,
        });
        seen.count = seen.count.saturating_add(1);
        seen.denied = seen.denied.saturating_add(u64::from(denied));
        seen.last = now;
        seen.order = order;
        seen.proxy = proxy;
        // A label is at most 64 characters; bounded here all the same.
        seen.key = key.chars().take(64).collect();
    }

    /// The table, the most recent address first. `locked` says whether an address is locked out now.
    pub fn json(&self, locked: &dyn Fn(IpAddr) -> bool) -> Value {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut all: Vec<(&IpAddr, &Seen)> = inner.seen.iter().collect();
        all.sort_by_key(|(_, s)| std::cmp::Reverse(s.order));
        let rows: Vec<Value> = all
            .into_iter()
            .map(|(ip, s)| {
                json!({"address": name(*ip), "count": s.count, "denied": s.denied, "first": s.first, "last": s.last,
                    "key": s.key, "locked": locked(*ip), "proxy": s.proxy})
            })
            .collect();
        json!(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn counts_by_address_most_recent_first() {
        let recent = Recent::default();
        recent.record(ip("203.0.113.9"), 100, "phone", false, false);
        recent.record(ip("198.51.100.4"), 101, WRONG_KEY, true, false);
        recent.record(ip("203.0.113.9"), 102, NO_KEY, true, false);
        // Two addresses of one IPv6 /64 are one client, as for the lockout.
        recent.record(ip("2001:db8:1:2::7"), 103, "laptop", false, false);
        recent.record(ip("2001:db8:1:2:ffff::1"), 103, "laptop", false, false);
        // An IPv4 address that arrived inside IPv6 is that IPv4 address.
        recent.record(ip("::ffff:198.51.100.4"), 104, WRONG_KEY, true, false);
        let v = recent.json(&|a| a == ip("198.51.100.4"));
        let rows = v.as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[0],
            json!({"address": "198.51.100.4", "count": 2, "denied": 2, "first": 101, "last": 104,
                "key": "wrong key", "locked": true, "proxy": false})
        );
        assert_eq!(rows[1]["address"], "2001:db8:1:2::/64");
        assert_eq!((rows[1]["count"].as_u64(), rows[1]["locked"].as_bool()), (Some(2), Some(false)));
        assert_eq!(
            rows[2],
            json!({"address": "203.0.113.9", "count": 2, "denied": 1, "first": 100, "last": 102,
                "key": "no key", "locked": false, "proxy": false})
        );
    }

    #[test]
    fn stays_bounded_and_forgets_the_one_seen_longest_ago() {
        let recent = Recent::default();
        for n in 0..MAX as u32 + 40 {
            recent.record(IpAddr::from([10, 1, (n >> 8) as u8, n as u8]), u64::from(n), "k", false, false);
            // The very first address keeps coming, so it is never the oldest.
            recent.record(ip("10.9.9.9"), u64::from(n), "k", false, false);
        }
        let v = recent.json(&|_| false);
        let rows = v.as_array().unwrap();
        assert_eq!(rows.len(), MAX);
        assert_eq!(rows[0]["address"], "10.9.9.9");
        assert_eq!(rows[0]["count"], MAX as u64 + 40);
        assert!(!rows.iter().any(|r| r["address"] == "10.1.0.0"), "the oldest ones are gone");
        assert!(rows.iter().any(|r| r["address"] == "10.1.1.39"));
        // A label longer than any real one is cut.
        recent.record(ip("10.9.9.9"), 1, &"x".repeat(500), false, true);
        let v = recent.json(&|_| false);
        assert_eq!(v[0]["key"].as_str().unwrap().len(), 64);
        assert_eq!(v[0]["proxy"], true);
    }
}
