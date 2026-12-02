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
//! - **Guessing.** Wrong passwords from one address (an IPv6 /64 counts as one) lock it out for a
//!   while; a locked-out address is refused without its password being looked at. At most two
//!   passwords are hashed at once, so a flood of logins cannot take the machine's memory.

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
    /// The address it logged in from, for the log.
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

impl Sessions {
    pub fn new(idle: Duration, most: Duration) -> Sessions {
        Sessions { idle, most, by_hash: Mutex::default() }
    }

    /// A new session; its id, for the cookie.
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
        all.insert(digest(&id), Session { started: now, used: now, address });
        Ok(id)
    }

    /// Whether `id` is a live session; using it keeps it alive (up to its time in all).
    pub fn check(&self, id: &str) -> bool {
        if id.len() != 64 {
            return false;
        }
        let now = Instant::now();
        let mut all = self.by_hash.lock().unwrap_or_else(|e| e.into_inner());
        let key = digest(id);
        match all.get_mut(&key) {
            Some(s) if now.duration_since(s.used) < self.idle && now.duration_since(s.started) < self.most => {
                s.used = now;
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

/// Wrong passwords by address, and the lockouts they bring.
#[derive(Default)]
pub struct Guesses {
    by_address: Mutex<HashMap<IpAddr, (u32, Option<Instant>)>>,
}

impl Guesses {
    /// How long an address is still locked out, if it is.
    pub fn locked(&self, ip: IpAddr) -> Option<Duration> {
        let ip = crate::auth::bucket(ip);
        let mut all = self.by_address.lock().unwrap_or_else(|e| e.into_inner());
        match all.get(&ip) {
            Some((_, Some(until))) if Instant::now() < *until => Some(until.saturating_duration_since(Instant::now())),
            Some((_, Some(_))) => {
                all.remove(&ip);
                None
            }
            _ => None,
        }
    }

    /// A wrong password: whether the address is now locked out.
    pub fn failed(&self, ip: IpAddr) -> bool {
        let ip = crate::auth::bucket(ip);
        let mut all = self.by_address.lock().unwrap_or_else(|e| e.into_inner());
        if all.len() >= MAX_ADDRESSES && !all.contains_key(&ip) {
            // The table is full: those not locked out are forgotten first.
            all.retain(|_, (_, until)| until.is_some());
            if all.len() >= MAX_ADDRESSES {
                all.clear();
            }
        }
        let entry = all.entry(ip).or_insert((0, None));
        entry.0 += 1;
        if entry.0 >= FAILURES {
            entry.1 = Some(Instant::now() + LOCKOUT);
            true
        } else {
            false
        }
    }

    /// A right password: the address's count starts anew.
    pub fn succeeded(&self, ip: IpAddr) {
        self.by_address.lock().unwrap_or_else(|e| e.into_inner()).remove(&crate::auth::bucket(ip));
    }
}

/// The session id in a request's cookies, if there is one.
pub fn session_cookie(headers: &hyper::HeaderMap) -> Option<String> {
    for value in headers.get_all(hyper::header::COOKIE) {
        let Ok(text) = value.to_str() else { continue };
        for pair in text.split(';') {
            if let Some((name, value)) = pair.trim().split_once('=') {
                if name == COOKIE && value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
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
        assert!(s.check(&a) && !s.check(&"0".repeat(64)) && !s.check("short"));
        assert_eq!(s.address(&a), Some(ip));
        // Used now and then, it lives until its time in all.
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(100));
            assert!(s.check(&a));
        }
        std::thread::sleep(Duration::from_millis(150));
        assert!(!s.check(&a), "older than its time in all");
        let b = s.start(ip).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(!s.check(&b), "idle too long");
        let c = s.start(ip).unwrap();
        let d = s.start(ip).unwrap();
        s.end(&c);
        assert!(!s.check(&c) && s.check(&d));
        let e = s.start(ip).unwrap();
        s.end_others(&e);
        assert!(!s.check(&d) && s.check(&e));
    }

    #[test]
    fn wrong_passwords_lock_an_address_out() {
        let g = Guesses::default();
        let ip: IpAddr = "2001:db8:1:2::5".parse().unwrap();
        let same: IpAddr = "2001:db8:1:2::77".parse().unwrap();
        for _ in 1..FAILURES {
            assert!(!g.failed(ip));
        }
        assert!(g.locked(same).is_none());
        assert!(g.failed(same), "the same /64");
        assert!(g.locked(ip).is_some_and(|d| d <= LOCKOUT));
        assert!(g.locked("192.0.2.1".parse().unwrap()).is_none());
        g.succeeded(ip);
        assert!(g.locked(ip).is_none());
    }

    #[test]
    fn the_cookie_is_read_and_written_with_its_flags() {
        let id = "a".repeat(64);
        let set = set_cookie(&id, Duration::from_secs(60));
        assert_eq!(set, format!("{COOKIE}={id}; HttpOnly; SameSite=Strict; Path=/; Max-Age=60"));
        let mut h = hyper::HeaderMap::new();
        h.insert(hyper::header::COOKIE, format!("other=1; {COOKIE}={id}").parse().unwrap());
        assert_eq!(session_cookie(&h), Some(id));
        h.insert(hyper::header::COOKIE, format!("{COOKIE}=nothex").parse().unwrap());
        assert_eq!(session_cookie(&h), None);
    }
}
