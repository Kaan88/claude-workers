use jsonc_parser::{
    cst::{CstInputValue, CstNode, CstRootNode, ObjectPropName},
    ParseOptions,
};
use serde_json::{Map, Value};
use std::collections::HashMap;

fn options(jsonc: bool) -> ParseOptions {
    ParseOptions {
        allow_comments: jsonc,
        allow_trailing_commas: jsonc,
        allow_loose_object_property_names: false,
        allow_missing_commas: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
    }
}

/// Decodes an OpenCode object with comments and trailing commas.
pub fn decode_jsonc(text: &str) -> Result<Value, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let value: Value = jsonc_parser::parse_to_serde_value(text, &options(true))
        .map_err(|e| format!("The configuration is not valid JSON/JSONC: {e}"))?;
    if value.is_object() {
        Ok(value)
    } else {
        Err("The configuration is not a valid JSON/JSONC object.".into())
    }
}

/// Incremental pure-Rust SHA-256 hasher (FIPS 180-4) so `workers-core` and `bridge`
/// stay zero-extra-crate while matching Node's `crypto.createHash("sha256")` byte-for-byte.
#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    const H0: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    pub fn new() -> Self {
        Self {
            state: Self::H0,
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len += data.len() as u64;
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (i, &wi) in w.iter().enumerate() {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }

    pub fn finalize_hex(mut self) -> String {
        let bit_len = self.total_len * 8;
        self.update(&[0x80]);
        if self.buf_len > 56 {
            let pad = [0u8; 64];
            self.update(&pad[..64 - self.buf_len]);
        }
        let zeros = 56 - self.buf_len;
        if zeros > 0 {
            let pad = [0u8; 56];
            self.update(&pad[..zeros]);
        }
        self.update(&bit_len.to_be_bytes());
        let mut out = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write;
            let _ = write!(out, "{word:08x}");
        }
        out
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize_hex()
}

const MAGIC_PLUGIN: &str = "@cortexkit/opencode-magic-context";

fn is_magic_entry(e: &Value) -> bool {
    let name = match e {
        Value::String(s) => Some(s.as_str()),
        Value::Array(arr) => arr.first().and_then(Value::as_str),
        Value::Object(obj) => obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| obj.get("package").and_then(Value::as_str)),
        _ => None,
    };
    name.is_some_and(|n| {
        n == MAGIC_PLUGIN
            || (n.starts_with(MAGIC_PLUGIN) && n.as_bytes().get(MAGIC_PLUGIN.len()) == Some(&b'@'))
    })
}

/// Strips `@cortexkit/opencode-magic-context` from `plugins`/`plugin` and enables native compaction.
/// Returns `None` if the config does not reference the plugin. Matches `job-service.mjs:withoutMagic`.
pub fn without_magic(config: &Value) -> Option<Value> {
    let obj = config.as_object()?;
    let keys: Vec<&str> = ["plugins", "plugin"]
        .into_iter()
        .filter(|&k| {
            obj.get(k)
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(is_magic_entry))
        })
        .collect();
    let compaction_off = obj
        .get("compaction")
        .and_then(Value::as_object)
        .and_then(|c| c.get("auto"))
        == Some(&Value::Bool(false));
    if keys.is_empty() && !compaction_off {
        return None;
    }
    let mut lean = obj.clone();
    let mut compaction = lean
        .get("compaction")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    compaction.insert("auto".into(), Value::Bool(true));
    if !keys.is_empty() {
        compaction.shift_remove("prune");
    }
    lean.insert("compaction".into(), Value::Object(compaction));
    for k in keys {
        if let Some(arr) = obj.get(k).and_then(Value::as_array) {
            let filtered: Vec<Value> = arr.iter().filter(|e| !is_magic_entry(e)).cloned().collect();
            if filtered.is_empty() {
                lean.shift_remove(k);
            } else {
                lean.insert(k.into(), Value::Array(filtered));
            }
        }
    }
    Some(Value::Object(lean))
}

pub fn is_secret_key_name(k: &str) -> bool {
    k.eq_ignore_ascii_case("apiKey")
        || k.eq_ignore_ascii_case("api_key")
        || k.eq_ignore_ascii_case("api-key")
        || k.eq_ignore_ascii_case("x-api-key")
        || k.eq_ignore_ascii_case("authorization")
        || k.eq_ignore_ascii_case("authToken")
        || k.eq_ignore_ascii_case("accessToken")
        || k.eq_ignore_ascii_case("password")
}

fn is_env_or_file_ref(v: &str) -> bool {
    let Some(inner) = v.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
        return false;
    };
    if inner.contains('}') {
        return false;
    }
    inner
        .strip_prefix("env:")
        .or_else(|| inner.strip_prefix("file:"))
        .is_some_and(|rest| !rest.is_empty())
}

/// Extracts literal provider keys into `WORKERS_PROVIDER_<sha256[0..24]>` references in-place.
/// Returns the `(env_key, literal_value)` pairs in traversal order. Matches `job-service.mjs:providerSecrets`.
pub fn provider_secrets(cfg: &mut Value, name: &str) -> Map<String, Value> {
    let mut values = Map::new();
    fn visit(v: &mut Value, name: &str, path: &mut Vec<String>, values: &mut Map<String, Value>) {
        match v {
            Value::Object(map) => {
                for (k, val) in map.iter_mut() {
                    path.push(k.clone());
                    if let Value::String(s) = val {
                        if is_secret_key_name(k) && !s.is_empty() && !is_env_or_file_ref(s) {
                            let mut parts = Vec::with_capacity(path.len() + 1);
                            parts.push(Value::String(name.to_string()));
                            for p in path.iter() {
                                parts.push(Value::String(p.clone()));
                            }
                            let hash = sha256_hex(
                                serde_json::to_string(&parts).unwrap_or_default().as_bytes(),
                            );
                            let key = format!("WORKERS_PROVIDER_{}", &hash[..24]);
                            values.insert(key.clone(), Value::String(s.clone()));
                            *s = format!("{{env:{key}}}");
                            path.pop();
                            continue;
                        }
                    }
                    visit(val, name, path, values);
                    path.pop();
                }
            }
            Value::Array(arr) => {
                for (i, val) in arr.iter_mut().enumerate() {
                    path.push(i.to_string());
                    visit(val, name, path, values);
                    path.pop();
                }
            }
            _ => {}
        }
    }
    if let Some(obj) = cfg.as_object_mut() {
        for k in ["providers", "provider"] {
            if let Some(val) = obj.get_mut(k) {
                let mut path = vec![k.to_string()];
                visit(val, name, &mut path, &mut values);
            }
        }
    }
    values
}

/// Patches an object's changed values while retaining the source order and unrelated trivia.
pub fn patch_jsonc(text: &str, draft: &Value) -> Result<String, String> {
    patch_document(text, draft, true)
}

pub fn patch_document(text: &str, draft: &Value, jsonc: bool) -> Result<String, String> {
    if !draft.is_object() {
        return Err("The configuration must be an object.".into());
    }
    let decode = |text: &str| {
        if jsonc {
            decode_jsonc(text)
        } else {
            serde_json::from_str(text).map_err(|e| format!("Invalid workers JSON: {e}"))
        }
    };
    let root = CstRootNode::parse(text, &options(jsonc))
        .map_err(|e| format!("The configuration is not valid JSON/JSONC: {e}"))?;
    let before = decode(text)?;
    let node = root
        .value()
        .filter(|_| before.is_object())
        .ok_or("The configuration must be an object.")?;
    patch_value(node, &before, draft);
    let output = root.to_string();
    if decode(&output)? != *draft {
        return Err("The patched document differs from the draft.".into());
    }
    Ok(output)
}

fn input(value: &Value) -> CstInputValue {
    match value {
        Value::Null => CstInputValue::Null,
        Value::Bool(v) => (*v).into(),
        Value::Number(v) => CstInputValue::Number(v.to_string()),
        Value::String(v) => v.as_str().into(),
        Value::Array(v) => CstInputValue::Array(v.iter().map(input).collect()),
        Value::Object(v) => {
            CstInputValue::Object(v.iter().map(|(k, v)| (k.clone(), input(v))).collect())
        }
    }
}

fn renamed_keys<'a>(
    before: &'a Map<String, Value>,
    after: &'a Map<String, Value>,
) -> HashMap<&'a str, &'a String> {
    let old = before.iter().collect::<Vec<_>>();
    let new = after.iter().collect::<Vec<_>>();
    let anchors = |keys: &[(&'a String, &'a Value)], other: &Map<String, Value>| {
        keys.iter()
            .enumerate()
            .filter_map(|(index, (key, _))| other.contains_key(*key).then_some((index, *key)))
            .collect::<Vec<_>>()
    };
    let old_anchors = anchors(&old, after);
    let new_anchors = anchors(&new, before);
    let mut renamed = HashMap::new();
    // Surviving keys align the slots even when an unrelated earlier key was removed.
    if !old_anchors
        .iter()
        .map(|(_, key)| key)
        .eq(new_anchors.iter().map(|(_, key)| key))
    {
        return renamed;
    }
    let mut start = (0, 0);
    let ends = old_anchors
        .into_iter()
        .zip(new_anchors)
        .map(|((old, _), (new, _))| (old, new));
    for (a, b) in ends.chain([(old.len(), new.len())]) {
        let gone = &old[start.0..a];
        let added = &new[start.1..b];
        if gone.len() == added.len() {
            renamed.extend(
                gone.iter()
                    .zip(added)
                    .filter_map(|((old, was), (new, now))| {
                        // Form renames preserve the slot and keep the value or edit its nested fields.
                        (was == now || was.is_object() && now.is_object())
                            .then_some((old.as_str(), *new))
                    }),
            );
        }
        start = (a + 1, b + 1);
    }
    renamed
}

fn patch_value(node: CstNode, before: &Value, after: &Value) {
    if before == after {
        return;
    }
    if let (Some(object), Some(next)) = (node.as_object(), after.as_object()) {
        let previous = before
            .as_object()
            .expect("object syntax matches decoded value");
        let renamed = renamed_keys(previous, next);
        let mut effective = HashMap::new();
        let mut order = Vec::new();
        for prop in object.properties() {
            let Some(ObjectPropName::String(name)) = prop.name() else {
                continue;
            };
            let Ok(key) = name.decoded_value() else {
                continue;
            };
            if let Some(next_key) = next
                .get_key_value(&key)
                .map(|(key, _)| key)
                .or_else(|| renamed.get(key.as_str()).copied())
            {
                if next_key != &key {
                    name.set_raw_value(serde_json::to_string(next_key).expect("JSON string key"));
                }
                // JSON readers use the last occurrence of a duplicate key.
                order.push(next_key.clone());
                effective.insert(next_key, (key, prop));
            } else {
                prop.remove();
            }
        }
        for (index, (key, value)) in next.iter().enumerate() {
            if let Some((old, child)) = effective
                .remove(key)
                .and_then(|(old, property)| Some((old, property.value()?)))
            {
                patch_value(child, &before[&old], value);
            } else {
                // Insert before the next surviving key, keeping surviving keys in source order.
                let position = next
                    .keys()
                    .skip(index + 1)
                    .find_map(|key| order.iter().position(|existing| existing == key))
                    .unwrap_or(order.len());
                object.insert(position, key, input(value));
                order.insert(position, key.clone());
            }
        }
        return;
    }
    if let (Some(array), Some(old), Some(next)) =
        (node.as_array(), before.as_array(), after.as_array())
    {
        // Match the unchanged prefix and suffix so a prepended or removed entry
        // does not move comments off the existing entries.
        let prefix = old.iter().zip(next).take_while(|(a, b)| a == b).count();
        let suffix = old[prefix..]
            .iter()
            .rev()
            .zip(next[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let old_end = old.len() - suffix;
        let next_end = next.len() - suffix;
        let elements = array.elements();
        let shared = old_end.min(next_end);
        for index in prefix..shared {
            patch_value(elements[index].clone(), &old[index], &next[index]);
        }
        for element in elements.into_iter().take(old_end).skip(shared).rev() {
            element.remove();
        }
        for (index, value) in next.iter().enumerate().take(next_end).skip(shared) {
            array.insert(index, input(value));
        }
        return;
    }
    use jsonc_parser::cst::{CstContainerNode as Container, CstLeafNode as Leaf};
    let value = input(after);
    match node {
        CstNode::Container(Container::Object(n)) => {
            n.replace_with(value);
        }
        CstNode::Container(Container::Array(n)) => {
            n.replace_with(value);
        }
        CstNode::Leaf(Leaf::StringLit(n)) => {
            n.replace_with(value);
        }
        CstNode::Leaf(Leaf::NumberLit(n)) => {
            n.replace_with(value);
        }
        CstNode::Leaf(Leaf::BooleanLit(n)) => {
            n.replace_with(value);
        }
        CstNode::Leaf(Leaf::NullKeyword(n)) => {
            n.replace_with(value);
        }
        _ => unreachable!("only JSON values are patched"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn removal_and_additions_retain_unaffected_values() {
        let before = json!({"model":"a/b","providers":{"a":{"name":"A","models":{"b":{"name":"B"},"c":{"name":"C"}}}},"snapshots":true});
        let mut after = before.clone();
        after["providers"]["a"]["models"]
            .as_object_mut()
            .unwrap()
            .shift_remove("b");
        after["providers"]["a"]["models"]["d"] = json!({"limit":{"context":16384}});
        after["model"] = "a/d".into();
        let patched = patch_jsonc(&before.to_string(), &after).unwrap();
        assert_eq!(decode_jsonc(&patched).unwrap(), after);
    }

    #[test]
    fn sha256_known_vector() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn without_magic_strips_plugin_and_enables_compaction() {
        assert_eq!(without_magic(&json!({"plugins": ["other"]})), None);
        assert_eq!(
            without_magic(&json!({
                "plugins": ["other"],
                "compaction": {"auto": false, "prune": false, "keep": {"tokens": 1000}}
            })),
            Some(json!({
                "plugins": ["other"],
                "compaction": {"auto": true, "prune": false, "keep": {"tokens": 1000}}
            }))
        );
        let cfg = json!({
            "plugins": ["@cortexkit/opencode-magic-context@1.2.3", "keep-me"],
            "compaction": {"prune": false}
        });
        let lean = without_magic(&cfg).unwrap();
        assert_eq!(lean["plugins"], json!(["keep-me"]));
        assert_eq!(lean["compaction"], json!({"auto": true}));

        let only_magic = json!({"plugin": [["@cortexkit/opencode-magic-context", {}]]});
        let lean2 = without_magic(&only_magic).unwrap();
        assert!(lean2.get("plugin").is_none());
        assert_eq!(lean2["compaction"], json!({"auto": true}));
    }

    #[test]
    fn provider_secrets_extracts_literals_and_skips_refs() {
        let mut cfg = json!({
            "provider": {
                "deepseek": {
                    "options": {
                        "apiKey": "sk-secret",
                        "other": "{env:EXISTING}"
                    }
                },
                "already": {
                    "options": {
                        "apiKey": "{env:KEEP_ME}"
                    }
                }
            }
        });
        let extracted = provider_secrets(&mut cfg, "opencode.json");
        assert_eq!(extracted.len(), 1);
        let (k, v) = extracted.iter().next().unwrap();
        assert!(k.starts_with("WORKERS_PROVIDER_"));
        assert_eq!(k.len(), "WORKERS_PROVIDER_".len() + 24);
        assert_eq!(v, &json!("sk-secret"));
        assert_eq!(
            cfg["provider"]["deepseek"]["options"]["apiKey"],
            json!(format!("{{env:{k}}}"))
        );
        assert_eq!(
            cfg["provider"]["already"]["options"]["apiKey"],
            json!("{env:KEEP_ME}")
        );
    }
}
