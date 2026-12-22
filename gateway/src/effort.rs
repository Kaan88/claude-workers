//! One policy for the HTTP catalog and the three request formats.
use crate::{
    config::Config,
    openai::{ChatRequest, Refusal, Thinking},
    run::Backend,
};
use serde_json::Value;

// Only these canonical tokens can enter a CLI argument, log line or HTTP header.
pub const LEVELS: [&str; 9] = ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "persistent"];

#[derive(Debug, Clone, Copy, Default)]
pub struct Profile {
    pub default: Option<&'static str>,
    supported: u16,
    pub thinking: bool,
    requires_thinking: bool,
}

impl Profile {
    fn new(default: Option<&str>, levels: &[&str]) -> Self {
        let mut p = Self::default();
        for (i, level) in LEVELS.iter().enumerate() {
            if levels.contains(level) {
                p.supported |= 1 << i;
                p.thinking |= *level != "none";
                if default == Some(*level) {
                    p.default = Some(level);
                }
            }
        }
        p
    }

    pub fn levels(self) -> Vec<&'static str> {
        LEVELS.iter().enumerate().filter_map(|(i, &l)| (self.supported & (1 << i) != 0).then_some(l)).collect()
    }

    // `codex debug models`, the same catalog used to launch the locked-down CLI.
    pub fn codex(entry: &Value) -> Self {
        let levels: Vec<_> = entry["supported_reasoning_levels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v["effort"].as_str().or_else(|| v.as_str()))
            .collect();
        let mut p = Self::new(entry["default_reasoning_level"].as_str(), &levels);
        p.requires_thinking = !levels.is_empty() && !levels.contains(&"none");
        p
    }

    fn nearest(self, asked: &str) -> Option<&'static str> {
        let rank = LEVELS.iter().position(|&s| s == asked)?;
        // Prefer the cheaper level on ties; never round an enabled level to off.
        LEVELS
            .iter()
            .enumerate()
            .skip(1)
            .filter(|(i, _)| self.supported & (1 << i) != 0)
            .min_by_key(|(i, _)| i.abs_diff(rank))
            .map(|(_, &s)| s)
    }
}

pub fn profile(config: &Config, id: &str) -> Profile {
    let upstream = config.upstream_models.get(id).map_or(id, String::as_str);
    match Backend::of(config, id) {
        Backend::Codex => config.model_limits.get(id).map(|l| l.effort).unwrap_or_default(),
        Backend::Agy => {
            // `agy models` 1.6.1 exposes variants, but no default for a bare family.
            // The output order is not a default. A suffixed model selects that variant.
            let (family, suffix) = upstream
                .rsplit_once('-')
                .filter(|(_, s)| crate::agy::EFFORTS.contains(s))
                .map_or((upstream, None), |(name, s)| (name, Some(s)));
            let levels: &[&str] = match family {
                "gemini-4-neon" | "gemini-4-hydrogen" | "gemini-helium" => &LEVELS[2..=5],
                "gemini-4-carbon" | "claude-opus-5-5" | "claude-sonnet-5-5" => &LEVELS[2..=4],
                _ => return Profile::default(),
            };
            Profile::new(suffix, levels)
        }
        Backend::Claude => {
            let base = upstream.trim_end_matches("[1m]");
            let resolved = config.claude_aliases.get(base).map_or(base, String::as_str);
            claude(resolved.trim_end_matches("[1m]"))
        }
    }
}

// https://platform.claude.com/docs/en/build-with-claude/effort
// With catalog discovery disabled use the family fallback for built-in aliases.
fn claude(id: &str) -> Profile {
    let all = &crate::config::EFFORTS;
    match id {
        "claude-opus-5-5" | "claude-opus-5-6" | "claude-sonnet-5-6" => {
            Profile { requires_thinking: true, ..Profile::new(Some("medium"), all) }
        }
        "claude-haiku-5-5" | "haiku" => Profile::new(Some("medium"), all),
        "opus" | "sonnet" | "fable" | "claude-opus-4-7" | "claude-opus-4-8" | "claude-opus-5" | "claude-sonnet-5"
        | "claude-sonnet-5-5" | "claude-fable-5" | "claude-fable-5-1" | "claude-fable-5-2" | "claude-mythos-5"
        | "claude-mythos-5-1" | "claude-mythos-5-2" => Profile::new(Some("high"), all),
        "claude-opus-4-6" | "claude-sonnet-4-6" | "claude-mythos-preview" => {
            Profile::new(Some("high"), &["low", "medium", "high", "max"])
        }
        "claude-opus-4-5" | "claude-opus-4-5-20251101" => Profile::new(Some("high"), &all[..3]),
        "claude-haiku-4-5" | "claude-haiku-4-5-20251001" | "claude-sonnet-4-5" | "claude-sonnet-4-5-20250929" => {
            Profile { thinking: true, ..Profile::default() }
        }
        _ => Profile::default(),
    }
}

/// Resolve before session matching so the session fingerprint includes the effective settings.
pub fn resolve(config: &Config, req: &mut ChatRequest) -> Result<(), Refusal> {
    let p = profile(config, &req.model);
    let backend = Backend::of(config, &req.model);
    if req.thinking == Some(Thinking::Off) || req.effort.as_deref() == Some("none") {
        if p.requires_thinking {
            return Err(Refusal::BadEffort);
        }
        req.thinking = Some(Thinking::Off);
        req.effort = (backend != Backend::Claude).then(|| "none".into());
        return Ok(());
    }
    let Some(asked) = req.effort.as_deref() else {
        req.effort = p.default.map(str::to_owned);
        return Ok(());
    };
    let allowed = match backend {
        Backend::Claude => &crate::config::EFFORTS[..],
        Backend::Agy => &crate::agy::EFFORTS[..],
        Backend::Codex => &LEVELS[..],
    };
    let used = if p.supported != 0 {
        p.nearest(asked).ok_or(Refusal::BadEffort)?
    } else if p.thinking {
        // Older thinking models have budgets but no effort parameter.
        return Err(Refusal::BadEffort);
    } else if allowed.contains(&asked) {
        asked
    } else {
        return Err(Refusal::BadEffort);
    };
    if used != asked {
        crate::log::line(format_args!("debug effort model={} asked={asked} used={used}", req.model));
        req.effort = Some(used.into());
    }
    Ok(())
}

pub fn used(req: &ChatRequest) -> &str {
    if req.thinking == Some(Thinking::Off) {
        "none"
    } else {
        req.effort.as_deref().unwrap_or("default")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_and_collisions_follow_the_current_upstream() {
        let mut c = crate::state::tests::config();
        c.claude_aliases.insert("sonnet".into(), "claude-sonnet-5-5".into());
        assert_eq!(profile(&c, "sonnet").default, Some("high"));
        c.claude_aliases.insert("sonnet".into(), "claude-sonnet-5-6".into());
        assert_eq!(profile(&c, "sonnet[1m]").default, Some("medium"));
        c.upstream_models.insert("claude:claude-opus-5-5".into(), "claude-opus-5-5".into());
        assert_eq!(profile(&c, "claude:claude-opus-5-5").default, Some("medium"));
        assert_eq!(claude("claude-opus-4-6").nearest("xhigh"), Some("high"));
        assert_eq!(claude("claude-opus-5-6").nearest("minimal"), Some("low"));
        assert_eq!(Profile::new(None, &["none", "medium"]).nearest("minimal"), Some("medium"));
    }
}
