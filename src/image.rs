//! Images in a request: read from an OpenAI `data:` URL or an Anthropic base64 source, checked,
//! and passed to the CLI unchanged as an Anthropic image block.
//!
//! Only inline base64 data of PNG, JPEG, GIF or WebP is taken. The bridge never fetches a URL
//! (that would let a client make the bridge's machine reach any address). The base64 is checked
//! character by character and its first bytes must be the declared format's signature. An image's
//! data never appears in a log, an error or `Debug` output.

use std::fmt;

use serde_json::{json, Value};

use crate::config::Limits;
use crate::openai::Refusal;

/// Whether some first bytes are the signature of a format.
type Sniff = fn(&[u8]) -> bool;

/// The formats taken, by media type, with a check of their first bytes.
const FORMATS: [(&str, Sniff); 4] = [
    ("image/png", |b| b.starts_with(b"\x89PNG\r\n\x1a\n")),
    ("image/jpeg", |b| b.starts_with(b"\xff\xd8\xff")),
    ("image/gif", |b| b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a")),
    ("image/webp", |b| b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP"),
];

/// One checked image.
#[derive(Clone, PartialEq)]
pub struct Image {
    pub media_type: &'static str,
    /// Standard, padded base64, exactly as the client sent it.
    pub data: String,
}

impl fmt::Debug for Image {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Image").field("media_type", &self.media_type).field("base64_len", &self.data.len()).finish()
    }
}

impl Image {
    /// The image as a content block of the CLI's stream-json input (an Anthropic image block).
    /// The image as MCP tool result content (`{"type": "image", "data", "mimeType"}`).
    pub fn mcp_block(&self) -> Value {
        serde_json::json!({"type": "image", "data": self.data, "mimeType": self.media_type})
    }

    pub fn block(&self) -> Value {
        json!({"type": "image", "source": {"type": "base64", "media_type": self.media_type, "data": self.data}})
    }

    /// An OpenAI image URL: only `data:image/<type>[;...];base64,<data>`.
    pub fn from_url(url: &str, limits: &Limits) -> Result<Image, Refusal> {
        let Some(rest) = url.get(..5).filter(|s| s.eq_ignore_ascii_case("data:")).map(|_| &url[5..]) else {
            return Err(Refusal::RemoteImage);
        };
        let (header, data) = rest.split_once(',').ok_or(Refusal::BadImage)?;
        let mut fields = header.split(';');
        let media_type = fields.next().unwrap_or("");
        if !header.rsplit(';').next().is_some_and(|last| last.eq_ignore_ascii_case("base64")) {
            return Err(Refusal::BadImage);
        }
        Image::from_base64(media_type, data, limits)
    }

    /// An Anthropic base64 source, or the parts of a data URL.
    pub fn from_base64(media_type: &str, data: &str, limits: &Limits) -> Result<Image, Refusal> {
        let wanted = media_type.trim().to_ascii_lowercase();
        // A common slip for JPEG.
        let wanted = if wanted == "image/jpg" { "image/jpeg".to_string() } else { wanted };
        let (name, sniff) = FORMATS.iter().find(|(name, _)| *name == wanted).ok_or(Refusal::ImageType)?;
        let size = decoded_len(data).ok_or(Refusal::BadImage)?;
        if size > limits.max_image_bytes {
            return Err(Refusal::ImageTooLarge);
        }
        let head = decode_head(data, 16);
        if !sniff(&head) {
            return Err(Refusal::ImageType);
        }
        Ok(Image { media_type: name, data: data.to_string() })
    }
}

fn value(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// The decoded length of standard, padded base64 (no line breaks), or none if it is not that.
pub fn decoded_len(data: &str) -> Option<usize> {
    let b = data.as_bytes();
    if b.is_empty() || !b.len().is_multiple_of(4) {
        return None;
    }
    let pad = b.iter().rev().take_while(|&&c| c == b'=').count();
    if pad > 2 {
        return None;
    }
    let body = &b[..b.len() - pad];
    if !body.iter().all(|&c| value(c).is_some()) {
        return None;
    }
    // The bits that padding leaves unused must be zero (canonical base64).
    let last = value(*body.last()?)?;
    let unused_ok = match pad {
        1 => last & 0b11 == 0,
        2 => last & 0b1111 == 0,
        _ => true,
    };
    unused_ok.then(|| b.len() / 4 * 3 - pad)
}

/// The first `n` bytes of valid base64 (fewer if the data is shorter).
fn decode_head(data: &str, n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n + 3);
    for quad in data.as_bytes().chunks(4) {
        let v: Vec<u8> = quad.iter().filter_map(|&c| value(c)).collect();
        let bits = v.iter().fold(0u32, |acc, &x| (acc << 6) | u32::from(x)) << (6 * (4 - v.len()));
        let bytes = [(bits >> 16) as u8, (bits >> 8) as u8, bits as u8];
        out.extend_from_slice(&bytes[..v.len().saturating_sub(1)]);
        if out.len() >= n {
            break;
        }
    }
    out.truncate(n);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1x1 PNG.
    pub const PNG: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

    #[test]
    fn reads_data_urls_and_base64_sources() {
        let limits = Limits::default();
        let img = Image::from_url(&format!("data:image/png;base64,{PNG}"), &limits).unwrap();
        assert_eq!(img.media_type, "image/png");
        assert_eq!(img.data, PNG);
        assert_eq!(img.block()["source"]["media_type"], "image/png");
        assert!(Image::from_url(&format!("DATA:image/PNG;name=x.png;base64,{PNG}"), &limits).is_ok());
        assert!(Image::from_base64("image/png", PNG, &limits).is_ok());
        // JPEG, GIF and WebP by their signatures.
        assert!(Image::from_base64("image/jpg", "/9j/4AAQ", &limits).is_ok());
        assert!(Image::from_base64("image/gif", "R0lGODlhAQABAAAAACw=", &limits).is_ok());
        assert!(Image::from_base64("image/webp", "UklGRhYAAABXRUJQVlA4", &limits).is_ok());
    }

    #[test]
    fn refuses_what_it_must() {
        let limits = Limits::default();
        let url = |u: &str| Image::from_url(u, &limits).unwrap_err();
        assert_eq!(url("https://example.com/cat.png"), Refusal::RemoteImage);
        assert_eq!(url("http://169.254.169.254/"), Refusal::RemoteImage);
        assert_eq!(url("file:///etc/passwd"), Refusal::RemoteImage);
        assert_eq!(url(&format!("data:image/png,{PNG}")), Refusal::BadImage);
        assert_eq!(url(&format!("data:image/svg+xml;base64,{PNG}")), Refusal::ImageType);
        assert_eq!(url("data:image/png;base64,iVBORw0KGgo"), Refusal::BadImage);
        assert_eq!(url("data:image/png;base64,iVBO Rw0K"), Refusal::BadImage);
        assert_eq!(url("data:image/png;base64,iVBORw0KGgp="), Refusal::BadImage, "non-canonical padding bits");
        // Declared PNG, holds JPEG.
        assert_eq!(url("data:image/png;base64,/9j/4AAQ"), Refusal::ImageType);
        let small = Limits { max_image_bytes: 10, ..Limits::default() };
        assert_eq!(Image::from_base64("image/png", PNG, &small).unwrap_err(), Refusal::ImageTooLarge);
    }

    #[test]
    fn decodes_lengths_and_heads() {
        assert_eq!(decoded_len("TWFu"), Some(3));
        assert_eq!(decoded_len("TWE="), Some(2));
        assert_eq!(decoded_len("TQ=="), Some(1));
        assert_eq!(decoded_len("TQ="), None);
        assert_eq!(decoded_len("T==="), None);
        assert_eq!(decoded_len(""), None);
        assert_eq!(decode_head("TWFuTWFu", 4), b"ManM");
        assert_eq!(decode_head("TQ==", 4), b"M");
    }

    #[test]
    fn debug_shows_no_data() {
        let img = Image { media_type: "image/png", data: "SECRETPIXELS".into() };
        assert!(!format!("{img:?}").contains("SECRETPIXELS"));
    }
}
