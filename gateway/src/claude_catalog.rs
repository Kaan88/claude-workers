//! Claude Code's initialize response supplies the same resolved IDs clients send.
//! No user message or inference request is sent during discovery.
use std::{ffi::OsString, path::Path, process::Stdio, time::Duration};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{cli, config, log};

pub(crate) async fn load(config: &mut config::Config, env: &[(OsString, OsString)]) {
    let result = tokio::time::timeout(Duration::from_secs(12), probe(&config.claude, env)).await;
    let Ok(Some(ids)) = result else {
        log::line(format_args!("Claude catalog unavailable; using configured models only"));
        return;
    };
    let added = merge(config, ids);
    log::line(format_args!("Claude catalog: added {added} model IDs"));
}

fn merge(config: &mut config::Config, ids: Vec<String>) -> usize {
    // Explicit Codex and Antigravity registrations keep their routes, even for Claude IDs.
    let at = config.models.len() - config.codex_models.len() - config.agy_models.len();
    let mut added = 0;
    for id in ids {
        if !config.models.contains(&id) {
            config.models.insert(at + added, id);
            added += 1;
        }
    }
    added
}

async fn probe(cli_path: &Path, env: &[(OsString, OsString)]) -> Option<Vec<String>> {
    let dir = cli::RunDir::create(&crate::secret::random_hex(16).ok()?).ok()?;
    let mut command = tokio::process::Command::new(cli_path);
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
    child.stdin.take()?.write_all(init).await.ok()?;
    let mut out = Vec::new();
    const LIMIT: u64 = 2 * 1024 * 1024;
    if child.stdout.take()?.take(LIMIT + 1).read_to_end(&mut out).await.ok()? as u64 > LIMIT
        || !child.wait().await.ok()?.success()
    {
        return None;
    }
    parse(&out)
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
        assert_eq!(merge(&mut cfg, ids), 1);
        assert!(cfg.is_agy("claude-opus-5-5"));
        assert!(cfg.models.ends_with(&["claude-haiku-5-5".into(), "claude-opus-5-5".into()]));
        assert!(parse(frame.to_string().replace("catalog", "unrelated").as_bytes()).is_none());
    }
}
