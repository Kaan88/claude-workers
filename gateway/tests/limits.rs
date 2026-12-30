//! The gateway's limits changed while it runs, through the panel's core (`limits`,
//! `set_limit_planned`, `save_limits_planned`) and the command line (`limits`), saved to its
//! config file so that they outlast a restart; and a key's own limits changed in place
//! (`update_key_planned`, `keys set`). Against the real gateway with fake-claude as its CLI.

mod support;

use std::path::Path;

use model_gateway::panel::{ErrorKind, Gateway, KeyEdit, NewKey};
use serde_json::{json, Value};
use support::*;

fn script() -> Value {
    json!({"scenarios": [{"when": "Say hello", "steps": [{"text": "Hello."}]}]})
}

fn ctl(args: &[&str], state: &Path, input: &str) -> (bool, String, String) {
    use std::io::Write;
    let mut child = operator_command()
        .args(args)
        .arg("--state-dir")
        .arg(state)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_live_limit_is_changed_asked_first_and_saved_to_last_a_restart() {
    let files = unique_dir();
    let (conf, state) = (files.join("gateway.conf"), files.join("state"));
    std::fs::write(&conf, "# the owner's own\nmax-runs = 4\nmodel = extra-1\nmax-body = 16777216\n").unwrap();
    let args = ["--config", conf.to_str().unwrap(), "--state-dir", state.to_str().unwrap(), "--run-timeout", "600"];
    let gateway = support::Gateway::start(script(), &args, None);
    let g = Gateway::local(state.clone(), None);

    let view = g.limits().unwrap();
    let get = |name: &str| view.limits.iter().find(|l| l.name == name).unwrap().clone();
    assert_eq!(view.config_file.as_deref(), Some(std::path::absolute(&conf).unwrap().to_str().unwrap()));
    assert_eq!(view.limits.len(), model_gateway::limits::SPECS.len());
    assert_eq!(get("codex-session-idle-timeout").value, "1800");
    assert_eq!(get("agy-session-idle-timeout").value, "1800");
    assert_eq!(get("session-idle-timeout").value, "3540");
    assert!(get("session-idle-timeout").live);
    let ask = g.set_limit_planned("session-idle-timeout", "900", true, None).unwrap_err();
    g.set_limit_planned("session-idle-timeout", "900", true, ask.plan.as_deref()).unwrap();
    let status = g.status().gateway.unwrap();
    assert_eq!(status.limits["session-idle-timeout"], 900);
    assert_eq!(status.limits["followup-timeout"], 3600);
    let runs = get("max-runs");
    assert!(runs.live && !runs.on_command_line && runs.value == "4" && runs.unit == "runs", "{runs:?}");
    assert!(get("run-timeout").on_command_line);
    let body = get("max-body");
    assert!(body.live && body.value == "16777216", "an explicit saved max-body wins over the default");
    let ask = g.set_limit_planned("max-body", "33554432", true, None).unwrap_err();
    g.set_limit_planned("max-body", "33554432", true, ask.plan.as_deref()).unwrap();
    assert_eq!(g.status().gateway.unwrap().limits["max-body"], 32 << 20);
    assert_eq!(get("thinking").options, ["request", "always"]);
    assert_eq!(get("claude-mode").options, ["json", "cli"]);
    assert_eq!(get("claude-mode").value, "json");
    let ask = g.set_limit_planned("claude-mode", "cli", true, None).unwrap_err();
    g.set_limit_planned("claude-mode", "cli", true, ask.plan.as_deref()).unwrap();
    assert_eq!(g.status().gateway.unwrap().limits["claude-mode"], "cli");

    // Asked first: the old value and the new, where it is saved; nothing is done yet.
    let asked = g.set_limit_planned("max-runs", "6", true, None).unwrap_err();
    assert_eq!(asked.kind, ErrorKind::Confirm);
    assert!(
        asked.message.contains("from 4 runs to 6 runs") && asked.message.contains("gateway.conf"),
        "{}",
        asked.message
    );
    assert!(asked.message.contains("keep the limits they started with"), "{}", asked.message);
    assert!(asked.warnings.is_empty(), "{:?}", asked.warnings);
    assert_eq!(g.status().gateway.unwrap().slots.max, 4);
    // A token of another plan is asked again, and does nothing.
    let again = g.set_limit_planned("max-runs", "6", true, Some("0000000000000000")).unwrap_err();
    assert!(again.message.starts_with("It changed since you were asked"), "{}", again.message);
    let done = g.set_limit_planned("max-runs", "6", true, asked.plan.as_deref()).unwrap();
    assert_eq!(done.saved_to.as_deref(), view.config_file.as_deref());
    assert_eq!(g.status().gateway.unwrap().slots.max, 6);
    let text = std::fs::read_to_string(&conf).unwrap();
    assert!(text.starts_with("# the owner's own\nmax-runs = 6\nmodel = extra-1\n"), "{text}");
    assert!(text.contains("session-idle-timeout = 900\n"));
    assert!(text.contains("heartbeat = 15\n") && text.contains("run-timeout = 600\n"), "{text}");

    // A limit the command line also names: said, since the command line wins at a restart.
    let asked = g.set_limit_planned("run-timeout", "900", true, None).unwrap_err();
    assert!(
        asked.warnings.iter().any(|w| w.contains("--run-timeout") && w.contains("command line")),
        "{:?}",
        asked.warnings
    );
    // Out of bounds, not a limit, unchanged: refused before anything is asked.
    for (name, value) in [("max-body", "0"), ("max-runs", "0"), ("port", "1"), ("max-runs", "6")] {
        let e = g.set_limit_planned(name, value, false, None).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Invalid, "{name} {value}: {}", e.message);
    }

    // The command line: listed, changed with --yes, the change kept in the file.
    let (ok, out, err) = ctl(&["limits"], &state, "");
    assert!(ok && out.contains("max-runs") && out.contains("config file:"), "{out}{err}");
    let (ok, out, err) = ctl(&["limits", "set", "heartbeat", "20", "--save", "--yes"], &state, "");
    assert!(ok && out.contains("heartbeat is 20 now and saved to"), "{out}{err}");
    let (ok, out, _) = ctl(&["limits", "set", "heartbeat", "30"], &state, "n\n");
    assert!(ok && out.contains("left as it was"), "{out}");
    let (ok, out, err) = ctl(&["limits", "save", "--yes"], &state, "");
    assert!(ok && out.contains("saved to"), "{out}{err}");
    assert!(std::fs::read_to_string(&conf).unwrap().contains("heartbeat = 20\n"));

    // After a restart the gateway reads them from the file.
    drop(gateway);
    let _gateway = support::Gateway::start(script(), &args, None);
    let running = g.status().gateway.unwrap();
    assert_eq!(running.slots.max, 6);
    assert_eq!(running.limits["heartbeat"], 20);
    assert_eq!(running.limits["claude-mode"], "cli");
    assert_eq!(running.limits["max-body"], 32 << 20);
    let _ = std::fs::remove_dir_all(files);
}

#[test]
fn without_a_config_file_a_change_lasts_until_the_gateway_stops_and_says_so() {
    let files = unique_dir();
    let state = files.join("state");
    let _gateway = support::Gateway::start(script(), &["--state-dir", state.to_str().unwrap()], None);
    let g = Gateway::local(state.clone(), None);
    assert!(g.limits().unwrap().config_file.is_none());
    let asked = g.set_limit_planned("max-tools", "64", true, None).unwrap_err();
    assert!(asked.warnings.iter().any(|w| w.contains("without --config")), "{:?}", asked.warnings);
    let done = g.set_limit_planned("max-tools", "64", true, asked.plan.as_deref()).unwrap();
    assert!(done.saved_to.is_none() && done.note.contains("until the gateway stops"), "{}", done.note);
    assert_eq!(g.status().gateway.unwrap().limits["max-tools"], 64);
    assert_eq!(g.save_limits_planned(None).unwrap_err().kind, ErrorKind::Invalid);
    let _ = std::fs::remove_dir_all(files);
}

#[test]
fn a_keys_own_limits_are_changed_in_place_from_its_next_request() {
    let files = unique_dir();
    let (keys, state) = (files.join("keys.json"), files.join("state"));
    let gateway = support::Gateway::start(
        script(),
        &["--keys", keys.to_str().unwrap(), "--state-dir", state.to_str().unwrap()],
        Some(KEY),
    );
    let g = Gateway::local(state.clone(), None);
    let made = g.create_key(&NewKey { label: "phone".into(), ..Default::default() }).unwrap();
    let hello = |model: &str| json!({"model": model, "messages": [user("Say hello")]});
    assert_eq!(gateway.chat(Some(&made.key), &hello("sonnet")).status, 200);

    let edit = KeyEdit {
        name: "phone".into(),
        max_runs: Some(2),
        models: Some(vec!["haiku".into()]),
        expires_days: Some(30),
        ..Default::default()
    };
    let asked = g.update_key_planned(&edit, None).unwrap_err();
    assert_eq!(asked.kind, ErrorKind::Confirm);
    assert!(asked.message.contains("max 2 runs") && asked.message.contains("expires in 30 days"), "{}", asked.message);
    g.update_key_planned(&edit, asked.plan.as_deref()).unwrap();
    let key = g.keys().unwrap().keys.into_iter().find(|k| k.label == "phone").unwrap();
    assert_eq!((key.max_runs, key.models.clone()), (Some(2), Some(vec!["haiku".to_string()])));
    assert!(key.expires.is_some());
    // The same key, held to its new limits at once.
    assert_eq!(gateway.chat(Some(&made.key), &hello("haiku")).status, 200);
    assert_ne!(gateway.chat(Some(&made.key), &hello("sonnet")).status, 200);
    // Asking for what it has already changes nothing.
    let same = KeyEdit { expires_days: None, ..edit.clone() };
    assert_eq!(g.update_key_planned(&same, None).unwrap_err().kind, ErrorKind::Invalid);
    let bad = KeyEdit { routes: Some(vec!["shell".into()]), ..edit.clone() };
    assert_eq!(g.update_key_planned(&bad, None).unwrap_err().kind, ErrorKind::Invalid);

    // The command line: only what is given changes.
    let (ok, out, err) =
        ctl(&["keys", "set", "phone", "--models", "all", "--keys", keys.to_str().unwrap()], &state, "");
    assert!(ok && out.contains("phone"), "{out}{err}");
    let key = g.keys().unwrap().keys.into_iter().find(|k| k.label == "phone").unwrap();
    assert_eq!((key.max_runs, key.models.clone()), (Some(2), None));
    let (ok, _, err) = ctl(&["keys", "set", "phone", "--keys", keys.to_str().unwrap()], &state, "");
    assert!(!ok && err.contains("keys set takes"), "{err}");
    let (ok, _, err) =
        ctl(&["keys", "new", "x", "--max-runs", "default", "--keys", keys.to_str().unwrap()], &state, "");
    assert!(!ok && err.contains("is for `keys set`"), "{err}");
    assert_eq!(gateway.chat(Some(&made.key), &hello("sonnet")).status, 200);
    let _ = std::fs::remove_dir_all(files);
}
