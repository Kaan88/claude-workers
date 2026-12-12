use serde_json::{json, Map, Value};
use std::borrow::Cow;

pub const LEGACY_PERMISSIONS_UNAVAILABLE: &str =
    "This agent uses the older permission format; the preview can’t evaluate it.";

pub fn ordered_permissions(document: &Value) -> Option<Cow<'_, [Value]>> {
    if let Some(current) = document.get("permissions").filter(|v| !v.is_null()) {
        return current.as_array().map(|rules| Cow::Borrowed(rules.as_slice()));
    }
    let legacy = document.get("permission").filter(|v| !v.is_null());
    if let Some(Value::Array(rules)) = legacy {
        return Some(Cow::Borrowed(rules));
    }
    // OpenCode 2.5.1 decodes string shorthand to {"*": effect}, reads objects in
    // Object.entries order, and merges legacy tool flags before flattening rules.
    let mut actions = Map::new();
    if let Some(tools) = document["tools"].as_object().filter(|tools| tools.values().all(Value::is_boolean)) {
        for (action, value) in object_entries(tools) {
            let action = if matches!(action.as_str(), "write" | "patch") { "edit" } else { action };
            actions.insert(action.into(), json!(if *value == true { "allow" } else { "deny" }));
        }
    }
    match legacy {
        Some(Value::String(effect)) => {
            actions.insert("*".into(), json!(effect));
        }
        Some(Value::Object(permissions)) => {
            for (action, rule) in object_entries(permissions) {
                actions.insert(action.clone(), rule.clone());
            }
        }
        Some(_) => return None,
        None => {}
    }
    let mut rules = Vec::new();
    for (action, rule) in actions {
        let action = match action.as_str() {
            "write" | "patch" | "apply_patch" => "edit",
            "task" => "subagent",
            "bash" => "shell",
            "experimental_image_generate" => "generate_image",
            "experimental_video_generate" => "generate_video",
            action => action,
        };
        match rule {
            Value::String(effect) if valid_effect(&effect) => {
                rules.push(json!({"action":action,"resource":"*","effect":effect}))
            }
            Value::Object(patterns) if !matches!(action, "question" | "websearch" | "doom_loop") => {
                for (resource, effect) in object_entries(&patterns) {
                    if !effect.as_str().is_some_and(valid_effect) {
                        return None;
                    }
                    rules.push(json!({"action":action,"resource":resource,"effect":effect}));
                }
            }
            _ => return None,
        }
    }
    Some(Cow::Owned(rules))
}

fn valid_effect(effect: &str) -> bool {
    matches!(effect, "allow" | "ask" | "deny")
}

fn object_entries(map: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut entries: Vec<_> = map.iter().collect();
    // JS enumerates canonical array-index keys first, then preserves insertion order.
    entries.sort_by_key(|(key, _)| {
        key.parse::<u32>().ok().filter(|index| index.to_string() == key.as_str()).unwrap_or(u32::MAX)
    });
    entries
}

/// The bridge checks only the last global edit and shell rules on the effective agent.
pub fn bridge_guarded_agent(agent: &Value) -> bool {
    let Some(rules) = ordered_permissions(agent) else { return false };
    ["edit", "shell"].into_iter().all(|action| {
        rules
            .iter()
            .rfind(|r| (r["action"] == action || r["action"] == "*") && r["resource"] == "*")
            .is_some_and(|r| r["effect"] != "allow")
    })
}

pub fn worker_declines_edits(worker: &Value, allow_edits: bool) -> bool {
    worker["readOnly"] == true && allow_edits
}

#[derive(Clone, Copy)]
enum Context {
    ReadOnly,
    Edit,
    OpenCode,
}

fn outcome(effect: &str, context: Context) -> &'static str {
    match (effect, context) {
        ("allow", _) => "runs automatically",
        ("ask", Context::Edit) => "can run with automatic approval",
        ("deny", _) => "blocked",
        ("ask", Context::ReadOnly) => "blocked (approval unavailable)",
        ("ask", Context::OpenCode) => "asks first",
        _ => "depends on project",
    }
}

fn wildcard(pattern: &str, value: &str) -> bool {
    const STAR: u16 = b'*' as u16;
    const QUESTION: u16 = b'?' as u16;
    fn canonical(unit: u16) -> u16 {
        if unit == b'\\' as u16 {
            return b'/' as u16;
        }
        let Some(character) = char::from_u32(u32::from(unit)) else { return unit };
        let mut upper = character.to_uppercase();
        let folded = upper.next().unwrap() as u32;
        // JavaScript RegExp /i without /u folds individual UTF-16 units and
        // preserves a unit if uppercase expands it or crosses into ASCII.
        if upper.next().is_some() || folded > u16::MAX.into() || (unit > 127 && folded <= 127) {
            unit
        } else {
            folded as u16
        }
    }
    fn matches(pattern: &[u16], value: &[u16]) -> bool {
        let (mut p, mut v) = (0, 0);
        let mut star = None;
        while v < value.len() {
            match pattern.get(p) {
                Some(&STAR) => {
                    p += 1;
                    star = Some((p, v));
                }
                Some(&unit) if unit == QUESTION || unit == value[v] => {
                    p += 1;
                    v += 1;
                }
                _ => {
                    let Some((after, consumed)) = star else { return false };
                    (p, v) = (after, consumed + 1);
                    star = Some((p, v));
                }
            }
        }
        pattern[p..].iter().all(|unit| *unit == STAR)
    }
    if matches!(pattern, "*" | "**") {
        return true;
    }
    let pattern: Vec<_> = pattern.encode_utf16().map(canonical).collect();
    let value: Vec<_> = value.encode_utf16().map(canonical).collect();
    matches(&pattern, &value) || pattern.strip_suffix(&[b' ' as u16, STAR]).is_some_and(|bare| matches(bare, &value))
}

pub(super) fn effective_agent_permissions(config: &Value, agent: &Value) -> Option<Value> {
    let mut rules = ordered_permissions(config)?.into_owned();
    rules.extend_from_slice(&ordered_permissions(agent)?);
    Some(json!({"permissions":rules}))
}

pub fn permission_preview(config: &Value, agent: &Value, worker: &Value) -> Vec<(&'static str, String)> {
    let Some(effective) = effective_agent_permissions(config, agent) else {
        return vec![("Permissions unavailable", LEGACY_PERMISSIONS_UNAVAILABLE.into())];
    };
    let rules = effective["permissions"].as_array().unwrap();
    let describe = |context| {
        let mut groups: Vec<(&str, Vec<String>)> = Vec::new();
        let mut append = |state, label| {
            if let Some((_, labels)) = groups.iter_mut().find(|(key, _)| *key == state) {
                labels.push(label);
            } else {
                groups.push((state, vec![label]));
            }
        };
        for (action, label) in [
            ("read", "Read"),
            ("glob", "Find files"),
            ("grep", "Search"),
            ("edit", "Edits"),
            ("shell", "Shell"),
            ("subagent", "Delegation"),
            ("webfetch", "Web fetch"),
            ("websearch", "Web search"),
        ] {
            let global = rules.iter().rfind(|r| {
                wildcard(super::config::text(&r["action"]), action)
                    && matches!(super::config::text(&r["resource"]), "*" | "**")
            });
            let baseline = global.map_or("", |r| super::config::text(&r["effect"]));
            let baseline_state = outcome(baseline, context);
            append(baseline_state, label.into());
            for (index, rule) in rules.iter().enumerate() {
                let resource = super::config::text(&rule["resource"]);
                if resource.is_empty()
                    || matches!(resource, "*" | "**")
                    || !wildcard(super::config::text(&rule["action"]), action)
                {
                    continue;
                }
                let shadowed = rules[index + 1..].iter().any(|later| {
                    let later_resource = super::config::text(&later["resource"]);
                    wildcard(super::config::text(&later["action"]), action)
                        && (matches!(later_resource, "*" | "**") || later_resource == resource)
                });
                let state = outcome(super::config::text(&rule["effect"]), context);
                // A scoped shell deny can carve an exception out of an earlier scoped allow,
                // even when the default for other shell commands is already deny.
                let denies_after_allow = action == "shell"
                    && rule["effect"] == "deny"
                    && rules[..index].iter().any(|earlier| {
                        earlier["effect"] == "allow"
                            && wildcard(super::config::text(&earlier["action"]), action)
                            && !matches!(super::config::text(&earlier["resource"]), "*" | "**")
                    });
                if !shadowed && (state != baseline_state || denies_after_allow) {
                    let label = if action == "shell" { resource.into() } else { format!("{label} {resource}") };
                    append(state, label);
                }
            }
        }
        let unfamiliar = rules.iter().any(|rule| {
            let action = super::config::text(&rule["action"]);
            !matches!(action, "*" | "read" | "glob" | "grep" | "edit" | "shell" | "subagent" | "webfetch" | "websearch")
        });
        if unfamiliar {
            append("depends on project", "Other actions in exact rules".into());
        }
        groups
            .into_iter()
            .map(|(state, labels)| format!("{} — {state}", labels.join(", ")))
            .collect::<Vec<_>>()
            .join(". ")
    };
    vec![
        (
            "Read-only worker job",
            if bridge_guarded_agent(&effective) {
                describe(Context::ReadOnly)
            } else {
                "Bridge declines before launch. Effective global edit and shell rules must require approval or block."
                    .into()
            },
        ),
        (
            "Edit worker job",
            if worker_declines_edits(worker, true) {
                "Worker declines before launch. It accepts only read-only jobs.".into()
            } else {
                describe(Context::Edit)
            },
        ),
        ("Inside OpenCode", describe(Context::OpenCode)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::config::text;
    use crate::local::AgentPreset;

    #[test]
    fn matcher_conforms_to_opencode_2_5_1() {
        for (pattern, value, expected) in [
            ("git status *", "git status", true),
            ("git status *", "GIT STATUS --short", true),
            ("git status *", "git statuses", false),
            ("docs/*", r"Docs\A.md", true),
            (r"Docs\*.MD", "docs/a.md", true),
            ("READ", "read", true),
            ("x[1]+.$", "X[1]+.$", true),
            ("x[1]", "x1", false),
            ("a?b", "a\nb", true),
            ("?", "😺", false),
            ("??", "😺", true),
            ("k", "K", false),
            ("Ä", "ä", true),
            ("a", "a\n", false),
        ] {
            assert_eq!(wildcard(pattern, value), expected, "{pattern:?} / {value:?}");
        }
    }

    #[test]
    fn reviewer_preview_allows_inspection_and_blocks_output_flags_and_other_commands() {
        let agent = json!({"permissions": AgentPreset::Reviewer.rules()});
        assert!(bridge_guarded_agent(&agent));
        let rules = ordered_permissions(&agent).unwrap();
        for (command, expected) in [
            ("git log -5", "runs automatically"),
            ("cargo test", "runs automatically"),
            ("git diff --output=x", "blocked"),
            ("rm -rf x", "blocked"),
            ("rg pattern --pre=program", "blocked"),
            ("git status > out.txt", "blocked"),
            ("cargo test --target-dir other", "blocked"),
        ] {
            let rule = rules
                .iter()
                .rfind(|rule| wildcard(text(&rule["action"]), "shell") && wildcard(text(&rule["resource"]), command))
                .unwrap();
            assert_eq!(outcome(text(&rule["effect"]), Context::ReadOnly), expected, "{command}");
        }

        let preview = permission_preview(&Value::Null, &agent, &json!({"readOnly": true}));
        let (label, read_only) = &preview[0];
        assert_eq!(*label, "Read-only worker job");
        let (allowed, blocked) = read_only.split_once(" — runs automatically. ").unwrap();
        assert!(allowed.contains("git log *") && allowed.contains("cargo test *"));
        assert!(blocked.contains("Shell") && blocked.contains("git diff *--output*") && blocked.contains("*>*"));
        assert!(blocked.ends_with(" — blocked"));
    }
}
