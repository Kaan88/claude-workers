//! Claude Code's initialize response supplies the same resolved IDs clients send.
//! No user message or inference request is sent during discovery.
use std::{ffi::OsString, process::Stdio, time::Duration};

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::{cli, config, log, openai::ModelLimits};

pub(crate) async fn load(config: &mut config::Config, env: &[(OsString, OsString)], expand: bool) {
    let result = tokio::time::timeout(Duration::from_secs(12), probe(config, env, expand)).await;
    let Ok(Some(added)) = result else {
        log::line(format_args!("Claude catalog probe incomplete; keeping only verified entries"));
        return;
    };
    log::line(format_args!("Claude catalog: added {added} model IDs"));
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

pub(crate) async fn probe(config: &mut config::Config, env: &[(OsString, OsString)], expand: bool) -> Option<usize> {
    let dir = cli::RunDir::create(&crate::secret::random_hex(16).ok()?).ok()?;
    let mut command = tokio::process::Command::new(&config.claude);
    command
        .args(cli::arguments("haiku", None, cli::SystemArg::None, None, true))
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
    let frame = loop {
        let line = lines.next_line().await.ok()??;
        let Ok(frame) = serde_json::from_str::<Value>(&line) else { continue };
        if frame["type"] == "control_response" && frame["response"]["request_id"] == "catalog" {
            let ids = parse(line.as_bytes())?;
            let added = if expand { merge(config, ids) } else { 0 };
            break (added, frame);
        }
    };
    // Ask the CLI in sequence: a context response must belong to the selected model.
    // A CLI without these controls still supplies its catalog.
    let (added, init) = frame;
    let entries = init["response"]["response"]["models"].as_array()?;
    config.claude_aliases = aliases(entries);
    'models: for (i, model) in config
        .models
        .iter()
        .filter(|m| !config.is_agy(m) && !config.is_codex(m))
        .take(256)
        .cloned()
        .collect::<Vec<_>>()
        .into_iter()
        .enumerate()
    {
        let upstream = config.upstream_models.get(&model).unwrap_or(&model);
        let base = upstream.strip_suffix("[1m]").unwrap_or(upstream);
        let entry = entries
            .iter()
            .find(|e| e["value"] == *upstream || e["resolvedModel"] == *upstream)
            .or_else(|| entries.iter().find(|e| e["value"] == base));
        let resolved = entry.and_then(|e| e["resolvedModel"].as_str()).unwrap_or(upstream);
        if let Some(e) = entry {
            config.model_limits.insert(
                model.clone(),
                ModelLimits {
                    effort: Default::default(),
                    context: if base == upstream {
                        ModelLimits::reported(e, &["contextWindow", "maxInputTokens"])
                    } else {
                        None
                    },
                    output: ModelLimits::reported(e, &["maxOutputTokens"]),
                },
            );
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
            loop {
                let Ok(Some(line)) = lines.next_line().await else { break 'models };
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                let reply = &v["response"];
                if v["type"] != "control_response" || reply["request_id"] != id {
                    continue;
                }
                if reply["subtype"] != "success" {
                    continue 'models;
                }
                if subtype == "get_context_usage" {
                    let result = &reply["response"];
                    let expected = resolved.strip_suffix("[1m]").unwrap_or(resolved);
                    if result["model"] == expected || result["model"] == model {
                        let limits = config.model_limits.entry(model.clone()).or_default();
                        limits.context =
                            ModelLimits::reported(result, &["maxTokens", "rawMaxTokens"]).or(limits.context);
                        limits.output = ModelLimits::reported(result, &["maxOutputTokens"]).or(limits.output);
                    }
                }
                break;
            }
        }
    }
    drop(input);
    let _ = child.wait().await;
    Some(added)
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
