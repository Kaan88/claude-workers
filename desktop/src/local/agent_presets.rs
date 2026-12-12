use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentPreset {
    Implementer,
    Reviewer,
    Researcher,
    TestRunner,
    Custom,
}

impl AgentPreset {
    pub const ALL: [Self; 5] = [Self::Implementer, Self::Reviewer, Self::Researcher, Self::TestRunner, Self::Custom];

    pub fn label(self) -> &'static str {
        match self {
            Self::Implementer => "Implementer",
            Self::Reviewer => "Read-only reviewer",
            Self::Researcher => "Researcher",
            Self::TestRunner => "Test runner (Rust/Cargo)",
            Self::Custom => "Custom",
        }
    }

    pub fn read_only(self) -> bool {
        matches!(self, Self::Reviewer | Self::Researcher)
    }

    pub fn suffix(self) -> &'static str {
        match self {
            Self::Implementer => "-coder",
            Self::Reviewer => "-reviewer",
            Self::Researcher => "-researcher",
            Self::TestRunner => "-tests",
            Self::Custom => "",
        }
    }

    pub fn copy(self) -> (&'static str, &'static str) {
        match self {
            Self::Implementer => ("Implement and verify changes.", "Make the requested change and verify it."),
            Self::Reviewer => {
                ("Review changes for correctness.", "Report correctness findings with file and line references.")
            }
            Self::Researcher => (
                "Research questions using project files and the web.",
                "Read relevant files, consult available web sources, and cite the evidence.",
            ),
            Self::TestRunner => {
                ("Run approved project checks.", "Run the approved checks and report failures with their output.")
            }
            Self::Custom => ("", ""),
        }
    }

    pub fn rules(self) -> Option<Vec<Value>> {
        const GIT: &[(&str, &str, &str)] =
            &[("shell", "git status --short", "allow"), ("shell", "git diff --stat", "allow")];
        const RESTRICTED: &[(&str, &str, &str)] = &[
            ("*", "*", "deny"),
            ("read", "*", "allow"),
            ("read", "*.env", "deny"),
            ("read", "*.env.*", "deny"),
            ("glob", "*", "allow"),
            ("grep", "*", "allow"),
            ("edit", "*", "deny"),
            ("shell", "*", "deny"),
            ("subagent", "*", "deny"),
        ];
        let (base, extra): (&[_], &[_]) = match self {
            Self::Implementer => (&[("edit", "*", "ask"), ("shell", "*", "ask"), ("subagent", "*", "deny")], GIT),
            Self::Reviewer => (RESTRICTED, GIT),
            Self::Researcher => (RESTRICTED, &[("webfetch", "https://*", "allow"), ("websearch", "*", "allow")]),
            Self::TestRunner => (
                RESTRICTED,
                &[("shell", "cargo check", "ask"), ("shell", "cargo test", "ask"), ("shell", "cargo build", "ask")],
            ),
            Self::Custom => return None,
        };
        Some(
            base.iter()
                .chain(extra)
                .map(|(action, resource, effect)| json!({"action":action,"resource":resource,"effect":effect}))
                .collect(),
        )
    }

    pub fn matching(rules: Option<&[Value]>) -> Self {
        Self::ALL.into_iter().find(|preset| preset.rules().as_deref() == rules).unwrap_or(Self::Custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_write_the_proposed_rules_in_order() {
        let git = ["shell|git status --short|allow", "shell|git diff --stat|allow"];
        let restricted = [
            "*|*|deny",
            "read|*|allow",
            "read|*.env|deny",
            "read|*.env.*|deny",
            "glob|*|allow",
            "grep|*|allow",
            "edit|*|deny",
            "shell|*|deny",
            "subagent|*|deny",
        ];
        for (preset, expected) in [
            (AgentPreset::Implementer, [&["edit|*|ask", "shell|*|ask", "subagent|*|deny"][..], &git].concat()),
            (AgentPreset::Reviewer, [&restricted[..], &git].concat()),
            (AgentPreset::Researcher, [&restricted[..], &["webfetch|https://*|allow", "websearch|*|allow"]].concat()),
            (
                AgentPreset::TestRunner,
                [&restricted[..], &["shell|cargo check|ask", "shell|cargo test|ask", "shell|cargo build|ask"]].concat(),
            ),
        ] {
            let rules = preset.rules().unwrap();
            let fields =
                |rule: &Value| ["action", "resource", "effect"].map(|key| rule[key].as_str().unwrap()).join("|");
            assert_eq!(rules.iter().map(fields).collect::<Vec<_>>(), expected, "{preset:?}");
        }
        let cargo = json!({"permissions":AgentPreset::TestRunner.rules()});
        let preview = super::super::permission_preview(&json!({}), &cargo, &json!({}));
        assert!(preview[0].1.contains("cargo check, cargo test, cargo build — blocked (approval unavailable)"));
        assert!(preview[1].1.contains("cargo check, cargo test, cargo build — can run with automatic approval"));
        assert!(preview[2].1.contains("cargo check, cargo test, cargo build — asks first"));
        assert!(AgentPreset::Custom.rules().is_none());
    }
}
