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
    let value: Value = jsonc_parser::parse_to_serde_value(text, &options(true))
        .map_err(|e| format!("The configuration is not valid JSON/JSONC: {e}"))?;
    if value.is_object() {
        Ok(value)
    } else {
        Err("The configuration is not a valid JSON/JSONC object.".into())
    }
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
}
