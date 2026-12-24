//! Optional client-facing Claude model names. Never add these to backend discovery.
use crate::{
    config::{valid_model_name, ClaudeAccount, Config},
    keys::Identity,
    run::Backend,
};
use std::{
    collections::{BTreeMap, HashSet},
    sync::RwLock,
};

type Patterns = BTreeMap<String, String>;
pub(crate) const PREFIX: &str = "claude-names:";
pub(crate) const HELP: &str = "Claude model names for this account. Use cc-{model} for cc-opus, {model}-work for opus-work, or off. Apply saves immediately. Refresh your client's models afterward.";

pub(crate) fn validate(value: &str) -> Result<(), String> {
    if value == "off" {
        return Ok(());
    }
    let example = value.replace("{model}", "opus");
    if value.len() > 32 || value.matches("{model}").count() != 1 || example == "opus" || !valid_model_name(&example) {
        return Err(
            "Use one {model} with a prefix or suffix, e.g. cc-{model} or {model}-work (32 characters maximum), or off"
                .into(),
        );
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct Names(RwLock<Patterns>);
fn path(c: &Config) -> std::path::PathBuf {
    c.state_dir.join("claude-model-names.json")
}
impl Names {
    pub fn load(c: &Config) -> Self {
        let mut patterns: Patterns = match std::fs::read(path(c)) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                eprintln!("Invalid claude-model-names.json; account aliases disabled");
                Patterns::new()
            }),
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!("Cannot read claude-model-names.json: {e}");
                }
                Patterns::new()
            }
        };
        patterns
            .retain(|name, v| c.claude_accounts.iter().any(|a| a.name == *name) && validate(v).is_ok() && v != "off");
        Self(RwLock::new(patterns))
    }
    pub fn view(&self, c: &Config) -> Patterns {
        let map = self.0.read().unwrap_or_else(|e| e.into_inner());
        c.claude_accounts
            .iter()
            .map(|a| (a.name.clone(), map.get(&a.name).cloned().unwrap_or_else(|| "off".into())))
            .collect()
    }
    pub fn set(&self, c: &Config, name: &str, old: &str, value: &str) -> Result<(), String> {
        validate(value)?;
        if !c.claude_accounts.iter().any(|a| a.name == name) {
            return Err("Unknown Claude account".into());
        }
        let mut current = self.0.write().unwrap_or_else(|e| e.into_inner());
        if current.get(name).map_or("off", String::as_str) != old {
            return Err("Account names changed; refresh and try again".into());
        }
        let mut next = current.clone();
        next.remove(name);
        if value != "off" {
            if next.values().any(|v| v == value) {
                return Err("Another account already uses this pattern".into());
            }
            next.insert(name.into(), value.into());
            expand(c, &next, None, true)?;
        }
        let bytes = serde_json::to_vec_pretty(&next).map_err(|e| e.to_string())?;
        crate::keys::write_mine(&path(c), &bytes).map_err(|e| format!("Cannot save Claude model names: {e}"))?;
        *current = next;
        Ok(())
    }
    pub fn aliases<'a>(&self, c: &'a Config, key: &Identity) -> Aliases<'a> {
        let patterns = self.0.read().unwrap_or_else(|e| e.into_inner());
        if patterns.is_empty() {
            return Aliases::new();
        }
        expand(c, &patterns, Some(key), false).unwrap_or_default()
    }
}

pub(crate) type Aliases<'a> = BTreeMap<String, (&'a str, &'a ClaudeAccount)>;
// Check collisions globally, even for accounts the caller cannot see. A discovery
// refresh can introduce a real model after a pattern was saved: never shadow it.
fn expand<'a>(c: &'a Config, patterns: &Patterns, key: Option<&Identity>, strict: bool) -> Result<Aliases<'a>, String> {
    let mut seen: HashSet<String> = c.models.iter().cloned().collect();
    let mut aliases = Aliases::new();
    for account in &c.claude_accounts {
        let Some(pattern) = patterns.get(&account.name) else { continue };
        for base in &c.models {
            if Backend::of(c, base) != Backend::Claude {
                continue;
            }
            let id = pattern.replace("{model}", base);
            if !valid_model_name(&id) || !seen.insert(id.clone()) {
                if strict {
                    return Err(format!("Invalid or conflicting model name: {id}"));
                }
                aliases.remove(&id);
                continue;
            }
            if key.is_none_or(|k| account.allows(k.id.as_deref()) && k.allows_model(base)) {
                aliases.insert(id, (base, account));
            }
        }
    }
    Ok(aliases)
}
