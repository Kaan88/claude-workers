use super::agent_presets::{INSPECTION_SHELL, INSPECTION_WRITE_VARIANTS};
use super::config::text;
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

struct InspectionSummary {
    write_effect: Option<&'static str>,
}

fn inspection_summary(rules: &[Value]) -> Option<InspectionSummary> {
    let shell_rule = |pattern: &str| {
        rules
            .iter()
            .enumerate()
            .rev()
            .find(|(_, rule)| {
                let resource = text(&rule["resource"]);
                (resource == pattern || matches!(resource, "*" | "**")) && wildcard(text(&rule["action"]), "shell")
            })
            .filter(|(_, rule)| rule["resource"] == pattern)
    };
    let last_allow = INSPECTION_SHELL.iter().try_fold(0, |last, pattern| {
        shell_rule(pattern).filter(|(_, rule)| rule["effect"] == "allow").map(|(index, _)| last.max(index))
    })?;
    let write_effect = ["ask", "deny"].into_iter().find(|effect| {
        INSPECTION_WRITE_VARIANTS.iter().all(|pattern| {
            shell_rule(pattern).is_some_and(|(index, rule)| index > last_allow && rule["effect"] == *effect)
        })
    });
    Some(InspectionSummary { write_effect })
}

pub fn permission_preview(config: &Value, agent: &Value, worker: &Value) -> Vec<(&'static str, String)> {
    let Some(effective) = effective_agent_permissions(config, agent) else {
        return vec![("Permissions unavailable", LEGACY_PERMISSIONS_UNAVAILABLE.into())];
    };
    let rules = effective["permissions"].as_array().unwrap();
    let inspection = inspection_summary(rules);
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
            let shell_summary = inspection.as_ref().filter(|_| action == "shell");
            let global = rules
                .iter()
                .rfind(|r| wildcard(text(&r["action"]), action) && matches!(text(&r["resource"]), "*" | "**"));
            let baseline_state = outcome(global.map_or("", |r| text(&r["effect"])), context);
            if let Some(summary) = shell_summary {
                append(
                    outcome("allow", context),
                    "Common inspection commands (git status/diff/log/show, rg, cat, ls, cargo check/test, npm test…)"
                        .into(),
                );
                if let Some(effect) = summary.write_effect {
                    append(outcome(effect, context), "their write variants (--output, --pre, >, --target-dir)".into());
                }
                append(baseline_state, "Other shell commands".into());
            } else {
                append(baseline_state, label.into());
            }
            for (index, rule) in rules.iter().enumerate() {
                let resource = text(&rule["resource"]);
                if resource.is_empty()
                    || matches!(resource, "*" | "**")
                    || !wildcard(text(&rule["action"]), action)
                    || shell_summary.is_some_and(|summary| {
                        INSPECTION_SHELL.contains(&resource)
                            || (summary.write_effect.is_some() && INSPECTION_WRITE_VARIANTS.contains(&resource))
                    })
                {
                    continue;
                }
                let shadowed = rules[index + 1..].iter().any(|later| {
                    let later_resource = text(&later["resource"]);
                    wildcard(text(&later["action"]), action)
                        && (matches!(later_resource, "*" | "**") || later_resource == resource)
                });
                let state = outcome(text(&rule["effect"]), context);
                // Keep individual shell overrides visible even if they restore the default effect.
                if !shadowed && (state != baseline_state || action == "shell") {
                    let label = if action == "shell" { resource.into() } else { format!("{label} {resource}") };
                    append(state, label);
                }
            }
        }
        let unfamiliar = rules.iter().any(|rule| {
            let action = text(&rule["action"]);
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
        assert!(allowed.contains(
            "Common inspection commands (git status/diff/log/show, rg, cat, ls, cargo check/test, npm test…)"
        ));
        assert!(blocked.contains("Other shell commands"));
        assert!(blocked.contains("their write variants (--output, --pre, >, --target-dir)"));
        assert!(blocked.ends_with(" — blocked"));
        assert!(!read_only.contains("git log *") && !read_only.contains("git diff *--output*"));
    }

    #[test]
    fn implementer_redirects_follow_each_contexts_shell_approval() {
        let agent = json!({"permissions": AgentPreset::Implementer.rules()});
        let rules = ordered_permissions(&agent).unwrap();
        let rule = rules
            .iter()
            .rfind(|rule| {
                wildcard(text(&rule["action"]), "shell") && wildcard(text(&rule["resource"]), "cargo build 2>&1")
            })
            .unwrap();
        assert_eq!(rule["resource"], "*>*");
        assert_eq!(outcome(text(&rule["effect"]), Context::ReadOnly), "blocked (approval unavailable)");
        assert_eq!(outcome(text(&rule["effect"]), Context::Edit), "can run with automatic approval");
        assert_eq!(outcome(text(&rule["effect"]), Context::OpenCode), "asks first");
        let preview = permission_preview(&Value::Null, &agent, &Value::Null);
        let variants = "their write variants (--output, --pre, >, --target-dir), Other shell commands";
        for (i, effect) in
            ["blocked (approval unavailable)", "can run with automatic approval", "asks first"].into_iter().enumerate()
        {
            assert!(preview[i].1.contains(&format!("{variants} — {effect}")));
        }
    }

    #[test]
    fn inspection_summary_preserves_extra_rules_and_expands_incomplete_groups() {
        let mut rules = AgentPreset::Reviewer.rules().unwrap();
        rules.push(json!({"action":"shell","resource":"git version","effect":"deny"}));
        let preview = |rules: &[Value]| {
            permission_preview(&Value::Null, &json!({"permissions": rules}), &Value::Null)[0].1.clone()
        };
        let extra = preview(&rules);
        assert!(extra.contains("Common inspection commands") && extra.contains("git version"));
        rules.retain(|rule| rule["resource"] != "git diff *--output*");
        let incomplete_writes = preview(&rules);
        assert!(incomplete_writes.contains("Common inspection commands"));
        assert!(!incomplete_writes.contains("their write variants"));
        assert!(incomplete_writes.contains("git log *--output*"));
        rules.push(json!({"action":"shell","resource":"git status *","effect":"deny"}));
        let incomplete_allows = preview(&rules);
        assert!(!incomplete_allows.contains("Common inspection commands"));
        assert!(incomplete_allows.contains("git diff *") && incomplete_allows.contains("git status *"));
    }
}
