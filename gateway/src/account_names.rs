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

/// What the file holds, also for accounts that are not configured now: they may come back.
#[derive(Default)]
struct Saved {
    patterns: Patterns,
    /// The file is there and could not be read. It is not written over until it can be.
    unread: bool,
}

#[derive(Default)]
pub(crate) struct Names(RwLock<Saved>);

fn read(c: &Config) -> Result<Patterns, String> {
    match std::fs::read(path(c)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "claude-model-names.json is damaged".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Patterns::new()),
        Err(e) => Err(format!("claude-model-names.json cannot be read: {e}")),
    }
}

/// The patterns in use: valid ones, of accounts that are configured.
fn active(c: &Config, saved: &Patterns) -> Patterns {
    let used = |name: &str, v: &str| c.claude_accounts.iter().any(|a| a.name == name) && v != "off";
    saved
        .iter()
        .filter(|(name, v)| used(name, v) && validate(v).is_ok())
        .map(|(name, v)| (name.clone(), v.clone()))
        .collect()
}

fn path(c: &Config) -> std::path::PathBuf {
    c.state_dir.join("claude-model-names.json")
}
impl Names {
    pub fn load(c: &Config) -> Self {
        let saved = read(c).map(|patterns| Saved { patterns, unread: false }).unwrap_or_else(|why| {
            eprintln!("{why}; account aliases disabled");
            Saved { unread: true, ..Saved::default() }
        });
        Self(RwLock::new(saved))
    }
    pub fn view(&self, c: &Config) -> Patterns {
        let map = active(c, &self.0.read().unwrap_or_else(|e| e.into_inner()).patterns);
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
        if current.unread {
            let patterns = read(c).map_err(|why| format!("{why}. Repair or remove it, then try again"))?;
            *current = Saved { patterns, unread: false };
        }
        if active(c, &current.patterns).get(name).map_or("off", String::as_str) != old {
            return Err("Account names changed; refresh and try again".into());
        }
        let mut next = current.patterns.clone();
        next.remove(name);
        if value != "off" {
            if let Some((other, _)) = next.iter().find(|(_, v)| *v == value) {
                return Err(format!("The account {other} already uses this pattern"));
            }
            // Only the new names are judged: a name of another account that a model found since
            // then has taken must not stand in the way of this change.
            let mut taken: HashSet<String> = c.models.iter().cloned().collect();
            taken.extend(active(c, &next).values().flat_map(|pattern| ids(c, pattern)).map(|(id, _)| id));
            if let Some((id, _)) = ids(c, value).find(|(id, _)| !valid_model_name(id) || taken.contains(id)) {
                return Err(format!("Invalid or conflicting model name: {id}"));
            }
            next.insert(name.into(), value.into());
        }
        let bytes = serde_json::to_vec_pretty(&next).map_err(|e| e.to_string())?;
        crate::keys::write_mine(&path(c), &bytes).map_err(|e| format!("Cannot save Claude model names: {e}"))?;
        current.patterns = next;
        Ok(())
    }
    pub fn aliases<'a>(&self, c: &'a Config, key: &Identity) -> Aliases<'a> {
        let patterns = active(c, &self.0.read().unwrap_or_else(|e| e.into_inner()).patterns);
        if patterns.is_empty() {
            return Aliases::new();
        }
        expand(c, &patterns, key)
    }
}

pub(crate) type Aliases<'a> = BTreeMap<String, (&'a str, &'a ClaudeAccount)>;

/// The names a pattern makes, each with the model it stands for.
fn ids<'a>(c: &'a Config, pattern: &str) -> impl Iterator<Item = (String, &'a str)> {
    let pattern = pattern.to_owned();
    let claude = c.models.iter().filter(|base| Backend::of(c, base) == Backend::Claude);
    claude.map(move |base| (pattern.replace("{model}", base), base.as_str()))
}

// Check collisions globally, even for accounts the caller cannot see. A discovery
// refresh can introduce a real model after a pattern was saved: never shadow it.
fn expand<'a>(c: &'a Config, patterns: &Patterns, key: &Identity) -> Aliases<'a> {
    let mut seen: HashSet<String> = c.models.iter().cloned().collect();
    let mut aliases = Aliases::new();
    for account in &c.claude_accounts {
        let Some(pattern) = patterns.get(&account.name) else { continue };
        for (id, base) in ids(c, pattern) {
            if !valid_model_name(&id) || !seen.insert(id.clone()) {
                aliases.remove(&id);
                continue;
            }
            if account.allows(key.id.as_deref()) && key.allows_model(base) {
                aliases.insert(id, (base, account));
            }
        }
    }
    aliases
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real model found later takes a name of account a. That name is gone, and b's can still be
    /// changed, but not to one that a uses.
    #[test]
    fn a_model_found_later_does_not_block_another_accounts_names() {
        let dir = std::env::temp_dir().join(format!("names-{}", crate::secret::random_hex(6).unwrap()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut c = crate::state::tests::config();
        c.state_dir = dir.clone();
        for name in ["a", "b"] {
            c.claude_accounts.push(ClaudeAccount { name: name.into(), keys: vec![], dir: dir.join(name) });
        }
        c.models = vec!["opus".into(), "haiku".into()];
        let names = Names::load(&c);
        names.set(&c, "a", "off", "claude-{model}").unwrap();
        c.models.push("claude-opus".into());
        names.set(&c, "b", "off", "{model}-b").unwrap();
        assert!(names.set(&c, "b", "{model}-b", "claude-{model}").unwrap_err().contains("already uses"));
        assert!(names.set(&c, "a", "claude-{model}", "claude-{model}").unwrap_err().contains("conflicting"));
        c.models.push("haiku-c".into());
        assert!(names.set(&c, "b", "{model}-b", "{model}-c").unwrap_err().contains("haiku-c"));
        assert_eq!(names.view(&c)["b"], "{model}-b");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
