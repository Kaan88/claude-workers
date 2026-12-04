use jsonc_parser::{
    cst::{CstInputValue, CstNode, CstRootNode, ObjectPropName},
    ParseOptions,
};
use serde_json::Value;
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

pub(super) fn patch_document(text: &str, draft: &Value, jsonc: bool) -> Result<String, String> {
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
    let node = root.value().filter(|_| before.is_object()).ok_or("The configuration must be an object.")?;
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
        Value::Object(v) => CstInputValue::Object(v.iter().map(|(k, v)| (k.clone(), input(v))).collect()),
    }
}

fn patch_value(node: CstNode, before: &Value, after: &Value) {
    if before == after {
        return;
    }
    if let (Some(object), Some(next)) = (node.as_object(), after.as_object()) {
        let mut effective = HashMap::new();
        let mut order = Vec::new();
        for prop in object.properties() {
            let Some(ObjectPropName::String(name)) = prop.name() else { continue };
            let Ok(key) = name.decoded_value() else { continue };
            if next.contains_key(&key) {
                // JSON readers use the last occurrence of a duplicate key.
                order.push(key.clone());
                effective.insert(key, prop);
            } else {
                prop.remove();
            }
        }
        for (index, (key, value)) in next.iter().enumerate() {
            if let Some(child) = effective.remove(key).and_then(|property| property.value()) {
                patch_value(child, &before[key], value);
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
    if let (Some(array), Some(old), Some(next)) = (node.as_array(), before.as_array(), after.as_array()) {
        // Match the unchanged prefix and suffix so a prepended or removed entry
        // does not move comments off the existing entries.
        let prefix = old.iter().zip(next).take_while(|(a, b)| a == b).count();
        let suffix = old[prefix..].iter().rev().zip(next[prefix..].iter().rev()).take_while(|(a, b)| a == b).count();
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
