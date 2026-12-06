//! Who may use the web panel: one password, sessions, and the limits on guessing.
//!
//! - **The password** is kept as an Argon2id hash (19 MiB, 2 passes, a random 16-byte salt) in
//!   `web-password` beside operator.conf, a file only the operator may read. It is set with
//!   `model-gateway web password`, read from the terminal or standard input, never from the
//!   command line. A presented password is hashed the same way and compared in constant time.
//! - **A session** is a random 256-bit id in a cookie (`HttpOnly`, `SameSite=Strict`, `Path=/`;
//!   not `Secure`, as the panel is plain http on the LAN). The panel keeps only the SHA-256 of
//!   each id. A session ends after a time without use and after a time in all, at logout, and
//!   for every other session when the password is changed. The panel's sessions are in memory:
//!   a restart logs everyone out.
//! - **Guessing.** Every attempt is counted before its password is hashed, so attempts at the
//!   same moment cannot pass the limit together. Wrong passwords from one address (the whole
//!   address: the panel is on the LAN, where a /64 is shared) lock it out for a while, and too
//!   many wrong passwords from anywhere in the last minute make every login wait; a refused
//!   attempt's password is not looked at. At most two passwords are hashed at once, so a flood of
//!   logins cannot take the machine's memory.
//! - **A session is bound to the address it logged in from**, and the page's own polls do not
//!   keep it alive: only what the operator does does.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// The password file, beside operator.conf.
pub const PASSWORD_FILE: &str = "web-password";
/// The shortest and the longest password taken.
pub const MIN_PASSWORD: usize = 10;
pub const MAX_PASSWORD: usize = 1024;
/// Argon2id's cost: memory in KiB, passes, lanes (OWASP's first choice).
const MEMORY_KIB: u32 = 19_456;
const PASSES: u32 = 2;
const LANES: u32 = 1;
/// The session cookie's name.
pub const COOKIE: &str = "mg_panel";
/// Wrong passwords from one address before it is locked out, and for how long.
pub const FAILURES: u32 = 5;
pub const LOCKOUT: Duration = Duration::from_secs(300);
/// The most sessions at once; the one used longest ago makes room.
const MAX_SESSIONS: usize = 64;
/// The most addresses whose failures are remembered.
const MAX_ADDRESSES: usize = 4096;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect()
}

/// A stored password: its salt, its hash, and the cost they were made with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Password {
    salt: Vec<u8>,
    hash: Vec<u8>,
    memory: u32,
    passes: u32,
    lanes: u32,
}

fn argon2(password: &[u8], salt: &[u8], memory: u32, passes: u32, lanes: u32) -> Result<Vec<u8>, String> {
    let params = argon2::Params::new(memory, passes, lanes, Some(32))
        .map_err(|_| "the password file holds a cost Argon2 does not take".to_string())?;
    let hasher = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
    let mut out = vec![0u8; 32];
    hasher.hash_password_into(password, salt, &mut out).map_err(|_| "the password cannot be hashed".to_string())?;
    Ok(out)
}

/// Whether a new password may be used, and why not.
pub fn check_new(password: &str) -> Result<(), String> {
    let n = password.chars().count();
    if n < MIN_PASSWORD {
        return Err(format!("the password is too short: at least {MIN_PASSWORD} characters"));
    }
    if password.len() > MAX_PASSWORD {
        return Err(format!("the password is too long: at most {MAX_PASSWORD} bytes"));
    }
    if password.chars().any(char::is_control) {
        return Err("the password holds a control character".into());
    }
    Ok(())
}

impl Password {
    /// Hashes a new password with a fresh salt. Slow on purpose (some 50 ms on a server).
    pub fn new(password: &str) -> Result<Password, String> {
        check_new(password)?;
        let mut salt = vec![0u8; 16];
        getrandom::fill(&mut salt).map_err(|_| "the system's random generator failed".to_string())?;
        let hash = argon2(password.as_bytes(), &salt, MEMORY_KIB, PASSES, LANES)?;
        Ok(Password { salt, hash, memory: MEMORY_KIB, passes: PASSES, lanes: LANES })
    }

    /// Whether `candidate` is the password: hashed the same way, compared in constant time.
    pub fn verify(&self, candidate: &str) -> bool {
        if candidate.len() > MAX_PASSWORD {
            return false;
        }
        match argon2(candidate.as_bytes(), &self.salt, self.memory, self.passes, self.lanes) {
            Ok(hash) => hash.ct_eq(&self.hash).into(),
            Err(_) => false,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({"algorithm": "argon2id", "version": 19, "memory_kib": self.memory, "passes": self.passes,
            "lanes": self.lanes, "salt": hex(&self.salt), "hash": hex(&self.hash)})
    }

    pub fn from_json(text: &str) -> Result<Password, String> {
        let bad = || "the password file is not one the panel wrote; set the password again".to_string();
        let v: Value = serde_json::from_str(text).map_err(|_| bad())?;
        if v["algorithm"] != "argon2id" || v["version"] != 19 {
            return Err(bad());
        }
        let number = |name: &str| v[name].as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(bad);
        let (memory, passes, lanes) = (number("memory_kib")?, number("passes")?, number("lanes")?);
        // A file that asks for an absurd cost would make every login hang or take the memory.
        if !(8_192..=262_144).contains(&memory) || !(1..=10).contains(&passes) || !(1..=8).contains(&lanes) {
            return Err(bad());
        }
        let salt = v["salt"].as_str().and_then(unhex).filter(|s| s.len() >= 16).ok_or_else(bad)?;
        let hash = v["hash"].as_str().and_then(unhex).filter(|h| h.len() == 32).ok_or_else(bad)?;
        Ok(Password { salt, hash, memory, passes, lanes })
    }

    /// Reads the password file (refused on Unix when group or others can read it).
    pub fn load(path: &Path) -> Result<Option<Password>, String> {
        match crate::keys::read_private(path, "the panel's password file", 4096)? {
            Some(text) => Password::from_json(&text).map(Some),
            None => Ok(None),
        }
    }

    /// Writes the password file, for this user alone.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        crate::keys::write_mine(path, format!("{:#}\n", self.to_json()).as_bytes())
            .map_err(|e| format!("the password file {} cannot be written ({e})", path.display()))
    }
}

/// Where the password file is: beside operator.conf.
pub fn password_path(operator_dir: Option<&Path>) -> Result<PathBuf, String> {
    operator_dir
        .map(|d| d.join(PASSWORD_FILE))
        .ok_or_else(|| "cannot find the folder of the operator's config file (give --config <file>)".to_string())
}

struct Session {
    started: Instant,
    used: Instant,
    /// The address it logged in from: the cookie is taken from there alone.
    address: IpAddr,
}

/// The panel's sessions, by the SHA-256 of their ids.
pub struct Sessions {
    idle: Duration,
    most: Duration,
    by_hash: Mutex<HashMap<[u8; 32], Session>>,
}

fn digest(id: &str) -> [u8; 32] {
    Sha256::digest(id.as_bytes()).into()
}

/// An address as the panel tells clients apart: the whole address (an IPv4 address written
/// inside IPv6 is that IPv4 address), never a network of them.
pub fn exact(ip: IpAddr) -> IpAddr {
    crate::auth::canonical(ip)
}

impl Sessions {
    pub fn new(idle: Duration, most: Duration) -> Sessions {
        Sessions { idle, most, by_hash: Mutex::default() }
    }

    /// A new session for a login from `address`; its id, for the cookie.
    pub fn start(&self, address: IpAddr) -> Result<String, String> {
        let id = crate::secret::random_hex(32).map_err(|e| e.to_string())?;
        let now = Instant::now();
        let mut all = self.by_hash.lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|_, s| now.duration_since(s.used) < self.idle && now.duration_since(s.started) < self.most);
        if all.len() >= MAX_SESSIONS {
            if let Some(oldest) = all.iter().min_by_key(|(_, s)| s.used).map(|(k, _)| *k) {
                all.remove(&oldest);
            }
        }
        all.insert(digest(&id), Session { started: now, used: now, address: exact(address) });
        Ok(id)
    }

    /// Whether `id` is a live session of a login from `address`. `touch`: this is the
    /// operator's doing (a change, a page opened), which keeps the session alive (up to its time
    /// in all); the page's own polls do not, so a tab left open still runs out of idle time.
    pub fn check(&self, id: &str, address: IpAddr, touch: bool) -> bool {
        if id.len() != 64 {
            return false;
        }
        let now = Instant::now();
        let mut all = self.by_hash.lock().unwrap_or_else(|e| e.into_inner());
        let key = digest(id);
        match all.get_mut(&key) {
            Some(s) if now.duration_since(s.used) < self.idle && now.duration_since(s.started) < self.most => {
                if s.address != exact(address) {
                    return false;
                }
                if touch {
                    s.used = now;
                }
                true
            }
            Some(_) => {
                all.remove(&key);
                false
            }
            None => false,
        }
    }

    /// The address a session logged in from.
    pub fn address(&self, id: &str) -> Option<IpAddr> {
        self.by_hash.lock().unwrap_or_else(|e| e.into_inner()).get(&digest(id)).map(|s| s.address)
    }

    pub fn end(&self, id: &str) {
        self.by_hash.lock().unwrap_or_else(|e| e.into_inner()).remove(&digest(id));
    }

    /// Ends every session but `keep`.
    pub fn end_others(&self, keep: &str) {
        let keep = digest(keep);
        self.by_hash.lock().unwrap_or_else(|e| e.into_inner()).retain(|k, _| *k == keep);
    }

    pub fn count(&self) -> usize {
        self.by_hash.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

/// Wrong passwords, in all over the last minute, before every login is refused for a while.
pub const GLOBAL_FAILURES: usize = 10;
const GLOBAL_WINDOW: Duration = Duration::from_secs(60);

/// Why a password is not even looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// This address is locked out, for so long still.
    Locked(Duration),
    /// Too many wrong passwords from anywhere lately: every login waits, for so long.
    Busy(Duration),
    /// The table of addresses is full of locked-out ones; a new address cannot be counted.
    Full,
}

impl Refused {
    pub fn message(self) -> String {
        match self {
            Refused::Locked(wait) => {
                format!("too many wrong passwords from this address; try again in {} s", wait.as_secs() + 1)
            }
            Refused::Busy(wait) => format!(
                "too many wrong passwords lately (from any address); every login waits {} s",
                wait.as_secs() + 1
            ),
            Refused::Full => "too many addresses are locked out; try again in a few minutes".to_string(),
        }
    }
}

#[derive(Default)]
struct Tally {
    /// Per address: the attempts counted (each before its password is hashed) and the end of a
    /// lockout.
    by_address: HashMap<IpAddr, (u32, Option<Instant>)>,
    /// When the wrong passwords of the last minute came, from any address.
    failures: std::collections::VecDeque<Instant>,
    /// Passwords being hashed now.
    pending: usize,
}

/// Wrong passwords, and the lockouts they bring. An attempt is counted before its password is
/// hashed, so attempts at the same moment cannot pass the limit together; a right password takes
/// the count of its address back.
#[derive(Default)]
pub struct Guesses {
    tally: Mutex<Tally>,
}

impl Guesses {
    /// How long an address is still locked out, if it is.
    pub fn locked(&self, ip: IpAddr) -> Option<Duration> {
        let t = self.tally.lock().unwrap_or_else(|e| e.into_inner());
        match t.by_address.get(&exact(ip)) {
            Some((_, Some(until))) if Instant::now() < *until => Some(until.saturating_duration_since(Instant::now())),
            _ => None,
        }
    }

    /// Counts an attempt from `ip` before its password is hashed, or says why it is refused.
    /// Every `reserve` that succeeds is followed by one [`Guesses::finish`].
    pub fn reserve(&self, ip: IpAddr) -> Result<(), Refused> {
        let ip = exact(ip);
        let now = Instant::now();
        let mut t = self.tally.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, Some(until))) = t.by_address.get(&ip) {
            if now < *until {
                return Err(Refused::Locked(until.saturating_duration_since(now)));
            }
            // The lockout is over: the address starts anew.
            t.by_address.remove(&ip);
        }
        while t.failures.front().is_some_and(|at| now.duration_since(*at) >= GLOBAL_WINDOW) {
            t.failures.pop_front();
        }
        if t.failures.len() + t.pending >= GLOBAL_FAILURES {
            let wait = t.failures.front().map(|at| GLOBAL_WINDOW.saturating_sub(now.duration_since(*at)));
            return Err(Refused::Busy(wait.unwrap_or(Duration::from_secs(1))));
        }
        if t.by_address.len() >= MAX_ADDRESSES && !t.by_address.contains_key(&ip) {
            // Those that are not locked out are forgotten first; a locked one never is.
            t.by_address.retain(|_, (_, until)| until.is_some_and(|u| now < u));
            if t.by_address.len() >= MAX_ADDRESSES {
                return Err(Refused::Full);
            }
        }
        let entry = t.by_address.entry(ip).or_insert((0, None));
        entry.0 += 1;
        if entry.0 >= FAILURES {
            // This attempt is the last one allowed; any further one waits for the lockout.
            entry.1 = Some(now + LOCKOUT);
        }
        t.pending += 1;
        Ok(())
    }

    /// The outcome of a reserved attempt. A right password clears the address; a wrong one is
    /// counted among the last minute's. Whether the address is locked out now.
    pub fn finish(&self, ip: IpAddr, right: bool) -> bool {
        let ip = exact(ip);
        let mut t = self.tally.lock().unwrap_or_else(|e| e.into_inner());
        t.pending = t.pending.saturating_sub(1);
        if right {
            t.by_address.remove(&ip);
            return false;
        }
        t.failures.push_back(Instant::now());
        matches!(t.by_address.get(&ip), Some((_, Some(_))))
    }
}

/// The session id in a request's cookies, if there is exactly one. Two cookies of that name (one
/// may have been planted for another path or by a neighbouring host) are no session at all.
pub fn session_cookie(headers: &hyper::HeaderMap) -> Option<String> {
    let mut found: Vec<&str> = Vec::new();
    for value in headers.get_all(hyper::header::COOKIE) {
        let Ok(text) = value.to_str() else { return None };
        for pair in text.split(';') {
            if let Some((name, value)) = pair.trim().split_once('=') {
                if name.trim() == COOKIE {
                    found.push(value.trim());
                }
            }
        }
    }
    match found.as_slice() {
        [one] if one.len() == 64 && one.bytes().all(|b| b.is_ascii_hexdigit()) => Some(one.to_string()),
        _ => None,
    }
}

/// The cookie that carries a session: HttpOnly, SameSite=Strict, Path=/, for as long as a
/// session may live. Not Secure: the panel is plain http on the LAN.
pub fn set_cookie(id: &str, most: Duration) -> String {
    format!("{COOKIE}={id}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}", most.as_secs())
}

/// The cookie that ends one.
pub fn clear_cookie() -> String {
    format!("{COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_is_kept_as_a_slow_salted_hash_and_checked() {
        assert!(Password::new("short").unwrap_err().contains("at least 10"));
        assert!(Password::new("line\nbreak in it").is_err());
        let p = Password::new("correct horse battery").unwrap();
        assert!(p.verify("correct horse battery"));
        assert!(!p.verify("correct horse batterY"));
        assert!(!p.verify(""));
        let text = p.to_json().to_string();
        assert!(!text.contains("correct horse"));
        let back = Password::from_json(&text).unwrap();
        assert_eq!(back, p);
        assert!(back.verify("correct horse battery"));
        // The same password again: another salt, another hash.
        assert_ne!(Password::new("correct horse battery").unwrap().hash, p.hash);
        // A file that is not one, or asks for an absurd cost, is refused.
        assert!(Password::from_json("{}").is_err());
        let mut v = p.to_json();
        v["memory_kib"] = json!(4_000_000);
        assert!(Password::from_json(&v.to_string()).is_err());
        let mut v = p.to_json();
        v["hash"] = json!("abcd");
        assert!(Password::from_json(&v.to_string()).is_err());
    }

    #[test]
    fn sessions_end_when_idle_when_old_and_at_logout() {
        let ip: IpAddr = "192.168.1.20".parse().unwrap();
        let s = Sessions::new(Duration::from_millis(150), Duration::from_millis(400));
        let a = s.start(ip).unwrap();
        assert_eq!(a.len(), 64);
        assert!(s.check(&a, ip, true) && !s.check(&"0".repeat(64), ip, true) && !s.check("short", ip, true));
        assert_eq!(s.address(&a), Some(ip));
        // Used now and then, it lives until its time in all.
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(100));
            assert!(s.check(&a, ip, true));
        }
        std::thread::sleep(Duration::from_millis(150));
        assert!(!s.check(&a, ip, true), "older than its time in all");
        let b = s.start(ip).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(!s.check(&b, ip, true), "idle too long");
        let c = s.start(ip).unwrap();
        let d = s.start(ip).unwrap();
        s.end(&c);
        assert!(!s.check(&c, ip, true) && s.check(&d, ip, true));
        let e = s.start(ip).unwrap();
        s.end_others(&e);
        assert!(!s.check(&d, ip, true) && s.check(&e, ip, true));
    }

    #[test]
    fn polls_do_not_keep_a_session_alive_and_a_cookie_works_from_its_own_address_only() {
        let ip: IpAddr = "192.168.1.20".parse().unwrap();
        let s = Sessions::new(Duration::from_millis(200), Duration::from_secs(60));
        let a = s.start(ip).unwrap();
        // Polled every 50 ms, never touched: it runs out of idle time all the same.
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(150) {
            assert!(s.check(&a, ip, false));
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(80));
        assert!(!s.check(&a, ip, false), "idle in spite of the polls");
        // Another address with the same cookie: refused, and the session itself goes on.
        let b = s.start(ip).unwrap();
        assert!(!s.check(&b, "192.168.1.21".parse().unwrap(), true));
        assert!(!s.check(&b, "2001:db8::1".parse().unwrap(), true));
        assert!(s.check(&b, "::ffff:192.168.1.20".parse().unwrap(), true), "the same address written in IPv6");
        let v6: IpAddr = "2001:db8:1:2::5".parse().unwrap();
        let c = s.start(v6).unwrap();
        assert!(!s.check(&c, "2001:db8:1:2::6".parse().unwrap(), true), "not even the same /64");
        assert!(s.check(&c, v6, true));
    }

    #[test]
    fn attempts_are_counted_before_they_are_checked_and_lock_an_address_out() {
        let g = Guesses::default();
        let ip: IpAddr = "2001:db8:1:2::5".parse().unwrap();
        let neighbour: IpAddr = "2001:db8:1:2::77".parse().unwrap();
        // Five reserved at the same moment, the sixth refused before any is checked.
        for _ in 0..FAILURES {
            assert_eq!(g.reserve(ip), Ok(()));
        }
        assert!(matches!(g.reserve(ip), Err(Refused::Locked(d)) if d <= LOCKOUT));
        for _ in 0..FAILURES {
            assert!(g.finish(ip, false), "locked since the last allowed attempt was counted");
        }
        assert!(g.locked(ip).is_some());
        assert!(g.locked(neighbour).is_none(), "an address of the same /64 is another address");
        assert_eq!(g.reserve(neighbour), Ok(()));
        assert!(!g.finish(neighbour, true));
        // A right password takes its address's count back.
        let other: IpAddr = "192.0.2.1".parse().unwrap();
        for _ in 0..3 {
            g.reserve(other).unwrap();
            g.finish(other, false);
        }
        g.reserve(other).unwrap();
        g.finish(other, true);
        assert!(g.locked(other).is_none());
        // 5 + 3 wrong passwords so far; two more from anywhere and every login waits.
        let far: IpAddr = "192.0.2.9".parse().unwrap();
        for _ in 0..2 {
            g.reserve(far).unwrap();
            g.finish(far, false);
        }
        assert!(matches!(g.reserve("192.0.2.10".parse().unwrap()), Err(Refused::Busy(d)) if d <= GLOBAL_WINDOW));
        assert!(Refused::Busy(Duration::from_secs(3)).message().contains("every login waits 4 s"));
    }

    #[test]
    fn a_full_table_never_forgets_a_locked_out_address() {
        let g = Guesses::default();
        {
            let mut t = g.tally.lock().unwrap();
            let until = Some(Instant::now() + LOCKOUT);
            for n in 0..MAX_ADDRESSES as u32 {
                t.by_address.insert(IpAddr::from(std::net::Ipv4Addr::from(0x0a00_0000 + n)), (FAILURES, until));
            }
        }
        assert_eq!(g.reserve("192.0.2.1".parse().unwrap()), Err(Refused::Full));
        assert!(g.locked("10.0.0.7".parse().unwrap()).is_some(), "still locked out");
        // Addresses that are not locked out make room.
        g.tally.lock().unwrap().by_address.insert("10.255.0.1".parse().unwrap(), (1, None));
        g.tally.lock().unwrap().by_address.remove(&"10.0.0.0".parse::<IpAddr>().unwrap());
        assert_eq!(g.reserve("192.0.2.1".parse().unwrap()), Ok(()));
        assert!(g.locked("10.0.0.7".parse().unwrap()).is_some());
    }

    #[test]
    fn the_cookie_is_read_and_written_with_its_flags() {
        let id = "a".repeat(64);
        let set = set_cookie(&id, Duration::from_secs(60));
        assert_eq!(set, format!("{COOKIE}={id}; HttpOnly; SameSite=Strict; Path=/; Max-Age=60"));
        let mut h = hyper::HeaderMap::new();
        h.insert(hyper::header::COOKIE, format!("other=1; {COOKIE}={id}").parse().unwrap());
        assert_eq!(session_cookie(&h), Some(id.clone()));
        h.insert(hyper::header::COOKIE, format!("{COOKIE}=nothex").parse().unwrap());
        assert_eq!(session_cookie(&h), None);
        // Two of them, in one header or in two: no session.
        let other = "b".repeat(64);
        h.insert(hyper::header::COOKIE, format!("{COOKIE}={id}; {COOKIE}={other}").parse().unwrap());
        assert_eq!(session_cookie(&h), None);
        h.insert(hyper::header::COOKIE, format!("{COOKIE}={id}").parse().unwrap());
        h.append(hyper::header::COOKIE, format!("{COOKIE}={id}").parse().unwrap());
        assert_eq!(session_cookie(&h), None);
    }
}
