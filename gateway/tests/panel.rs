//! The panel's core (`model_gateway::panel`) against the real gateway: on this machine through
//! its admin channel, and "on another machine" through fake-ssh (see `remote.rs`), with
//! Cloudflare played by the tests' own zone (`support/cf.rs`). Nothing here talks to Cloudflare
//! or makes an ssh connection.

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use model_gateway::panel::{Conn, ErrorKind, Gateway, List, NewKey};
use model_gateway::remote::Remote;
use serde_json::{json, Value};
use support::cf::{self, Direct, FakeZone};
use support::*;

const PROXY: &str = "127.0.0.2";

fn start(files: &Path) -> (support::Gateway, PathBuf, PathBuf) {
    let (keys, state) = (files.join("keys.json"), files.join("state"));
    let gateway = support::Gateway::start(
        json!({"scenarios": [{"when": "Say hello", "steps": [{"text": "Hello."}]}]}),
        &[
            "--keys",
            keys.to_str().unwrap(),
            "--state-dir",
            state.to_str().unwrap(),
            "--trusted-proxy",
            PROXY,
            "--client-ip-header",
            "cf-connecting-ip",
        ],
        Some(KEY),
    );
    (gateway, keys, state)
}

fn hello() -> Value {
    json!({"model": "haiku", "messages": [user("Say hello")]})
}

/// A path as the far side's command line takes it: plain, with forward slashes on Windows too.
fn plain(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn remote(state: &Path, options: &[&str]) -> Remote {
    Remote {
        host: "me@far.example".into(),
        command: Some(plain(Path::new(env!("CARGO_BIN_EXE_model-gateway")))),
        state_dir: Some(plain(state)),
        options: options.iter().map(|o| o.to_string()).collect(),
        program: Some(PathBuf::from(env!("CARGO_BIN_EXE_fake-ssh"))),
    }
}

/// Everything a panel does, the same on this machine and through ssh.
fn exercise(g: &Gateway, gateway: &support::Gateway, keys: &Path) {
    let status = g.status();
    assert_eq!(status.conn, Conn::Up, "{:?}", status.problem);
    let running = status.gateway.unwrap();
    assert_eq!(running.pid, u64::from(gateway.pid()));
    assert!(running.version_note.is_none());
    assert_eq!(running.slots.max, 8);
    assert!(running.public.configured && running.public.on);
    assert_eq!(running.public.trusted_proxies, [PROXY]);
    assert!(running.keys.required && running.keys.file.is_some());
    assert!(running.models.contains(&"haiku".to_string()));
    assert!(g.runs().unwrap().is_empty());

    // A key: made, shown once, used, rotated, revoked.
    let made = g
        .create_key(&NewKey {
            label: "tablet".into(),
            max_runs: Some(1),
            routes: Some(vec!["chat".into()]),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(made.label, "tablet");
    assert_eq!(gateway.chat(Some(&made.key), &hello()).status, 200);
    assert!(std::fs::read_to_string(keys).unwrap().contains("\"tablet\""), "in the gateway's own file");
    let list = g.keys().unwrap();
    assert_eq!(list.keys.len(), 1);
    assert_eq!(list.keys[0].limits, "max 1 runs; routes chat");
    assert!(!serde_json::to_string(&list).unwrap().contains(&made.key));
    assert_eq!(g.rotate_key("tablet", None, false).unwrap_err().kind, ErrorKind::Confirm);
    let rotated = g.rotate_key("tablet", None, true).unwrap();
    assert_eq!(gateway.chat(Some(&made.key), &hello()).status, 401, "the old key at once");
    assert_eq!(gateway.chat(Some(&rotated.key), &hello()).status, 200);
    let live = g.keys().unwrap().keys.into_iter().find(|k| k.live).unwrap();
    // Revoke by label, tied to the plan: asked about the live key the label stands for. When the
    // label comes to stand for another key meanwhile (rotated), the old answer is refused.
    let ask = g.revoke_key_planned("tablet", None).unwrap_err();
    assert!(ask.message.starts_with(&format!("Revoke the key tablet ({})?", live.id)), "{}", ask.message);
    let other = g.rotate_key_planned("tablet", None, None).unwrap_err();
    let newer = g.rotate_key_planned("tablet", None, other.plan.as_deref()).unwrap();
    assert_eq!(gateway.chat(Some(&newer.key), &hello()).status, 200);
    let refused = g.revoke_key_planned("tablet", ask.plan.as_deref()).unwrap_err();
    assert!(refused.message.starts_with("It changed since you were asked"), "{}", refused.message);
    assert_eq!(gateway.chat(Some(&newer.key), &hello()).status, 200, "nothing was revoked");
    assert!(g.revoke_key_planned("tablet", refused.plan.as_deref()).unwrap().note.starts_with("revoked tablet"));
    assert_eq!(gateway.chat(Some(&newer.key), &hello()).status, 401);
    assert!(g.revoke_key("nothing-like-it", true).is_err());
    assert_eq!(gateway.chat(Some(&rotated.key), &hello()).status, 401);
    assert!(g.keys().unwrap().keys.iter().all(|k| !k.live));

    // Usage and the log.
    let usage = g.usage(1).unwrap();
    assert!(usage.live && usage.total.requests >= 2, "{usage:?}");
    assert!(usage.by_key.iter().any(|r| r.name == "tablet"));
    let log = g.log(0).unwrap();
    assert!(log.lines.iter().any(|l| l.text.contains("listening on")), "{log:?}");
    let last = log.lines.last().unwrap().n;
    assert!(g.log(last).unwrap().lines.iter().all(|l| l.n > last));

    // A public request: the recent addresses.
    let resp = from(PROXY, gateway.addr, "GET", "/healthz", "CF-Connecting-IP: 203.0.113.9\r\n", None);
    assert_eq!(resp.status, 200);
    let recent = g.recent().unwrap();
    assert!(recent.configured && recent.note.is_none());
    assert_eq!(recent.visitors[0].address, "203.0.113.9");
    assert_eq!(recent.visitors[0].blocked_by, None);

    // The public switch: off asks first, says what it does, and is then done.
    let e = g.set_public(false, false, false).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Confirm);
    assert!(e.message.starts_with("Switch public access off?") && e.message.contains(PROXY), "{}", e.message);
    assert!(g.public().unwrap().on, "asking changed nothing");
    let off = g.set_public(false, true, true).unwrap();
    assert!(!off.public.on && off.note.starts_with("public access OFF"));
    assert_eq!(from(PROXY, gateway.addr, "GET", "/healthz", "", None).status, 503);
    // On asks too: it exposes the gateway through the tunnel again.
    let ask = g.set_public(true, false, false).unwrap_err();
    assert!(ask.kind == ErrorKind::Confirm && ask.message.starts_with("Switch public access on?"), "{ask:?}");
    assert!(!g.public().unwrap().on, "asking changed nothing");
    let token = ask.plan.clone().unwrap();
    let on = g.set_public_planned(true, false, Some(&token)).unwrap();
    assert!(on.public.on);
    // The same answer once more: the plan has changed (it is on now), so it is asked anew.
    let again = g.set_public_planned(true, false, Some(&token)).unwrap_err();
    assert!(again.kind == ErrorKind::Confirm && again.message.starts_with("It changed since you were asked"));
    assert_eq!(g.set_public(true, true, true).unwrap_err().kind, ErrorKind::Invalid);

    // Drain, asked; and back.
    assert_eq!(g.drain(true, false).unwrap_err().kind, ErrorKind::Confirm);
    assert!(g.drain(true, true).unwrap());
    assert!(g.status().gateway.unwrap().draining);
    assert!(!g.drain(false, false).unwrap());
    // Nothing waits, so nothing is ended; an unknown run is said.
    assert_eq!(g.end_waiting(None, true).unwrap(), 0);
    assert_eq!(g.end_waiting_planned(None, None).unwrap_err().kind, ErrorKind::Invalid, "nothing to ask about");
    assert_eq!(g.cancel_run_planned("00000000", None).unwrap_err().kind, ErrorKind::Invalid);
    assert!(g.prune_keys_planned(None).unwrap_err().message.starts_with("Remove the 3 revoked keys"));
    assert_eq!(g.cancel_run("00000000", true).unwrap_err().kind, ErrorKind::Failed);

    // The limits: read, one changed (asked first), not saved (the gateway has no --config).
    let view = g.limits().unwrap();
    assert!(view.config_file.is_none());
    assert!(view.limits.iter().any(|l| l.name == "max-tools" && l.live && l.value == "128"));
    let ask = g.set_limit_planned("max-tools", "64", false, None).unwrap_err();
    assert!(ask.message.contains("from 128 tools to 64 tools"), "{}", ask.message);
    let done = g.set_limit_planned("max-tools", "64", false, ask.plan.as_deref()).unwrap();
    assert!(done.saved_to.is_none());
    assert_eq!(g.status().gateway.unwrap().limits["max-tools"], 64);

    // A key's own limits, changed in place: the same key works, held to them.
    use model_gateway::keys::KeyMode;
    let made =
        g.create_key(&NewKey { label: "editme".into(), claude_mode: KeyMode::Cli, ..Default::default() }).unwrap();
    let mode = || g.keys().unwrap().keys.into_iter().find(|k| k.label == "editme").unwrap().claude_mode;
    assert_eq!(mode(), KeyMode::Cli);
    let edit = model_gateway::panel::KeyEdit {
        name: "editme".into(),
        max_runs: Some(3),
        routes: Some(vec!["messages".into()]),
        ..Default::default()
    };
    let ask = g.update_key_planned(&edit, None).unwrap_err();
    assert_eq!(ask.kind, ErrorKind::Confirm);
    assert!(g.update_key_planned(&edit, ask.plan.as_deref()).unwrap().note.starts_with("changed the limits of editme"));
    let k = g.keys().unwrap().keys.into_iter().find(|k| k.label == "editme").unwrap();
    assert_eq!(k.limits, "max 3 runs; routes messages; Claude cli");
    for new in [KeyMode::Json, KeyMode::Inherit] {
        let change = model_gateway::panel::KeyEdit { claude_mode: Some(new), ..edit.clone() };
        let ask = g.update_key_planned(&change, None).unwrap_err();
        assert!(ask.message.contains("Claude mode from"));
        g.update_key_planned(&change, ask.plan.as_deref()).unwrap();
        assert_eq!(mode(), new);
    }
    assert_ne!(gateway.chat(Some(&made.key), &hello()).status, 200, "chat is not one of its routes now");
}

#[test]
fn the_panel_works_on_this_machines_gateway() {
    let files = unique_dir();
    let (gateway, keys, state) = start(&files);
    // Without --keys it finds the file the running gateway uses.
    let g = Gateway::local(state.clone(), None);
    assert!(!g.is_remote());
    exercise(&g, &gateway, &keys);

    // Cloudflare, with the zone of the tests' own making: a recent address is marked with what blocks it.
    let zone = FakeZone::with(vec![cf::other_rule()]);
    let g = g.with_cloudflare(Some(cf::settings("unused")), Arc::new(Direct(zone.clone())));
    let fw = g.firewall().unwrap();
    assert_eq!((fw.block.state, fw.other_rules), ("none", 1));
    let ask = g.change_list(List::Block, "203.0.113.0/24", true, false, false).unwrap_err();
    assert!(
        ask.kind == ErrorKind::Confirm && ask.message.starts_with("Block 203.0.113.0/24 at Cloudflare?"),
        "{ask:?}"
    );
    assert!(zone.ours().is_none(), "asking changed nothing");
    let fw = g.change_list(List::Block, "203.0.113.0/24", true, false, true).unwrap();
    assert_eq!(fw.block.addresses, ["203.0.113.0/24"]);
    assert!(fw.note.unwrap().starts_with("blocked 203.0.113.0/24 at Cloudflare"));
    let visitor = |g: &Gateway| g.recent().unwrap().visitors.into_iter().find(|v| v.address == "203.0.113.9").unwrap();
    assert_eq!(visitor(&g).blocked_by.as_deref(), Some("203.0.113.0/24"));
    let fw = g.change_list(List::Block, "203.0.113.0/24", false, false, true).unwrap();
    assert_eq!(fw.block.state, "none");
    assert_eq!(visitor(&g).blocked_by, None);
    // Tied to the plan: what Cloudflare held when the operator was asked. A change made at
    // Cloudflare meanwhile (here: a block of another address) makes the old answer refused.
    let ask = g.change_list_planned(List::Allow, "198.51.100.4", true, false, None).unwrap_err();
    assert!(ask.plan.is_some() && ask.warnings.iter().any(|w| w.contains("will be refused at Cloudflare")), "{ask:?}");
    g.change_list(List::Block, "192.0.2.1", true, false, true).unwrap();
    let refused = g.change_list_planned(List::Allow, "198.51.100.4", true, false, ask.plan.as_deref()).unwrap_err();
    assert!(refused.message.starts_with("It changed since you were asked"), "{}", refused.message);
    assert!(zone.allow_rule().is_none());
    g.change_list(List::Block, "192.0.2.1", false, false, true).unwrap();
    // The allow list: the first address is asked with what it means for every other one.
    let ask = g.change_list(List::Allow, "198.51.100.4", true, false, false).unwrap_err();
    assert!(ask.kind == ErrorKind::Confirm && ask.message.contains("refuse every other address"), "{ask:?}");
    let fw = g.change_list(List::Allow, "198.51.100.4", true, false, true).unwrap();
    assert_eq!(
        (fw.allow.state, fw.allow.addresses.clone(), fw.block.state),
        ("ours", vec!["198.51.100.4".into()], "none")
    );
    let v = visitor(&g);
    assert!(v.outside_allow_list && v.allowed_by.is_none(), "{v:?}");
    g.change_list(List::Allow, "203.0.113.9", true, false, true).unwrap();
    let v = visitor(&g);
    assert!(!v.outside_allow_list && v.allowed_by.as_deref() == Some("203.0.113.9"), "{v:?}");
    let e = g.change_list(List::Allow, "203.0.113.9", false, true, true).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Invalid);
    for address in ["203.0.113.9", "198.51.100.4"] {
        g.change_list(List::Allow, address, false, false, true).unwrap();
    }
    assert!(!visitor(&g).outside_allow_list);
    assert_eq!(zone.rules(), [cf::other_rule()], "the other rule, untouched");

    // The gateway stops: a status that says so, and the files still work.
    gateway.stop();
    let status = g.status();
    assert_eq!(status.conn, Conn::NotRunning, "{:?}", status.problem);
    assert_eq!(g.recent().unwrap_err().kind, ErrorKind::NotRunning);
    assert!(!g.usage(7).unwrap().live);
    let g = Gateway::local(state, Some(keys));
    assert_eq!(g.keys().unwrap().keys.len(), 4, "three revoked and the edited one");
    let _ = std::fs::remove_dir_all(files);
}

#[test]
fn the_panel_works_on_a_gateway_on_another_machine() {
    let files = unique_dir();
    let (gateway, keys, state) = start(&files);
    let g = Gateway::remote(remote(&state, &[]));
    assert!(g.is_remote());
    assert_eq!(g.connect().unwrap().as_deref(), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(g.location().remote.as_deref(), Some("me@far.example"));
    exercise(&g, &gateway, &keys);
    // A label with a space cannot cross as one word.
    let e = g.create_key(&NewKey { label: "my phone".into(), ..Default::default() }).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Invalid);
    let list = g.keys().unwrap();
    assert!(list.from_gateway && list.file.is_some());

    // The far gateway stops: ssh still gets there, and the panel says that it is not running.
    gateway.stop();
    assert_eq!(g.status().conn, Conn::NotRunning);
    assert_eq!(g.usage(1).unwrap_err().kind, ErrorKind::NotRunning, "the far usage file is not here to read");
    g.close();

    // The connection itself drops: unreachable, then up again by itself.
    let (gateway, _, _) = start(&files);
    let g = Gateway::remote(remote(&state, &["FakeDieAfter=2"]));
    assert_eq!(g.status().conn, Conn::Up);
    let lost = g.status();
    assert_eq!(lost.conn, Conn::Unreachable, "{:?}", lost.problem);
    assert_eq!(g.runs().unwrap_err().kind, ErrorKind::Unreachable);
    let started = Instant::now();
    while g.status().conn != Conn::Up {
        assert!(started.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(200));
    }
    // ssh that cannot log in: said with what to do.
    let denied = Gateway::remote(remote(&state, &["FakeMode=denied"]));
    let status = denied.status();
    assert!(status.conn == Conn::Unreachable && status.problem.unwrap().contains("ssh-copy-id"));
    gateway.stop();
    let _ = std::fs::remove_dir_all(files);
}
