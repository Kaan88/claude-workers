use serde_json::{json, Value};

// The OpenCode shell scanner retains redirection in each command resource. Keep
// the scoped denies below the inspection allows so the last match wins.
const INSPECTION_SHELL: &[(&str, &str, &str)] = &[
    ("shell", "git status *", "allow"),
    ("shell", "git diff *", "allow"),
    ("shell", "git log *", "allow"),
    ("shell", "git show *", "allow"),
    ("shell", "git blame *", "allow"),
    ("shell", "git grep *", "allow"),
    ("shell", "git ls-files *", "allow"),
    ("shell", "git rev-parse *", "allow"),
    ("shell", "git branch --show-current", "allow"),
    ("shell", "rg *", "allow"),
    ("shell", "grep *", "allow"),
    ("shell", "ls *", "allow"),
    ("shell", "cat *", "allow"),
    ("shell", "head *", "allow"),
    ("shell", "tail *", "allow"),
    ("shell", "wc *", "allow"),
    ("shell", "pwd", "allow"),
    ("shell", "cargo check *", "allow"),
    ("shell", "cargo test *", "allow"),
    ("shell", "cargo tree *", "allow"),
    ("shell", "cargo metadata *", "allow"),
    ("shell", "npm test *", "allow"),
    ("shell", "node --test *", "allow"),
    ("shell", "git diff *--output*", "deny"),
    ("shell", "git log *--output*", "deny"),
    ("shell", "git show *--output*", "deny"),
    ("shell", "rg *--pre*", "deny"),
    ("shell", "*>*", "deny"),
    ("shell", "cargo test *--target-dir*", "deny"),
    ("shell", "cargo check *--target-dir*", "deny"),
];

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
        let (base, extra, inspection): (&[_], &[_], &[_]) = match self {
            Self::Implementer => {
                (&[("edit", "*", "ask"), ("shell", "*", "ask"), ("subagent", "*", "deny")], &[], INSPECTION_SHELL)
            }
            Self::Reviewer => (RESTRICTED, &[], INSPECTION_SHELL),
            Self::Researcher => {
                (RESTRICTED, &[("webfetch", "https://*", "allow"), ("websearch", "*", "allow")], INSPECTION_SHELL)
            }
            Self::TestRunner => (
                RESTRICTED,
                &[("shell", "cargo check", "ask"), ("shell", "cargo test", "ask"), ("shell", "cargo build", "ask")],
                &[],
            ),
            Self::Custom => return None,
        };
        Some(
            base.iter()
                .chain(extra)
                .chain(inspection)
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
        let inspection = [
            "shell|git status *|allow",
            "shell|git diff *|allow",
            "shell|git log *|allow",
            "shell|git show *|allow",
            "shell|git blame *|allow",
            "shell|git grep *|allow",
            "shell|git ls-files *|allow",
            "shell|git rev-parse *|allow",
            "shell|git branch --show-current|allow",
            "shell|rg *|allow",
            "shell|grep *|allow",
            "shell|ls *|allow",
            "shell|cat *|allow",
            "shell|head *|allow",
            "shell|tail *|allow",
            "shell|wc *|allow",
            "shell|pwd|allow",
            "shell|cargo check *|allow",
            "shell|cargo test *|allow",
            "shell|cargo tree *|allow",
            "shell|cargo metadata *|allow",
            "shell|npm test *|allow",
            "shell|node --test *|allow",
            "shell|git diff *--output*|deny",
            "shell|git log *--output*|deny",
            "shell|git show *--output*|deny",
            "shell|rg *--pre*|deny",
            "shell|*>*|deny",
            "shell|cargo test *--target-dir*|deny",
            "shell|cargo check *--target-dir*|deny",
        ];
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
            (AgentPreset::Implementer, [&["edit|*|ask", "shell|*|ask", "subagent|*|deny"][..], &inspection].concat()),
            (AgentPreset::Reviewer, [&restricted[..], &inspection].concat()),
            (
                AgentPreset::Researcher,
                [&restricted[..], &["webfetch|https://*|allow", "websearch|*|allow"], &inspection].concat(),
            ),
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
