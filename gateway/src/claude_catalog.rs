//! Claude Code's initialize response supplies the same resolved IDs clients send.
//! No user message or inference request is sent during discovery.
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    process::Stdio,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::{cli, config, log, openai::ModelLimits};

/// How long startup waits for the models whose window no earlier run has saved.
const AT_START: Duration = Duration::from_secs(12);
/// How long a round beside the serving gateway may take. Claude Code needs up to 2 s for a model.
const BESIDE: Duration = Duration::from_secs(60);
/// How long one answer may take, so that a model without one does not cost the others theirs.
const ANSWER: Duration = Duration::from_secs(5);
/// The last window reported for each model, by the name Claude Code takes.
const WINDOWS: &str = "model-windows.json";

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Window {
    context: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output: Option<u64>,
}

/// Which models a round does not ask about.
pub(crate) enum Round<'a> {
    /// Startup: those with a saved window, which they get here.
    Start,
    /// Beside the serving gateway: those named.
    Beside(&'a BTreeSet<String>),
}

fn claude_models(config: &config::Config) -> impl Iterator<Item = &String> {
    config.models.iter().filter(|m| !config.is_agy(m) && !config.is_codex(m))
}

fn upstream<'a>(config: &'a config::Config, model: &'a String) -> &'a String {
    config.upstream_models.get(model).unwrap_or(model)
}

/// The saved windows, without those no model can have. `None`: the file is damaged.
fn saved(config: &config::Config) -> Option<BTreeMap<String, Window>> {
    let Ok(bytes) = std::fs::read(config.state_dir.join(WINDOWS)) else { return Some(BTreeMap::new()) };
    let mut windows: BTreeMap<String, Window> = serde_json::from_slice(&bytes).ok()?;
    let real = |n: u64| (1..=u64::from(u32::MAX)).contains(&n);
    windows.retain(|_, w| real(w.context) && w.output.is_none_or(real));
    Some(windows)
}

/// Gives the Claude models their saved windows. Returns the models that got one.
fn restore_windows(config: &mut config::Config, saved: &BTreeMap<String, Window>) -> BTreeSet<String> {
    let found: Vec<_> =
        claude_models(config).filter_map(|m| Some((m.clone(), *saved.get(upstream(config, m))?))).collect();
    for (model, window) in &found {
        let limits = config.model_limits.entry(model.clone()).or_default();
        limits.context = Some(window.context);
        limits.output = window.output;
    }
    found.into_iter().map(|(model, _)| model).collect()
}

/// Saves the windows known now. A model that is not offered at the moment keeps its own.
pub(crate) fn save_windows(config: &config::Config) {
    let before = saved(config).unwrap_or_default();
    let mut now = before.clone();
    for model in claude_models(config) {
        let Some(limits) = config.model_limits.get(model) else { continue };
        if let Some(context) = limits.context {
            now.insert(upstream(config, model).clone(), Window { context, output: limits.output });
        }
    }
    if now == before {
        return;
    }
    let result = serde_json::to_vec_pretty(&now)
        .map_err(std::io::Error::other)
        .and_then(|bytes| crate::keys::write_mine(&config.state_dir.join(WINDOWS), &bytes));
    if let Err(e) = result {
        log::line(format_args!("cannot save {WINDOWS}: {e}"));
    }
}

/// Asks Claude Code for its models and, one by one, for the window of each that `round` does not
/// leave out. Returns every Claude model it gave no answer for, those left out included.
pub(crate) async fn load(
    config: &mut config::Config,
    env: &[(OsString, OsString)],
    expand: bool,
    round: Round<'_>,
) -> BTreeSet<String> {
    let before = config.models.len();
    let mut answered = BTreeSet::new();
    let (mut known, windows, within) = match round {
        Round::Start => {
            let windows = saved(config).unwrap_or_else(|| {
                log::line(format_args!("{WINDOWS} is damaged; asking Claude Code for every window again"));
                BTreeMap::new()
            });
            (restore_windows(config, &windows), windows, AT_START)
        }
        Round::Beside(known) => (known.clone(), BTreeMap::new(), BESIDE),
    };
    let result = tokio::time::timeout(within, probe(config, env, expand, &windows, &mut known, &mut answered)).await;
    let left: BTreeSet<String> = claude_models(config).filter(|m| !answered.contains(*m)).cloned().collect();
    let silent: Vec<&str> = left.difference(&known).map(String::as_str).collect();
    if !matches!(result, Ok(Some(()))) || !silent.is_empty() {
        log::line(format_args!(
            "Claude catalog probe incomplete; keeping only verified entries. No answer for: {}",
            if silent.is_empty() { "the model list".into() } else { silent.join(", ") }
        ));
    } else {
        log::line(format_args!("Claude catalog: added {} model IDs", config.models.len() - before));
    }
    left
}

fn merge(config: &mut config::Config, ids: Vec<String>) -> usize {
    // Explicit Codex and Antigravity registrations keep their routes, even for Claude IDs.
    let at = config.models.len() - config.codex_models.len() - config.agy_models.len();
    let mut added = 0;
    for id in ids {
        if let Some(name) = crate::discovery::public_id(config, "Claude", &id) {
            if name != id {
                config.upstream_models.insert(name.clone(), id);
            }
            config.models.insert(at + added, name);
            added += 1;
        }
    }
    added
}

/// Fills in `config`, `known` and `answered` as it goes, so a round that is cut off keeps what it has.
async fn probe(
    config: &mut config::Config,
    env: &[(OsString, OsString)],
    expand: bool,
    windows: &BTreeMap<String, Window>,
    known: &mut BTreeSet<String>,
    answered: &mut BTreeSet<String>,
) -> Option<()> {
    let dir = cli::RunDir::create(&crate::secret::random_hex(16).ok()?).ok()?;
    let mut command = tokio::process::Command::new(&config.claude);
    command
        // Without the option for thinking: no model is asked, and an older CLI does not know it.
        .args(cli::arguments("haiku", None, cli::SystemArg::None, None, true, false))
        .current_dir(&dir.work)
        .env_clear()
        .envs(env.iter().cloned())
        // The run-specific offline override hides older models on Claude Code
        // 2.1.331. Use the operator's own network policy for metadata only.
        .env_remove("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC")
        .env("DISABLE_AUTOUPDATER", "1")
        .env("DISABLE_ERROR_REPORTING", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for name in ["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "DISABLE_TELEMETRY"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = command.spawn().ok()?;
    let init = b"{\"type\":\"control_request\",\"request_id\":\"catalog\",\"request\":{\"subtype\":\"initialize\"}}\n";
    let mut input = child.stdin.take()?;
    let mut lines = BufReader::new(child.stdout.take()?.take(4 * 1024 * 1024)).lines();
    input.write_all(init).await.ok()?;
    let init = loop {
        let line = lines.next_line().await.ok()??;
        let Ok(frame) = serde_json::from_str::<Value>(&line) else { continue };
        if frame["type"] == "control_response" && frame["response"]["request_id"] == "catalog" {
            let ids = parse(line.as_bytes())?;
            if expand {
                merge(config, ids);
                known.extend(restore_windows(config, windows));
            }
            break frame;
        }
    };
    // Ask the CLI in sequence: a context response must belong to the selected model.
    // A CLI without these controls still supplies its catalog.
    let entries = init["response"]["response"]["models"].as_array()?;
    config.claude_aliases = aliases(entries);
    let mut ask: Vec<String> = claude_models(config).filter(|m| !known.contains(*m)).cloned().collect();
    // A round can be cut off: those that have no window at all go first.
    ask.sort_by_key(|m| config.model_limits.get(m).is_some_and(|l| l.context.is_some()));
    ask.truncate(256);
    'models: for (i, model) in ask.into_iter().enumerate() {
        let upstream = &upstream(config, &model).clone();
        let base = upstream.strip_suffix("[1m]").unwrap_or(upstream);
        let entry = entries
            .iter()
            .find(|e| e["value"] == *upstream || e["resolvedModel"] == *upstream)
            .or_else(|| entries.iter().find(|e| e["value"] == base));
        let resolved = entry.and_then(|e| e["resolvedModel"].as_str()).unwrap_or(upstream);
        if let Some(e) = entry {
            let limits = config.model_limits.entry(model.clone()).or_default();
            if base == upstream {
                limits.context = ModelLimits::reported(e, &["contextWindow", "maxInputTokens"]).or(limits.context);
            }
            limits.output = ModelLimits::reported(e, &["maxOutputTokens"]).or(limits.output);
        }
        for subtype in ["set_model", "get_context_usage"] {
            let id = format!("{i}-{subtype}");
            let mut request = serde_json::json!({"subtype":subtype});
            if subtype == "set_model" {
                request["model"] = Value::String(upstream.clone());
            }
            let msg = serde_json::json!({"type":"control_request","request_id":id,"request":request});
            if input.write_all(format!("{msg}\n").as_bytes()).await.is_err() {
                break 'models;
            }
            let reply = async {
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(mut v) = serde_json::from_str::<Value>(&line) else { continue };
                    if v["type"] == "control_response" && v["response"]["request_id"] == id {
                        return Some(v["response"].take());
                    }
                }
                None
            };
            let reply = match tokio::time::timeout(ANSWER, reply).await {
                Ok(Some(reply)) => reply,
                Ok(None) => break 'models,
                Err(_) => continue 'models,
            };
            if reply["subtype"] != "success" {
                // Not an answer: the reason can pass, such as a login that has expired.
                continue 'models;
            }
            if subtype == "get_context_usage" {
                let result = &reply["response"];
                let expected = resolved.strip_suffix("[1m]").unwrap_or(resolved);
                if result["model"] == expected || result["model"] == model {
                    let limits = config.model_limits.entry(model.clone()).or_default();
                    limits.context = ModelLimits::reported(result, &["maxTokens", "rawMaxTokens"]).or(limits.context);
                    limits.output = ModelLimits::reported(result, &["maxOutputTokens"]).or(limits.output);
                }
                answered.insert(model.clone());
            }
        }
    }
    drop(input);
    // Everything is read: a CLI that is slow to go is ended when it is dropped.
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    Some(())
}

fn aliases(entries: &[Value]) -> std::collections::BTreeMap<String, String> {
    entries
        .iter()
        .filter_map(|entry| {
            let alias = entry["value"].as_str()?;
            let id = entry["resolvedModel"].as_str()?;
            (matches!(alias, "default" | "opus" | "sonnet" | "haiku" | "fable")
                && id.starts_with("claude-")
                && config::valid_model_name(id))
            .then(|| (alias.into(), id.into()))
        })
        .collect()
}

fn parse(out: &[u8]) -> Option<Vec<String>> {
    let frame = out.split(|b| *b == b'\n').filter_map(|line| serde_json::from_slice::<Value>(line).ok()).find(|v| {
        v["type"] == "control_response"
            && v["response"]["request_id"] == "catalog"
            && v["response"]["subtype"] == "success"
    })?;
    let mut ids = Vec::new();
    for entry in frame["response"]["response"]["models"].as_array()? {
        let Some(id) = entry["resolvedModel"].as_str() else { continue };
        if id.starts_with("claude-") && config::valid_model_name(id) && !ids.iter().any(|existing| existing == id) {
            ids.push(id.to_owned());
        }
    }
    (!ids.is_empty() && ids.len() <= 256).then_some(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolved_ids_only_and_explicit_routes_win() {
        let frame = serde_json::json!({"type":"control_response","response":{"request_id":"catalog",
        "subtype":"success","response":{"models":[
            {"value":"default","resolvedModel":"claude-opus-5-5"},
            {"value":"opus","resolvedModel":"claude-opus-5-5"},
            {"value":"haiku","resolvedModel":"claude-haiku-5-5"},
            {"value":"sonnet"}, {"resolvedModel":"claude-bad name"}, {"resolvedModel":"other"}
        ]}}});
        let ids = parse(frame.to_string().as_bytes()).unwrap();
        assert_eq!(ids, ["claude-opus-5-5", "claude-haiku-5-5"]);
        let args = ["--claude-catalog", "on", "--agy-model", "claude-opus-5-5", "--state-dir", "."];
        let config::Command::Serve(mut cfg) = config::parse(args.map(OsString::from).into(), &|_| None).unwrap() else {
            panic!()
        };
        assert!(cfg.claude_catalog);
        assert_eq!(merge(&mut cfg, ids), 2);
        assert_eq!(aliases(frame["response"]["response"]["models"].as_array().unwrap())["opus"], "claude-opus-5-5");
        assert_eq!(cfg.upstream_models["claude:claude-opus-5-5"], "claude-opus-5-5");
        assert!(!cfg.is_agy("claude:claude-opus-5-5"));
        assert!(cfg.is_agy("claude-opus-5-5"));
        assert!(cfg.models.ends_with(&["claude-haiku-5-5".into(), "claude-opus-5-5".into()]));
        assert!(parse(frame.to_string().replace("catalog", "unrelated").as_bytes()).is_none());
    }
}
