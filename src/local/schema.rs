use super::{config::entries, document::write_private_atomic, http_get};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, path::Path};

pub const MODEL_SCHEMA_ID: &str = "https://models.dev/model-schema.json";
pub const CONFIG_SCHEMA_ID: &str = "https://opencode.ai/config.json";
pub const BUNDLED_CONFIG_SCHEMA: &str = include_str!("schema.json");
pub const BUNDLED_MODEL_SCHEMA: &str = include_str!("model-schema.json");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemaSource {
    Live,
    Cached,
    Bundled,
}

pub struct ConfigSchema {
    pub source: SchemaSource,
    config: Value,
    models: Option<Value>,
    validator: jsonschema::Validator,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationIssue {
    /// RFC 6901 JSON Pointer, empty for the root value.
    pub path: String,
    pub message: String,
}

#[derive(Serialize, Deserialize)]
struct SchemaPair {
    config: Value,
    models: Value,
}

impl ConfigSchema {
    pub fn schema(&self) -> &Value {
        &self.config
    }

    /// Compiles draft 2020-12 with format checks and the supplied models.dev reference.
    pub fn compile(config: Value, models: Option<Value>, source: SchemaSource) -> Result<Self, String> {
        let mut registry = jsonschema::Registry::new();
        if let Some(models) = &models {
            registry = registry.add(MODEL_SCHEMA_ID, models.clone()).map_err(|e| e.to_string())?;
        }
        let registry = registry.prepare().map_err(|e| e.to_string())?;
        let validator = jsonschema::draft202012::options()
            .with_registry(&registry)
            .should_validate_formats(true)
            .build(&config)
            .map_err(|e| e.to_string())?;
        Ok(Self { source, config, models, validator })
    }

    pub fn bundled() -> Result<Self, String> {
        let parse = |s| serde_json::from_str(s).map_err(|e| e.to_string());
        Self::compile(parse(BUNDLED_CONFIG_SCHEMA)?, Some(parse(BUNDLED_MODEL_SCHEMA)?), SchemaSource::Bundled)
    }

    /// Uses the first compilable pair in Studio's live, cached, bundled order.
    /// The provided cache directory may also contain Studio's original pair of files.
    pub fn load(cache_dir: Option<&Path>, live: bool) -> Result<Self, String> {
        if live {
            let fetch = |url| {
                let r = http_get(url, &BTreeMap::new(), Some(8000)).ok()?;
                (r.status == 200)
                    .then(|| serde_json::from_str::<Value>(&r.body).ok())
                    .flatten()
                    .filter(Value::is_object)
            };
            if let (Some(config), Some(models)) = (fetch(CONFIG_SCHEMA_ID), fetch(MODEL_SCHEMA_ID)) {
                if let Ok(schema) = Self::compile(config, Some(models), SchemaSource::Live) {
                    if let Some(dir) = cache_dir {
                        let _ = schema.save_cache(dir);
                    }
                    return Ok(schema);
                }
            }
        }
        if let Some(dir) = cache_dir {
            let pair = fs::read(dir.join("schema-set.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<SchemaPair>(&bytes).ok());
            if let Some(pair) = pair {
                if let Ok(schema) = Self::compile(pair.config, Some(pair.models), SchemaSource::Cached) {
                    return Ok(schema);
                }
            }
            let read = |file: &str| serde_json::from_slice::<Value>(&fs::read(dir.join(file)).ok()?).ok();
            if let (Some(config), Some(models)) = (read("schema.json"), read("model-schema.json")) {
                if let Ok(schema) = Self::compile(config, Some(models), SchemaSource::Cached) {
                    return Ok(schema);
                }
            }
        }
        Self::bundled()
    }

    /// Saves the already compiled schema and model schema together.
    pub fn save_cache(&self, dir: &Path) -> Result<(), String> {
        let models = self.models.as_ref().ok_or("No model schema to cache.")?;
        let bytes = serde_json::to_vec(&json!({"config":self.config,"models":models})).map_err(|e| e.to_string())?;
        write_private_atomic(&dir.join("schema-set.json"), &bytes).map_err(|e| e.to_string())
    }

    pub fn validate(&self, value: &Value) -> Vec<ValidationIssue> {
        self.validator
            .iter_errors(value)
            .map(|e| ValidationIssue { path: e.instance_path().to_string(), message: e.masked().to_string() })
            .collect()
    }

    /// An older schema may not know a setting already present in a newer runtime's config.
    /// Allow such a value to pass through unchanged while still validating edits strictly.
    pub(super) fn validate_edit(&self, before: &Value, after: &Value) -> Vec<ValidationIssue> {
        use jsonschema::{error::ValidationErrorKind as Kind, ValidationError};
        use std::collections::HashSet;
        type Unknown = (String, String, String);
        fn unchanged_unknown(e: &ValidationError<'_>, before: &Value, after: &Value) -> Vec<Unknown> {
            let fields = match e.kind() {
                Kind::AdditionalProperties { unexpected } | Kind::UnevaluatedProperties { unexpected } => unexpected,
                _ => return vec![],
            };
            let path = e.instance_path().to_string();
            let schema = e.schema_path().to_string();
            fields
                .iter()
                .filter_map(|field| {
                    let field = pointer(&path, field);
                    (before.pointer(&field).is_some() && before.pointer(&field) == after.pointer(&field))
                        .then(|| (path.clone(), schema.clone(), field))
                })
                .collect()
        }
        fn collect(e: &ValidationError<'_>, before: &Value, after: &Value, known: &mut HashSet<Unknown>) {
            known.extend(unchanged_unknown(e, before, after));
            match e.kind() {
                Kind::AnyOf { context } | Kind::OneOfNotValid { context } => {
                    for child in context.iter().flatten() {
                        collect(child, before, after, known);
                    }
                }
                _ => {}
            }
        }
        fn ignorable(e: &ValidationError<'_>, before: &Value, after: &Value, known: &HashSet<Unknown>) -> bool {
            let branch = |errors: &Vec<ValidationError<'static>>| {
                !errors.is_empty() && errors.iter().all(|e| ignorable(e, before, after, known))
            };
            match e.kind() {
                Kind::AdditionalProperties { unexpected } | Kind::UnevaluatedProperties { unexpected } => {
                    let fields = unchanged_unknown(e, before, after);
                    fields.len() == unexpected.len() && fields.iter().all(|field| known.contains(field))
                }
                Kind::AnyOf { context } => context.iter().any(branch),
                Kind::OneOfNotValid { context } => context.iter().filter(|b| branch(b)).count() == 1,
                _ => false,
            }
        }
        let errors: Vec<_> = self.validator.iter_errors(after).collect();
        if errors.is_empty() {
            return vec![];
        }
        let mut known = HashSet::new();
        for error in self.validator.iter_errors(before) {
            collect(&error, before, after, &mut known);
        }
        errors
            .into_iter()
            .filter(|error| !ignorable(error, before, after, &known))
            .map(|e| ValidationIssue { path: e.instance_path().to_string(), message: e.masked().to_string() })
            .collect()
    }

    /// Uses the root config schema, or a schema at a JSON Pointer such as /$defs/Config.AgentEncoded.
    pub fn fields(&self, schema_pointer: &str, value: &Value, label: &str) -> Option<SchemaField> {
        Some(field(&self.config, self.config.pointer(schema_pointer)?, value, label, String::new(), 0))
    }

    pub fn all_settings_fields(&self, config: &Value) -> SchemaField {
        let owned = |key: &str| ["providers", "agents", "$schema", "model", "default_agent"].contains(&key);
        let mut schema = self.config.clone();
        schema["properties"] = Value::Object(
            entries(&schema["properties"]).filter(|(k, _)| !owned(k)).map(|(k, v)| (k.clone(), v.clone())).collect(),
        );
        schema["additionalProperties"] = false.into();
        let value =
            Value::Object(entries(config).filter(|(k, _)| !owned(k)).map(|(k, v)| (k.clone(), v.clone())).collect());
        field(&self.config, &schema, &value, "Configuration", String::new(), 0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    Object,
    Array,
    Choice,
    Boolean,
    String,
    Integer,
    Number,
    Json,
}

pub struct SchemaOption {
    pub label: String,
    pub initial: Value,
}

pub struct SchemaField {
    pub path: String,
    pub label: String,
    pub kind: FieldKind,
    pub value: Value,
    pub allowed_values: Vec<Value>,
    pub description: Option<String>,
    pub sensitive: bool,
    pub children: Vec<SchemaField>,
    pub available_fields: Vec<SchemaOption>,
    pub allow_custom_fields: bool,
    pub alternatives: Vec<SchemaOption>,
    pub selected_alternative: Option<usize>,
    pub new_item: Option<Value>,
}

pub(super) fn sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    ["apikey", "api_key", "api-key", "token", "secret", "password", "authorization", "cookie"]
        .iter()
        .any(|part| lower.contains(part))
}

pub(super) fn sensitive_container_field(key: &str, path: &str) -> bool {
    let Some((parent, _)) = path.rsplit_once('/') else { return false };
    let key = key.to_ascii_lowercase();
    if parent.ends_with("/settings/tls") && matches!(key.as_str(), "key" | "passphrase") {
        return true;
    }
    parent.ends_with("/headers")
        && ["key", "token", "auth", "secret", "password", "subscription"].iter().any(|part| key.contains(part))
}

pub(super) fn pointer(path: &str, key: &str) -> String {
    format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"))
}

fn resolve<'a>(root: &'a Value, mut schema: &'a Value) -> &'a Value {
    for _ in 0..64 {
        match schema["$ref"].as_str() {
            Some(reference) => {
                let Some(next) = reference.strip_prefix('#').and_then(|p| root.pointer(p)) else { return &Value::Null };
                schema = next;
            }
            None => return schema,
        }
    }
    &Value::Null
}

fn schema_type(schema: &Value) -> &str {
    schema["type"].as_str().unwrap_or_else(|| {
        if schema.get("properties").is_some() {
            "object"
        } else if schema.get("items").is_some() {
            "array"
        } else {
            ""
        }
    })
}

fn alternatives(schema: &Value) -> &[Value] {
    schema["anyOf"].as_array().or_else(|| schema["oneOf"].as_array()).map_or(&[], Vec::as_slice)
}

fn matches_branch(root: &Value, schema: &Value, value: &Value) -> bool {
    if let Some(allowed) = schema["enum"].as_array() {
        return allowed.contains(value);
    }
    match schema_type(schema) {
        "object" => {
            value.is_object()
                && entries(&schema["properties"]).all(|(key, prop)| {
                    let Some(v) = value.get(key) else { return true };
                    let prop = resolve(root, prop);
                    prop["enum"].as_array().map_or_else(|| prop.get("const").is_none_or(|c| c == v), |a| a.contains(v))
                })
        }
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "integer" | "number" => value.is_number(),
        _ => false,
    }
}

fn initial(root: &Value, schema: &Value, depth: usize) -> Value {
    if depth > 64 {
        return Value::Null;
    }
    let schema = resolve(root, schema);
    if let Some(v) = schema.get("default").or_else(|| schema["enum"].get(0)).or_else(|| schema.get("const")) {
        return v.clone();
    }
    if let Some(option) = alternatives(schema).first() {
        return initial(root, option, depth + 1);
    }
    match schema_type(schema) {
        "object" => Value::Object(
            schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|k| (k.to_owned(), initial(root, &schema["properties"][k], depth + 1)))
                .collect(),
        ),
        "array" => json!([]),
        "boolean" => false.into(),
        "number" | "integer" => 0.into(),
        "null" => Value::Null,
        _ => "".into(),
    }
}

fn field(root: &Value, schema: &Value, value: &Value, label: &str, path: String, depth: usize) -> SchemaField {
    let sensitive = sensitive_key(label) || sensitive_container_field(label, &path);
    let original = resolve(root, schema);
    let options = alternatives(original);
    let selected = (!options.is_empty())
        .then(|| options.iter().position(|option| matches_branch(root, resolve(root, option), value)).unwrap_or(0));
    let schema = selected.map_or(original, |i| resolve(root, &options[i]));
    let allowed_values = schema["enum"].as_array().cloned().unwrap_or_default();
    let ty = schema_type(schema);
    let kind = if depth >= 64 {
        FieldKind::Json
    } else if schema["enum"].is_array() {
        FieldKind::Choice
    } else if ty == "object" || value.is_object() {
        FieldKind::Object
    } else if ty == "array" || value.is_array() {
        FieldKind::Array
    } else {
        match ty {
            "string" => FieldKind::String,
            "boolean" => FieldKind::Boolean,
            "number" => FieldKind::Number,
            "integer" => FieldKind::Integer,
            _ => FieldKind::Json,
        }
    };
    let mut result = SchemaField {
        label: label.into(),
        path,
        kind,
        value: value.clone(),
        allowed_values: if kind == FieldKind::Boolean { vec![true.into(), false.into()] } else { allowed_values },
        description: original["description"].as_str().or(schema["description"].as_str()).map(str::to_owned),
        sensitive,
        children: vec![],
        available_fields: vec![],
        allow_custom_fields: false,
        alternatives: options
            .iter()
            .map(|option| {
                let option = resolve(root, option);
                let label = if option["enum"].is_array() {
                    option["enum"].to_string()
                } else if let Some(supported) = option["properties"]["supported"]["enum"][0].as_bool() {
                    if supported {
                        "Reasoning supported".into()
                    } else {
                        "Reasoning unsupported".into()
                    }
                } else {
                    let ty = schema_type(option);
                    if ty.is_empty() {
                        "JSON".into()
                    } else {
                        ty.into()
                    }
                };
                SchemaOption { label, initial: initial(root, option, 0) }
            })
            .collect(),
        selected_alternative: selected,
        new_item: None,
    };
    match kind {
        FieldKind::Object => {
            result.children = entries(value)
                .map(|(k, v)| {
                    let sub = schema["properties"].get(k).unwrap_or(&schema["additionalProperties"]);
                    field(root, sub, v, k, pointer(&result.path, k), depth + 1)
                })
                .collect();
            result.available_fields = entries(&schema["properties"])
                .filter(|(k, _)| value.get(*k).is_none())
                .map(|(k, v)| SchemaOption { label: k.clone(), initial: initial(root, v, 0) })
                .collect();
            result.allow_custom_fields = schema["additionalProperties"] != false
                || schema["allOf"].as_array().is_some_and(|a| {
                    a.iter().any(|s| {
                        let s = &resolve(root, s)["additionalProperties"];
                        !s.is_null() && s != false
                    })
                });
        }
        FieldKind::Array => {
            let item = &schema["items"];
            result.children = value
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .map(|(i, v)| {
                    field(
                        root,
                        item,
                        v,
                        &format!("{label} {}", i + 1),
                        pointer(&result.path, &i.to_string()),
                        depth + 1,
                    )
                })
                .collect();
            result.new_item = Some(initial(root, item, 0));
        }
        _ => {}
    }
    result
}

/// Applies the schema editor's field-level delta to the current object.
pub fn apply_schema_delta(before: Option<&Value>, after: Option<&Value>, current: Option<&Value>) -> Option<Value> {
    if before == after {
        return current.cloned();
    }
    if let (Some(before), Some(after)) = (before.and_then(Value::as_object), after.and_then(Value::as_object)) {
        let mut out = current.and_then(Value::as_object).cloned().unwrap_or_default();
        for key in before.keys().chain(after.keys().filter(|key| !before.contains_key(*key))) {
            match apply_schema_delta(before.get(key), after.get(key), out.get(key)) {
                Some(value) => {
                    out.insert(key.clone(), value);
                }
                None => {
                    out.shift_remove(key);
                }
            }
        }
        Some(Value::Object(out))
    } else {
        after.cloned()
    }
}
