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
    fn debug_is_redacted_and_compare_works() {
        let s = Secret::new("very-secret-value".into());
        assert!(!format!("{s:?}").contains("very"));
        assert!(s.matches(b"very-secret-value"));
        assert!(!s.matches(b"very-secret-valuX"));
        assert!(!s.matches(b"very"));
        assert!(!s.matches(b""));
    }
}
