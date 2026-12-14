//! Node-compatible JSON parsing helpers.
//!
//! Handles two differences between Node's `JSON.parse` and `serde_json::from_str`:
//! 1. JavaScript strings can contain unpaired UTF-16 surrogates (e.g. a string sliced mid-emoji),
//!    serialized as lone `\ud800`..`\udfff` escapes which `serde_json` rejects.
//! 2. `serde_json` enforces a fixed recursion limit of 128 levels, whereas Node parses deeper
//!    provider/tool metadata objects. When `serde_json` reports recursion-limit exhaustion we fall
//!    back to an explicit heap-stack iterative parser capped at `MAX_ITERATIVE_JSON_DEPTH`.

use serde::de::DeserializeOwned;
use serde_json::{Map, Number, Value};
use std::borrow::Cow;

/// Maximum container nesting depth accepted by the iterative fallback parser.
/// Chosen comfortably above Node's realistic JSON payloads (e.g. 135-level error metadata) while
/// staying well below recursive `Value::drop` stack limits even in unoptimized debug builds.
pub const MAX_ITERATIVE_JSON_DEPTH: usize = 1024;

/// Pre-pass for reading Node-written JSON records that may contain escaped unpaired UTF-16
/// surrogates (for example a job label or reply cut inside an emoji by JavaScript `String.slice`).
/// Replaces lone `\ud800`..`\udfff` escapes inside JSON string literals with `\ufffd` while
/// leaving valid surrogate pairs (`\ud800`..`\udbff` followed by `\udc00`..`\udfff`) and escaped
/// backslashes (`\\ud83d`) untouched.
pub fn sanitize_json_unpaired_surrogates(input: &str) -> Cow<'_, str> {
    if !input.contains("\\u") {
        return Cow::Borrowed(input);
    }
    let bytes = input.as_bytes();
    let len = bytes.len();
    let parse_hex4 = |start: usize| -> Option<u16> {
        if start + 4 > len {
            return None;
        }
        let slice = std::str::from_utf8(&bytes[start..start + 4]).ok()?;
        if !slice.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u16::from_str_radix(slice, 16).ok()
    };

    let mut out: Option<String> = None;
    let mut last_copied = 0usize;
    let mut in_string = false;
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        if !in_string {
            if b == b'"' {
                in_string = true;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = false;
            i += 1;
            continue;
        }
        if b == b'\\' {
            if i + 1 >= len {
                break;
            }
            if bytes[i + 1] != b'u' {
                // Skip escaped char (including `\\` and `\"`) verbatim.
                i += 2;
                continue;
            }
            if let Some(code) = parse_hex4(i + 2) {
                if (0xD800..=0xDBFF).contains(&code) {
                    // Valid surrogate pair if immediately followed by \uDC00..=\uDFFF.
                    if i + 12 <= len
                        && bytes[i + 6] == b'\\'
                        && bytes[i + 7] == b'u'
                        && parse_hex4(i + 8).is_some_and(|lo| (0xDC00..=0xDFFF).contains(&lo))
                    {
                        i += 12;
                        continue;
                    }
                    // Lone high surrogate -> replace with U+FFFD.
                    let buf = out.get_or_insert_with(|| String::with_capacity(len));
                    buf.push_str(&input[last_copied..i]);
                    buf.push_str("\\ufffd");
                    i += 6;
                    last_copied = i;
                    continue;
                }
                if (0xDC00..=0xDFFF).contains(&code) {
                    // Lone low surrogate -> replace with U+FFFD.
                    let buf = out.get_or_insert_with(|| String::with_capacity(len));
                    buf.push_str(&input[last_copied..i]);
                    buf.push_str("\\ufffd");
                    i += 6;
                    last_copied = i;
                    continue;
                }
                i += 6;
                continue;
            }
            i += 2;
            continue;
        }
        i += 1;
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&input[last_copied..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(input),
    }
}

/// Parses JSON written by Node or Rust, tolerating escaped unpaired UTF-16 surrogates in strings.
pub fn parse_node_json<T: DeserializeOwned>(raw: &str) -> Result<T, serde_json::Error> {
    match serde_json::from_str::<T>(raw) {
        Ok(v) => Ok(v),
        Err(first_err) => match sanitize_json_unpaired_surrogates(raw) {
            Cow::Borrowed(_) => Err(first_err),
            Cow::Owned(cleaned) => serde_json::from_str::<T>(&cleaned),
        },
    }
}

/// Parses a JSON `Value` with Node compatibility: tolerates escaped unpaired UTF-16 surrogates
/// and falls back to a heap-stack iterative parser when `serde_json` hits its 128-level recursion
/// limit.
pub fn parse_node_json_value(raw: &str) -> Result<Value, String> {
    let first_err = match serde_json::from_str::<Value>(raw) {
        Ok(v) => return Ok(v),
        Err(e) => e,
    };

    let cleaned = sanitize_json_unpaired_surrogates(raw);
    let (candidate, err) = match &cleaned {
        Cow::Borrowed(_) => (raw, first_err),
        Cow::Owned(s) => match serde_json::from_str::<Value>(s) {
            Ok(v) => return Ok(v),
            Err(e) => (s.as_str(), e),
        },
    };

    if err.to_string().contains("recursion limit") {
        return parse_json_value_iterative(candidate, MAX_ITERATIVE_JSON_DEPTH);
    }

    Err(err.to_string())
}

enum ContainerFrame {
    Array(Vec<Value>),
    Object {
        map: Map<String, Value>,
        pending_key: String,
    },
}

fn skip_ws(bytes: &[u8], pos: &mut usize) {
    while *pos < bytes.len() && matches!(bytes[*pos], b' ' | b'\t' | b'\r' | b'\n') {
        *pos += 1;
    }
}

fn parse_string_token(input: &str, pos: &mut usize) -> Result<String, String> {
    let bytes = input.as_bytes();
    if bytes.get(*pos) != Some(&b'"') {
        return Err(format!("expected '\"' at byte {}", *pos));
    }
    let start = *pos;
    *pos += 1;
    while *pos < bytes.len() {
        let b = bytes[*pos];
        if b == b'"' {
            *pos += 1;
            return serde_json::from_str::<String>(&input[start..*pos]).map_err(|e| e.to_string());
        }
        if b == b'\\' {
            *pos += 2;
            continue;
        }
        if b < 0x20 {
            return Err(format!("control character in string at byte {}", *pos));
        }
        *pos += 1;
    }
    Err("unterminated JSON string".to_string())
}

fn parse_number_token(input: &str, pos: &mut usize) -> Result<Number, String> {
    let bytes = input.as_bytes();
    let start = *pos;
    while *pos < bytes.len()
        && matches!(
            bytes[*pos],
            b'-' | b'+' | b'0'..=b'9' | b'.' | b'e' | b'E'
        )
    {
        *pos += 1;
    }
    serde_json::from_str::<Number>(&input[start..*pos]).map_err(|e| e.to_string())
}

/// Iterative (heap-stack) RFC 8259 JSON parser into `serde_json::Value`.
pub fn parse_json_value_iterative(input: &str, max_depth: usize) -> Result<Value, String> {
    let bytes = input.as_bytes();
    let mut pos = 0usize;
    let mut frames: Vec<ContainerFrame> = Vec::new();

    'value: loop {
        skip_ws(bytes, &mut pos);
        let Some(&b) = bytes.get(pos) else {
            return Err("unexpected end of JSON input".to_string());
        };

        let mut val = match b {
            b'{' => {
                pos += 1;
                skip_ws(bytes, &mut pos);
                if bytes.get(pos) == Some(&b'}') {
                    pos += 1;
                    Value::Object(Map::new())
                } else {
                    if frames.len() >= max_depth {
                        return Err(format!(
                            "JSON nesting depth exceeded maximum of {max_depth}"
                        ));
                    }
                    let key = parse_string_token(input, &mut pos)?;
                    skip_ws(bytes, &mut pos);
                    if bytes.get(pos) != Some(&b':') {
                        return Err(format!("expected ':' after object key at byte {pos}"));
                    }
                    pos += 1;
                    frames.push(ContainerFrame::Object {
                        map: Map::new(),
                        pending_key: key,
                    });
                    continue 'value;
                }
            }
            b'[' => {
                pos += 1;
                skip_ws(bytes, &mut pos);
                if bytes.get(pos) == Some(&b']') {
                    pos += 1;
                    Value::Array(Vec::new())
                } else {
                    if frames.len() >= max_depth {
                        return Err(format!(
                            "JSON nesting depth exceeded maximum of {max_depth}"
                        ));
                    }
                    frames.push(ContainerFrame::Array(Vec::new()));
                    continue 'value;
                }
            }
            b'"' => Value::String(parse_string_token(input, &mut pos)?),
            b't' => {
                if bytes.get(pos..pos + 4) == Some(b"true") {
                    pos += 4;
                    Value::Bool(true)
                } else {
                    return Err(format!("invalid literal at byte {pos}"));
                }
            }
            b'f' => {
                if bytes.get(pos..pos + 5) == Some(b"false") {
                    pos += 5;
                    Value::Bool(false)
                } else {
                    return Err(format!("invalid literal at byte {pos}"));
                }
            }
            b'n' => {
                if bytes.get(pos..pos + 4) == Some(b"null") {
                    pos += 4;
                    Value::Null
                } else {
                    return Err(format!("invalid literal at byte {pos}"));
                }
            }
            b'-' | b'0'..=b'9' => Value::Number(parse_number_token(input, &mut pos)?),
            _ => return Err(format!("unexpected character at byte {pos}")),
        };

        // Attach completed `val` to enclosing containers until we either need another sibling value
        // or finish the root value.
        loop {
            match frames.last_mut() {
                None => {
                    skip_ws(bytes, &mut pos);
                    if pos == bytes.len() {
                        return Ok(val);
                    }
                    return Err(format!("trailing characters at byte {pos}"));
                }
                Some(ContainerFrame::Array(arr)) => {
                    arr.push(val);
                    skip_ws(bytes, &mut pos);
                    match bytes.get(pos) {
                        Some(&b',') => {
                            pos += 1;
                            continue 'value;
                        }
                        Some(&b']') => {
                            pos += 1;
                            let Some(ContainerFrame::Array(finished)) = frames.pop() else {
                                unreachable!();
                            };
                            val = Value::Array(finished);
                        }
                        _ => return Err(format!("expected ',' or ']' at byte {pos}")),
                    }
                }
                Some(ContainerFrame::Object { map, pending_key }) => {
                    let key = std::mem::take(pending_key);
                    map.insert(key, val);
                    skip_ws(bytes, &mut pos);
                    match bytes.get(pos) {
                        Some(&b',') => {
                            pos += 1;
                            skip_ws(bytes, &mut pos);
                            let next_key = parse_string_token(input, &mut pos)?;
                            skip_ws(bytes, &mut pos);
                            if bytes.get(pos) != Some(&b':') {
                                return Err(format!(
                                    "expected ':' after object key at byte {pos}"
                                ));
                            }
                            pos += 1;
                            *pending_key = next_key;
                            continue 'value;
                        }
                        Some(&b'}') => {
                            pos += 1;
                            let Some(ContainerFrame::Object { map: finished, .. }) = frames.pop()
                            else {
                                unreachable!();
                            };
                            val = Value::Object(finished);
                        }
                        _ => return Err(format!("expected ',' or '}}' at byte {pos}")),
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lone_surrogate_and_preserves_valid_pairs_and_escaped_backslashes() {
        let raw = r#"{"a":"boom \ud83d","b":"ok \ud83d\ude00","c":"lit \\ud83d","d":"trail\\"}"#;
        let v = parse_node_json_value(raw).expect("should parse lone surrogate");
        assert_eq!(v["a"], "boom \u{fffd}");
        assert_eq!(v["b"], "ok 😀");
        assert_eq!(v["c"], r"lit \ud83d");
        assert_eq!(v["d"], r"trail\");
    }

    #[test]
    fn parses_deeply_nested_json_beyond_serde_recursion_limit() {
        let depth = 150;
        let mut s = String::from(r#"{"type":"error","error":{"message":"deep","meta":"#);
        for _ in 0..depth {
            s.push_str(r#"{"n":"#);
        }
        s.push_str(r#""leaf \ud83d""#);
        for _ in 0..depth {
            s.push('}');
        }
        s.push_str("}}");

        // Plain serde_json fails on this payload.
        assert!(serde_json::from_str::<Value>(&s).is_err());

        let v = parse_node_json_value(&s).expect("deeply nested error event must parse");
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["message"], "deep");
        let mut cur = &v["error"]["meta"];
        for _ in 0..depth {
            cur = &cur["n"];
        }
        assert_eq!(cur, "leaf \u{fffd}");
    }

    #[test]
    fn parses_500_level_arrays_and_rejects_excessive_depth() {
        let ok_raw = format!("{}{}{}", "[".repeat(500), "1", "]".repeat(500));
        assert!(parse_node_json_value(&ok_raw).is_ok());

        let too_deep = format!(
            "{}1{}",
            "[".repeat(MAX_ITERATIVE_JSON_DEPTH + 10),
            "]".repeat(MAX_ITERATIVE_JSON_DEPTH + 10)
        );
        let err = parse_node_json_value(&too_deep).expect_err("must reject excessive depth");
        assert!(err.contains("nesting depth"));
    }

    #[test]
    fn rejects_malformed_json() {
        assert!(parse_node_json_value(r#"{"type":"error","#).is_err());
        assert!(parse_node_json_value(r#"{"a":1} trailing"#).is_err());
        assert!(parse_node_json_value(r#"{"a":tru}"#).is_err());
    }
}
