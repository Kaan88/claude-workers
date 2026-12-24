//! The gateway's limits as the panels show and change them: what each one is (its kind, unit,
//! bounds and a line from `--help`), its value as the command line writes it, and the gateway's
//! config file (`--config`) brought up to date with the limits, so that a change made while the
//! gateway runs is still there after a restart.
//!
//! Writing the config file keeps every line that is not a limit being written exactly as it was
//! (comments, other options, blank lines); a limit's first line is changed in place, a repeated
//! one is taken out, a limit that is not there is added at the end. The file is written as the
//! keys file is: whole, atomically, readable by this user alone; the text written is checked to
//! read back as a config file before it replaces the old one.

use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use crate::config::Limits;

/// What kind of value a limit takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A whole number: a count, a number of bytes or tokens.
    Number,
    /// A number of seconds.
    Seconds,
    /// `on` or `off`.
    Switch,
    /// One of a few words.
    Choice,
    /// A Claude account model naming pattern.
    Pattern,
}

/// One limit.
#[derive(Debug, Clone, Copy)]
pub struct Spec {
    /// The option's name without the dashes (`max-runs`).
    pub name: &'static str,
    pub kind: Kind,
    /// What a number counts (`runs`, `bytes`, `seconds`, ...); empty for a switch or a choice.
    pub unit: &'static str,
    pub min: u64,
    pub max: u64,
    /// The words of a choice.
    pub options: &'static [&'static str],
    /// What it does, in a line (from `--help`).
    pub help: &'static str,
}

const fn number(name: &'static str, unit: &'static str, min: u64, max: u64, help: &'static str) -> Spec {
    Spec { name, kind: Kind::Number, unit, min, max, options: &[], help }
}

const fn seconds(name: &'static str, help: &'static str) -> Spec {
    Spec { name, kind: Kind::Seconds, unit: "seconds", min: 1, max: 366 * 24 * 3600, options: &[], help }
}

/// Every limit, in the order of `--help`.
pub const SPECS: [Spec; 23] = [
    Spec {
        name: "claude-mode",
        kind: Kind::Choice,
        unit: "",
        min: 0,
        max: 0,
        options: &["json", "cli"],
        help: "Claude: cli uses the gateway user's Claude login and a temporary transcript. Explicit credentials take priority. Images and terminal-sensitive prompts use json.",
    },
    number("max-runs", "runs", 1, 1024, "CLI runs at the same time, waiting ones included (each some 200 to 250 MB)"),
    number("max-body", "bytes", 1, 1 << 30, "largest request body"),
    number("max-messages", "messages", 1, 1_000_000, "most messages in one request"),
    number("max-tools", "tools", 1, 10_000, "most tools in one request"),
    number("max-schema", "bytes", 1, 64 << 20, "largest description and parameters of one tool"),
    number("max-system", "bytes", 1, 64 << 20, "longest system prompt: every system message of the request, joined"),
    number("max-calls", "calls", 1, 10_000, "most tool calls in one model turn"),
    number("max-rounds", "rounds", 1, 1_000_000, "most tool rounds in one run"),
    number(
        "max-images",
        "images",
        0,
        10_000,
        "most images in one request, earlier messages included (0 refuses images)",
    ),
    number("max-image-bytes", "bytes", 1, 256 << 20, "largest image, decoded"),
    number("output-tokens", "tokens", 1, 100_000_000, "most output tokens of one model turn when the client sets none"),
    number(
        "ignore-max-tokens-from",
        "tokens",
        1,
        100_000_000,
        "a client max_tokens at or above this is read as 'as much as you need' and not enforced",
    ),
    Spec {
        name: "client-note",
        kind: Kind::Switch,
        unit: "",
        min: 0,
        max: 0,
        options: &["on", "off"],
        help: "a request that offers tools is told that the tools run on the client's machine",
    },
    Spec {
        name: "thinking",
        kind: Kind::Choice,
        unit: "",
        min: 0,
        max: 0,
        options: &["request", "always"],
        help: "request: honor Claude thinking budgets; always: delegate budgets to Claude. Both honor explicit off.",
    },
    seconds("followup-timeout", "how long a run waits for the client's tool results or a stalled stream"),
    seconds("session-idle-timeout", "how long to keep an idle Claude session between user turns"),
    seconds("codex-session-idle-timeout", "how long to retain a private Codex thread between user turns"),
    seconds("agy-session-idle-timeout", "how long to retain a saved Antigravity conversation between user turns"),
    seconds("run-timeout", "maximum time for a user turn including tool waits"),
    number("auth-failures", "tries", 1, 1_000_000, "wrong keys from one address before it is locked out"),
    seconds("lockout", "how long such an address is locked out"),
    seconds("heartbeat", "keep-alive interval on streams"),
];

pub fn spec(name: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|s| s.name == name)
}

/// A limit's value as the command line and the config file write it.
pub fn value_of(l: &Limits, name: &str) -> Option<String> {
    Some(match name {
        "max-runs" => l.max_runs.to_string(),
        "max-body" => l.max_body.to_string(),
        "max-messages" => l.max_messages.to_string(),
        "max-tools" => l.max_tools.to_string(),
        "max-schema" => l.max_schema.to_string(),
        "max-system" => l.max_system.to_string(),
        "max-calls" => l.max_calls.to_string(),
        "max-rounds" => l.max_rounds.to_string(),
        "max-images" => l.max_images.to_string(),
        "max-image-bytes" => l.max_image_bytes.to_string(),
        "output-tokens" => l.output_tokens.to_string(),
        "ignore-max-tokens-from" => l.ignore_max_tokens_from.to_string(),
        "client-note" => (if l.client_note { "on" } else { "off" }).to_string(),
        "thinking" => l.thinking.as_str().to_string(),
        "claude-mode" => l.claude_mode.as_str().to_string(),
        "followup-timeout" => l.followup_timeout.as_secs().to_string(),
        "session-idle-timeout" => l.claude_idle_timeout.as_secs().to_string(),
        "codex-session-idle-timeout" => l.codex_idle_timeout.as_secs().to_string(),
        "agy-session-idle-timeout" => l.agy_idle_timeout.as_secs().to_string(),
        "run-timeout" => l.run_timeout.as_secs().to_string(),
        "auth-failures" => l.auth_failures.to_string(),
        "lockout" => l.lockout.as_secs().to_string(),
        "heartbeat" => l.heartbeat.as_secs().to_string(),
        _ => return None,
    })
}

/// A value of a status's `limits` object as the command line writes it (`true` is `on`).
pub fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => (if *b { "on" } else { "off" }).to_string(),
        v => v.to_string(),
    }
}

/// Checks a value for a limit as the command line would; the error says what it takes.
pub fn check(name: &str, value: &str) -> Result<(), String> {
    let mut l = Limits::default();
    crate::config::apply_limit(&mut l, &format!("--{name}"), value.into()).map_err(|e| {
        if e == "unknown limit" {
            format!("{name} is not a limit")
        } else {
            e
        }
    })
}

/// Splits a config line into name and value, as `config::read_config` reads it.
fn name_value(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (name, value) = line.split_once('=')?;
    Some((name.trim(), value.trim()))
}

/// The text of a config file with these `name = value` pairs in it: each in the place of its
/// first line, repeats taken out, new ones at the end; every other line as it was. The line
/// ends are the file's own.
pub fn merge(text: &str, pairs: &[(String, String)]) -> String {
    let crlf = text.contains("\r\n");
    let mut written = vec![false; pairs.len()];
    let mut out: Vec<String> = Vec::new();
    for line in text.lines().map(|l| l.trim_end_matches('\r')) {
        let at = name_value(line).and_then(|(name, _)| pairs.iter().position(|(n, _)| n == name));
        match at {
            None => out.push(line.to_string()),
            Some(i) if !written[i] => {
                out.push(format!("{} = {}", pairs[i].0, pairs[i].1));
                written[i] = true;
            }
            Some(_) => {}
        }
    }
    let fresh: Vec<String> = pairs
        .iter()
        .zip(&written)
        .filter(|((n, v), done)| !**done && !(n == "claude-mode" && v == "json"))
        .map(|((n, v), _)| format!("{n} = {v}"))
        .collect();
    if !fresh.is_empty() {
        if !out.iter().any(|l| l.contains("model-gateway's limits")) {
            out.push(
                "# model-gateway's limits, as the panel last saved them (they take effect at a restart too)".into(),
            );
        }
        out.extend(fresh);
    }
    let end = if crlf { "\r\n" } else { "\n" };
    let mut text = out.join(end);
    text.push_str(end);
    text
}

/// Writes these pairs into the config file at `path` (made when missing), every other line kept.
pub fn save(path: &Path, pairs: &[(String, String)]) -> Result<(), String> {
    let what = format!("the config file {}", path.display());
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return Err(format!("{what} cannot be read")),
    };
    let new = merge(&text, pairs);
    // What is written must read back as a config file, or nothing is written.
    crate::config::read_config_text(&new).map_err(|e| format!("{what} would not read back: {e}"))?;
    crate::keys::write_mine(path, new.as_bytes()).map_err(|_| format!("{what} cannot be written"))
}

/// The live limits as pairs for the config file.
pub fn live_pairs(l: &Limits) -> Vec<(String, String)> {
    crate::admin::LIVE_LIMITS.iter().filter_map(|name| value_of(l, name).map(|v| (name.to_string(), v))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_mode_stays_implicit_unless_replacing_a_saved_mode() {
        let pairs = [("claude-mode".into(), "json".into())];
        assert_eq!(merge("max-runs = 2\n", &pairs), "max-runs = 2\n");
        assert_eq!(merge("claude-mode = cli\n", &pairs), "claude-mode = json\n");
    }

    #[test]
    fn every_limit_has_a_spec_a_value_and_a_flag() {
        let l = Limits::default();
        assert_eq!(SPECS.len(), crate::config::LIMIT_FLAGS.len());
        for s in SPECS {
            assert!(crate::config::LIMIT_FLAGS.contains(&format!("--{}", s.name).as_str()), "{}", s.name);
            let v = value_of(&l, s.name).unwrap();
            check(s.name, &v).unwrap();
            if s.kind == Kind::Number || s.kind == Kind::Seconds {
                assert!(check(s.name, &(s.max + 1).to_string()).is_err(), "{}", s.name);
                assert!(check(s.name, &s.max.to_string()).is_ok(), "{}", s.name);
            }
        }
        for name in crate::admin::LIVE_LIMITS {
            assert!(spec(name).is_some(), "{name}");
        }
        assert!(check("max-runs", "0").is_err());
        assert!(check("thinking", "sometimes").is_err());
        assert_eq!(check("port", "1").unwrap_err(), "port is not a limit");
    }

    #[test]
    fn merging_changes_the_limits_lines_and_keeps_every_other() {
        let text = "# my gateway\nhost = 192.168.1.3\nmax-runs = 8\n\nmax-runs = 9\nmodel = x-1\n";
        let out = merge(text, &[("max-runs".into(), "12".into()), ("run-timeout".into(), "7200".into())]);
        assert_eq!(
            out,
            "# my gateway\nhost = 192.168.1.3\nmax-runs = 12\n\nmodel = x-1\n# model-gateway's limits, as the panel \
             last saved them (they take effect at a restart too)\nrun-timeout = 7200\n"
        );
        // Again: nothing more is added, the comment is not repeated.
        let again = merge(&out, &[("run-timeout".into(), "60".into())]);
        assert_eq!(again.matches("model-gateway's limits").count(), 1);
        assert!(again.contains("run-timeout = 60\n") && !again.contains("7200"));
        assert_eq!(merge("a = 1\r\n", &[("a".into(), "2".into())]), "a = 2\r\n");
    }

    #[test]
    fn saving_writes_a_private_file_that_reads_back() {
        let dir = std::env::temp_dir().join(format!("mg-limits-{}-{}", std::process::id(), line!()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gateway.conf");
        std::fs::write(&path, "# keep\nport = 18090\n").unwrap();
        save(&path, &live_pairs(&Limits::default())).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# keep\nport = 18090\n"), "{text}");
        assert!(text.contains("max-runs = 8\n") && text.contains("thinking = request\n"), "{text}");
        assert!(crate::config::read_config_text(&text).is_ok());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        }
        // A file that would not read back is left as it was.
        std::fs::write(&path, "port = 1\n").unwrap();
        assert!(save(&path, &[("bad name".into(), String::new())]).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "port = 1\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
