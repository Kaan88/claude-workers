//! A client's key: reading it from a request, checking it, and locking out addresses that guess.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::atomic::{AtomicBool, Ordering};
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

/// An address in its plain form: an IPv4 address that arrived inside IPv6 (`::ffff:127.0.0.1`,
/// what a listener on `::` reports for an IPv4 peer) is that IPv4 address. Without this such a
/// peer is neither loopback nor equal to the `--trusted-proxy` it is.
pub fn canonical(ip: IpAddr) -> IpAddr {
    ip.to_canonical()
}

/// An address as a proxy header gives it: plain, in brackets, or with a port (`1.2.3.4:5678`,
/// `[::1]:80`), as some proxies write them.
fn header_ip(text: &str) -> Option<IpAddr> {
    let text = text.trim();
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Some(canonical(ip));
    }
    text.parse::<std::net::SocketAddr>().ok().map(|a| canonical(a.ip())).or_else(|| {
        let inner = text.strip_prefix('[')?.strip_suffix(']')?;
        inner.parse::<IpAddr>().ok().map(canonical)
    })
}

/// Whether an address is one of the `--trusted-proxy` addresses (in either one's plain form).
/// A request whose peer is one came through the proxy or tunnel in front of the gateway: it is
/// what the lockout reads the client header from, and what the public-access switch calls a
/// public request. Only the peer of the connection counts, never a header: a request that
/// carries `CF-Connecting-IP` from any other address is a direct request.
pub fn is_trusted(ip: IpAddr, trusted: &[IpAddr]) -> bool {
    let ip = canonical(ip);
    trusted.iter().any(|t| canonical(*t) == ip)
}

/// The address the lockout counts a request against: the peer, or, when the peer is a trusted
/// proxy, the client the proxy names (never read from any other peer). None: the request is not
/// counted at all (a loopback peer that is not a trusted proxy: the gateway's own machine).
pub fn client_ip(peer: IpAddr, headers: &HeaderMap, trusted: &[IpAddr], header: ClientIpHeader) -> Option<IpAddr> {
    let peer = canonical(peer);
    let is_trusted = |ip: &IpAddr| is_trusted(*ip, trusted);
    if !is_trusted(&peer) {
        return (!peer.is_loopback()).then_some(peer);
    }
    let named = match header {
        ClientIpHeader::CfConnectingIp => {
            headers.get("cf-connecting-ip").and_then(|v| v.to_str().ok()).and_then(header_ip)
        }
        ClientIpHeader::ForwardedFor => {
            // Every X-Forwarded-For header, in order, as one list, read from the right: each
            // proxy appends the address it saw, so the rightmost address that is not one of ours
            // is the client, and anything left of it was written by the client. The walk stops
            // at an entry that is no address ("unknown", something a client made up): what lies
            // left of it cannot be told from the client's own writing, so the proxy counts.
            let mut entries: Vec<&str> = Vec::new();
            for value in headers.get_all("x-forwarded-for") {
                match value.to_str() {
                    Ok(text) => entries.extend(text.split(',')),
                    // A header that is not text hides what stood left of it.
                    Err(_) => entries = vec![""],
                }
            }
            let mut found = None;
            for entry in entries.into_iter().rev() {
                match header_ip(entry) {
                    Some(ip) if is_trusted(&ip) => {}
                    Some(ip) => {
                        found = Some(ip);
                        break;
                    }
                    None => break,
                }
            }
            found
        }
    };
    Some(named.unwrap_or(peer))
}

/// True once: a loopback peer that is not a `--trusted-proxy` sent a proxy's client header, so a
/// proxy is most likely in front of the gateway without being named. Every client is then
/// "loopback" and never locked out; the caller says so in the log, once.
pub fn unnamed_proxy_seen(peer: IpAddr, headers: &HeaderMap, trusted: &[IpAddr]) -> bool {
    static SAID: AtomicBool = AtomicBool::new(false);
    let peer = canonical(peer);
    if !peer.is_loopback() || is_trusted(peer, trusted) {
        return false;
    }
    if !["x-forwarded-for", "cf-connecting-ip", "forwarded", "x-real-ip"].iter().any(|h| headers.contains_key(*h)) {
        return false;
    }
    !SAID.swap(true, Ordering::Relaxed)
}

/// What the lockout counts as one client: an IPv4 address, or an IPv6 /64 (one customer line
/// holds a whole /64, so counting single IPv6 addresses would count nothing).
pub fn bucket(ip: IpAddr) -> IpAddr {
    match canonical(ip) {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        v4 => v4,
    }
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

/// Counts failed keys per address (per /64 for IPv6). After `max_failures` failures, each within
/// `window` of the one before, the address is refused for `window`, whatever key it sends.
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
        self.entries().remove(&bucket(ip));
    }

    fn is_locked_at(&self, ip: IpAddr, now: Instant) -> bool {
        self.entries().get(&bucket(ip)).and_then(|e| e.locked_until).is_some_and(|until| now < until)
    }

    fn failure_at(&self, ip: IpAddr, now: Instant) -> bool {
        let ip = bucket(ip);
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

/// How many times `--auth-failures` wrong keys may come through one trusted proxy within one
/// `--lockout` time before the proxy itself is refused (100 in 5 minutes at the defaults). A
/// real proxy carries many clients, each of which is locked out by itself after
/// `--auth-failures`, so ordinary mistakes stay far below this.
pub const PROXY_FACTOR: u32 = 20;

/// Counts the wrong keys that come through each trusted proxy, by the address of the connection
/// itself. The lockout above counts the client a proxy names, and whoever can connect as the
/// proxy (any process on this machine, with `--trusted-proxy 127.0.0.1`) can name a new client
/// with every try and never be locked out by it. This ceiling does not read the header: after
/// `max` wrong keys within `window` of the first of them, everything that comes through that
/// proxy is refused for `window`, whatever key it sends. A right key does not start the count
/// anew: the proxy's other clients would otherwise keep it open for the one who guesses.
#[derive(Debug)]
pub struct ProxyCeiling {
    max: u32,
    window: Duration,
    entries: Mutex<HashMap<IpAddr, Span>>,
}

#[derive(Debug, Clone, Copy)]
struct Span {
    since: Instant,
    failures: u32,
    locked_until: Option<Instant>,
}

impl ProxyCeiling {
    pub fn new(auth_failures: u32, window: Duration) -> Self {
        let max = auth_failures.max(1).saturating_mul(PROXY_FACTOR);
        ProxyCeiling { max, window, entries: Mutex::new(HashMap::new()) }
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, Span>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_locked(&self, proxy: IpAddr) -> bool {
        self.is_locked_at(proxy, Instant::now())
    }

    /// Counts a wrong key that came through `proxy`; true when this one locked the proxy out.
    pub fn failure(&self, proxy: IpAddr) -> bool {
        self.failure_at(proxy, Instant::now())
    }

    /// How many proxies are locked out now.
    pub fn locked_count(&self) -> usize {
        let now = Instant::now();
        self.entries().values().filter(|e| e.locked_until.is_some_and(|u| now < u)).count()
    }

    fn is_locked_at(&self, proxy: IpAddr, now: Instant) -> bool {
        self.entries().get(&canonical(proxy)).and_then(|e| e.locked_until).is_some_and(|until| now < until)
    }

    /// Only ever called for a trusted proxy, so there are as many entries as there are proxies.
    fn failure_at(&self, proxy: IpAddr, now: Instant) -> bool {
        let mut entries = self.entries();
        let span = entries.entry(canonical(proxy)).or_insert(Span { since: now, failures: 0, locked_until: None });
        if span.locked_until.is_some_and(|until| now < until) {
            return false;
        }
        if span.locked_until.is_some() || now.duration_since(span.since) >= self.window {
            *span = Span { since: now, failures: 0, locked_until: None };
        }
        span.failures = span.failures.saturating_add(1);
        if span.failures >= self.max {
            span.locked_until = Some(now + self.window);
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::header::HeaderValue;

    #[test]
    fn wrong_keys_through_one_proxy_have_a_ceiling_whatever_client_it_names() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let ceiling = ProxyCeiling::new(5, Duration::from_secs(300));
        let (proxy, t0) = (ip("127.0.0.1"), Instant::now());
        let at = |s: u64| t0 + Duration::from_secs(s);
        // 99 wrong keys within the window: still open. The hundredth closes it, for the window.
        for n in 0..99 {
            assert!(!ceiling.failure_at(proxy, at(n)), "{n}");
        }
        assert!(!ceiling.is_locked_at(proxy, at(99)));
        assert!(ceiling.failure_at(ip("::ffff:127.0.0.1"), at(99)), "the same proxy in its other form");
        assert!(ceiling.is_locked_at(proxy, at(100)) && ceiling.is_locked_at(proxy, at(398)));
        assert_eq!(ceiling.locked_count(), 1);
        // Tries while it is locked neither count nor make it longer; another proxy is not touched.
        assert!(!ceiling.failure_at(proxy, at(200)));
        assert!(!ceiling.is_locked_at(proxy, at(399)), "it ends 300 s after it began");
        assert!(!ceiling.is_locked_at(ip("10.0.0.2"), at(100)));
        // Afterwards the count starts anew.
        assert!(!ceiling.failure_at(proxy, at(400)) && !ceiling.is_locked_at(proxy, at(400)));
        // Mistakes spread over time never add up: the count starts anew with each window.
        let slow = ProxyCeiling::new(1, Duration::from_secs(60));
        for n in 0..200 {
            assert!(!slow.failure_at(proxy, at(n * 4)), "{n}: 15 a minute, under the 20");
        }
        let fast = ProxyCeiling::new(1, Duration::from_secs(60));
        assert!((0..20).any(|n| fast.failure_at(proxy, at(n))));
    }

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
    fn forwarded_for_is_read_from_the_right_and_stops_at_what_is_no_address() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let proxies = [ip("127.0.0.1")];
        let xff = ClientIpHeader::ForwardedFor;
        let with = |value: &'static str| {
            let mut h = HeaderMap::new();
            h.insert("x-forwarded-for", HeaderValue::from_static(value));
            client_ip(ip("127.0.0.1"), &h, &proxies, xff)
        };
        // Garbage a client wrote on the left does not hide the address the proxy appended.
        assert_eq!(with("garbage, 203.0.113.9"), Some(ip("203.0.113.9")));
        assert_eq!(with("unknown, 6.6.6.6, 203.0.113.9, 127.0.0.1"), Some(ip("203.0.113.9")));
        // Garbage on the right: nothing left of it is believed; the proxy itself counts.
        assert_eq!(with("203.0.113.9, unknown"), Some(ip("127.0.0.1")));
        assert_eq!(with("203.0.113.9, unknown, 127.0.0.1"), Some(ip("127.0.0.1")));
        assert_eq!(with(""), Some(ip("127.0.0.1")));
        // Ports and brackets, as some proxies write them; IPv4 inside IPv6 is the IPv4 address.
        assert_eq!(with("203.0.113.9:4711"), Some(ip("203.0.113.9")));
        assert_eq!(with("[2001:db8::7]:443"), Some(ip("2001:db8::7")));
        assert_eq!(with("[2001:db8::7]"), Some(ip("2001:db8::7")));
        assert_eq!(with("::ffff:203.0.113.9, ::ffff:127.0.0.1"), Some(ip("203.0.113.9")));
    }

    #[test]
    fn ipv4_inside_ipv6_is_the_ipv4_address() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let xff = ClientIpHeader::ForwardedFor;
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.9"));
        h.insert("cf-connecting-ip", HeaderValue::from_static("::ffff:198.51.100.4"));
        // A listener on `::` reports an IPv4 peer like this: it is still loopback, and still the
        // trusted proxy it was named as.
        let mapped = ip("::ffff:127.0.0.1");
        assert_eq!(client_ip(mapped, &h, &[], xff), None, "loopback is not counted");
        assert_eq!(client_ip(mapped, &h, &[ip("127.0.0.1")], xff), Some(ip("203.0.113.9")));
        assert_eq!(client_ip(ip("127.0.0.1"), &h, &[mapped], xff), Some(ip("203.0.113.9")));
        assert_eq!(client_ip(mapped, &h, &[ip("127.0.0.1")], ClientIpHeader::CfConnectingIp), Some(ip("198.51.100.4")));
        // A mapped peer that is no proxy counts as its IPv4 address, with the lockout too.
        assert_eq!(client_ip(ip("::ffff:10.1.2.3"), &h, &[], xff), Some(ip("10.1.2.3")));
        let lock = Lockout::new(1, Duration::from_secs(60));
        lock.failure(ip("::ffff:10.1.2.3"));
        assert!(lock.is_locked(ip("10.1.2.3")));
    }

    #[test]
    fn only_the_peer_makes_a_request_one_from_a_proxy() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let proxies = [ip("172.21.0.2"), ip("::ffff:10.0.0.9"), ip("2001:db8::1")];
        // Each of several proxies, in either form of its address.
        for peer in ["172.21.0.2", "::ffff:172.21.0.2", "10.0.0.9", "::ffff:10.0.0.9", "2001:db8::1"] {
            assert!(is_trusted(ip(peer), &proxies), "{peer}");
        }
        // The LAN, this machine, the proxy's neighbours and its gateway are not the proxy.
        for peer in ["192.168.1.20", "127.0.0.1", "::1", "172.21.0.1", "172.21.0.3", "2001:db8::2", "::ffff:127.0.0.1"]
        {
            assert!(!is_trusted(ip(peer), &proxies), "{peer}");
        }
        assert!(!is_trusted(ip("172.21.0.2"), &[]), "no proxy configured: nothing comes from one");
        // A header never makes a peer a proxy: the same peers with the proxy's own header.
        let mut h = HeaderMap::new();
        h.insert("cf-connecting-ip", HeaderValue::from_static("203.0.113.9"));
        h.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.9, 172.21.0.2"));
        let cf = ClientIpHeader::CfConnectingIp;
        assert_eq!(client_ip(ip("192.168.1.20"), &h, &proxies, cf), Some(ip("192.168.1.20")));
        assert_eq!(client_ip(ip("172.21.0.2"), &h, &proxies, cf), Some(ip("203.0.113.9")));
    }

    #[test]
    fn ipv6_is_counted_by_its_64() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let lock = Lockout::new(3, Duration::from_secs(60));
        // Three wrong keys from three addresses of one /64 lock the whole /64 ...
        lock.failure(ip("2001:db8:1:2::1"));
        lock.failure(ip("2001:db8:1:2:ffff::2"));
        assert!(!lock.is_locked(ip("2001:db8:1:2::3")));
        assert!(lock.failure(ip("2001:db8:1:2:aaaa:bbbb:cccc:dddd")));
        assert!(lock.is_locked(ip("2001:db8:1:2::99")));
        assert_eq!(lock.locked_count(), 1);
        // ... and not its neighbour, nor any IPv4 address.
        assert!(!lock.is_locked(ip("2001:db8:1:3::1")));
        assert!(!lock.is_locked(ip("10.0.0.1")));
        lock.success(ip("2001:db8:1:2::5"));
        assert!(!lock.is_locked(ip("2001:db8:1:2::1")));
    }

    #[test]
    fn a_proxy_that_was_not_named_is_noticed_once() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let mut h = HeaderMap::new();
        assert!(!unnamed_proxy_seen(ip("127.0.0.1"), &h, &[]), "no proxy header");
        h.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.9"));
        assert!(!unnamed_proxy_seen(ip("192.168.1.9"), &h, &[]), "not loopback");
        assert!(!unnamed_proxy_seen(ip("127.0.0.1"), &h, &[ip("127.0.0.1")]), "named");
        assert!(unnamed_proxy_seen(ip("::ffff:127.0.0.1"), &h, &[]));
        assert!(!unnamed_proxy_seen(ip("127.0.0.1"), &h, &[]), "said once");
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
