use serde_json::Value;

pub fn ordered_permissions(config: &Value) -> &[Value] {
    config
        .get("permissions")
        .filter(|v| !v.is_null())
        .or_else(|| config.get("permission"))
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// The bridge checks only the last global edit and shell rules on the effective agent.
pub fn bridge_guarded_agent(agent: &Value) -> bool {
    ["edit", "shell"].into_iter().all(|action| {
        ordered_permissions(agent)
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
        ("allow", _) | ("ask", Context::Edit) => "runs automatically",
        ("deny", _) => "blocked",
        ("ask", Context::ReadOnly) => "blocked (approval unavailable)",
        ("ask", Context::OpenCode) => "asks first",
        _ => "depends on project",
    }
}

fn wildcard(pattern: &str, value: &str) -> bool {
    if matches!(pattern, "*" | "**") {
        return true;
    }
    if !pattern.contains(['*', '?']) {
        return pattern == value;
    }
    let mut expression = String::from(r"\A");
    for c in pattern.chars() {
        match c {
            '*' => expression.push_str(".*"),
            '?' => expression.push('.'),
            _ => expression.push_str(&regex::escape(&c.to_string())),
        }
    }
    expression.push_str(r"\z");
    regex::Regex::new(&expression).is_ok_and(|pattern| pattern.is_match(value))
}

pub(super) fn effective_agent_permissions(config: &Value, agent: &Value) -> Value {
    let mut rules = ordered_permissions(config).to_vec();
    rules.extend_from_slice(ordered_permissions(agent));
    serde_json::json!({"permissions":rules})
}

pub fn permission_preview(config: &Value, agent: &Value, worker: &Value) -> Vec<(&'static str, String)> {
    let effective = effective_agent_permissions(config, agent);
    let rules = ordered_permissions(&effective);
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
            append(outcome(baseline, context), label.into());
            for (index, rule) in rules.iter().enumerate() {
                let resource = super::config::text(&rule["resource"]);
                if resource.is_empty()
                    || matches!(resource, "*" | "**")
                    || !wildcard(super::config::text(&rule["action"]), action)
                {
                    continue;
                }
                let shadowed = rules[index + 1..].iter().any(|later| {
                    wildcard(super::config::text(&later["action"]), action)
                        && wildcard(super::config::text(&later["resource"]), resource)
                });
                let state = outcome(super::config::text(&rule["effect"]), context);
                if !shadowed && state != outcome(baseline, context) {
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
