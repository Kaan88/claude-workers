//! Keys, per-run secrets and random ids.
//!
//! Every random value comes from the operating system's CSPRNG. A [`Secret`] never shows itself:
//! its `Debug` is redacted and it has no `Display`, so it cannot slip into a log line or an error.

use std::fmt;

use subtle::ConstantTimeEq;

/// The system's random generator failed (it practically never does).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RandomError;

impl fmt::Display for RandomError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the system's random generator failed")
    }
}

impl std::error::Error for RandomError {}

/// `bytes` random bytes as lowercase hex (twice as many characters).
pub fn random_hex(bytes: usize) -> Result<String, RandomError> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(|_| RandomError)?;
    Ok(hex(&buf))
}

/// `len` random characters of `0-9`, `A-Z` and `a-z`, as the services write their ids
/// (`msg_01...`, `toolu_01...`, `chatcmpl-...`, `call_...`); nearly six random bits each.
pub fn random_alnum(len: usize) -> Result<String, RandomError> {
    const CHARS: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 48];
    while out.len() < len {
        getrandom::fill(&mut buf).map_err(|_| RandomError)?;
        // A byte below 248 (four times 62) falls evenly on the characters; any other is left out.
        let even = buf.iter().filter(|b| **b < 248).take(len - out.len());
        out.extend(even.map(|b| char::from(CHARS[usize::from(b % 62)])));
    }
    Ok(out)
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    out
}

/// A key, token or per-run secret.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: String) -> Self {
        Secret(value)
    }

    /// A fresh secret of `bytes` random bytes (hex encoded).
    pub fn random(bytes: usize) -> Result<Self, RandomError> {
        random_hex(bytes).map(Secret)
    }

    /// The value itself, for the few places that must hand it on (a child's environment, a file
    /// only the CLI reads). Never format it into a log line or an error.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Compares in constant time (for equal lengths; the length itself is not secret).
    pub fn matches(&self, candidate: &[u8]) -> bool {
        bool::from(self.0.as_bytes().ct_eq(candidate))
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_hex_has_the_length_and_differs() {
        let a = random_hex(16).unwrap();
        let b = random_hex(16).unwrap();
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn random_alnum_has_the_length_and_only_letters_and_digits() {
        for len in [0, 1, 22, 24, 29, 500] {
            let id = random_alnum(len).unwrap();
            assert_eq!(id.len(), len);
            assert!(id.chars().all(|c| c.is_ascii_alphanumeric()), "{id}");
        }
        assert_ne!(random_alnum(24).unwrap(), random_alnum(24).unwrap());
        // Every character can come up.
        let many = random_alnum(4000).unwrap();
        assert_eq!(many.chars().collect::<std::collections::BTreeSet<char>>().len(), 62);
    }

    #[test]
    fn debug_is_redacted_and_compare_works() {
        let s = Secret::new("very-secret-value".into());
        assert!(!format!("{s:?}").contains("very"));
        assert!(s.matches(b"very-secret-value"));
        assert!(!s.matches(b"very-secret-valuX"));
        assert!(!s.matches(b"very"));
        assert!(!s.matches(b""));
    }
}
