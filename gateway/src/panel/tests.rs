//! The panel's own logic without a gateway: what it says when none runs, that nothing is done
//! without `confirm`, and the checks of a new key. With a running gateway: `tests/panel.rs`.

use super::*;

fn dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gateway-panel-{}", crate::secret::random_hex(6).unwrap()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn no_gateway_is_a_status_and_the_files_still_work() {
    let dir = dir();
    let keys = dir.join("keys.json");
    let g = Gateway::local(dir.join("state"), Some(keys.clone()));
    let status = g.status();
    assert_eq!(status.conn, Conn::NotRunning);
    assert!(status.gateway.is_none() && status.problem.unwrap().contains("no gateway is running"));
    assert_eq!(g.runs().unwrap_err().kind, ErrorKind::NotRunning);
    assert_eq!(g.public().unwrap_err().kind, ErrorKind::NotRunning);
    // Keys and usage are read from the files.
    let made = g.create_key(&NewKey { label: "phone".into(), max_runs: Some(2), ..Default::default() }).unwrap();
    assert!(made.key.starts_with("kweb_") && made.note.contains("No gateway answered"), "{made:?}");
    let list = g.keys().unwrap();
    assert_eq!(list.keys.len(), 1);
    assert_eq!((list.keys[0].label.as_str(), list.keys[0].limits.as_str()), ("phone", "max 2 runs"));
    assert!(!serde_json::to_string(&list).unwrap().contains(&made.key), "a list never holds a key");
    let usage = g.usage(7).unwrap();
    assert!(!usage.live && usage.total.requests == 0);
    // A space in a label is fine on this machine.
    assert!(g.create_key(&NewKey { label: "my laptop".into(), ..Default::default() }).is_ok());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn what_cannot_be_undone_is_asked_first() {
    let dir = dir();
    let keys = dir.join("keys.json");
    let g = Gateway::local(dir.join("state"), Some(keys.clone()));
    let made = g.create_key(&NewKey { label: "phone".into(), ..Default::default() }).unwrap();
    let asked = |r: Result<()>| {
        let e = r.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Confirm, "{e:?}");
        e.message
    };
    let q = asked(g.revoke_key("phone", false).map(|_| ()));
    assert!(q.starts_with("Revoke the key phone?") && q.contains("cannot be undone"), "{q}");
    let q = asked(g.rotate_key("phone", None, false).map(|_| ()));
    assert!(q.starts_with("Rotate the key phone?") && q.contains("revoked at once"), "{q}");
    assert!(asked(g.prune_keys(false).map(|_| ())).starts_with("Remove the revoked keys"));
    assert!(asked(g.cancel_run("abcd1234", false)).starts_with("Cancel run abcd1234?"));
    assert!(asked(g.end_waiting(None, false).map(|_| ())).starts_with("End every run that waits"));
    assert!(asked(g.drain(true, false).map(|_| ())).starts_with("Drain the gateway?"));
    // Nothing was done: the key still works.
    let file = KeyFile::load(&keys).unwrap();
    assert!(matches!(file.check(made.key.as_bytes(), keys::now()), crate::keys::Check::Valid(_)));
    // Confirmed, it is done.
    let rotated = g.rotate_key("phone", Some(30), true).unwrap();
    assert_ne!(rotated.key, made.key);
    assert!(rotated.expires.is_some());
    assert!(g.revoke_key("phone", true).unwrap().note.starts_with("revoked phone"));
    assert_eq!(g.revoke_key("phone", true).unwrap_err().kind, ErrorKind::Invalid);
    assert!(g.prune_keys(true).unwrap().note.starts_with("removed 2 revoked keys"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_new_key_is_checked_before_the_file_is_touched() {
    let dir = dir();
    let keys = dir.join("keys.json");
    let g = Gateway::local(dir.join("state"), Some(keys.clone()));
    let key = |label: &str, f: &dyn Fn(&mut NewKey)| {
        let mut new = NewKey { label: label.into(), ..Default::default() };
        f(&mut new);
        g.create_key(&new)
    };
    for (made, said) in [
        (key("", &|_| {}), "a label is"),
        (key("key-file", &|_| {}), "own names"),
        (key("deadbeef", &|_| {}), "key's id"),
        (key("x", &|n| n.expires_days = Some(0)), "expiry"),
        (key("x", &|n| n.max_runs = Some(5000)), "max runs"),
        (key("x", &|n| n.routes = Some(vec!["admin".into()])), "routes are"),
        (key("x", &|n| n.models = Some(vec!["haiku --routes".into()])), "models are"),
        (key("x", &|n| n.models = Some(vec![])), "models are"),
    ] {
        let e = made.unwrap_err();
        assert!(e.kind == ErrorKind::Invalid && e.message.contains(said), "{e:?}");
    }
    assert!(!keys.exists(), "nothing was written");
    let made = key("x", &|n| {
        n.models = Some(vec![" haiku ".into(), "sonnet".into()]);
        n.routes = Some(vec!["chat".into()]);
        n.expires_days = Some(10);
    })
    .unwrap();
    assert!(made.expires.is_some());
    let k = &g.keys().unwrap().keys[0];
    assert_eq!(k.limits, "models haiku,sonnet; routes chat");
    // The JSON a web page gets for a new key: refused when it holds what is not an option.
    assert!(serde_json::from_str::<NewKey>(r#"{"label": "a", "hash": "x"}"#).is_err());
    let _ = std::fs::remove_dir_all(dir);
}

/// A zone that answers every read with the same ruleset and refuses every write.
struct ReadOnlyZone(Value);

impl Transport for ReadOnlyZone {
    fn send(
        &self,
        _: &Settings,
        method: &str,
        _: &str,
        _: Option<&str>,
    ) -> std::result::Result<cloudflare::Response, String> {
        if method != "GET" {
            return Ok(cloudflare::Response { status: 403, body: "{}".into() });
        }
        let body = json!({"success": true, "result": {"id": "r1", "rules": self.0.clone()}});
        Ok(cloudflare::Response { status: 200, body: body.to_string() })
    }
}

#[test]
fn cloudflare_is_asked_with_the_exact_change_and_marks_the_recent_addresses() {
    let dir = dir();
    let g = Gateway::local(dir.join("state"), None);
    assert_eq!(g.firewall().unwrap_err().kind, ErrorKind::NotSetUp);
    assert!(g.location().cloudflare_note.unwrap().contains("--cloudflare-zone"));
    let settings = Settings {
        token: crate::secret::Secret::new("test-token-AbCdEf0123456789_not-real-0000".into()),
        zone: "0123456789abcdef0123456789abcdef".into(),
        host: "gateway.example.org".into(),
        account: None,
        api: cloudflare::API.into(),
    };
    let rule = json!({"id": "x1", "action": "block", "enabled": true, "description": cloudflare::DESCRIPTION,
        "expression": "(http.host eq \"gateway.example.org\" and ip.src in {203.0.113.0/24})"});
    let g = g.with_cloudflare(Some(settings), Arc::new(ReadOnlyZone(json!([rule]))));
    assert!(g.location().cloudflare_note.is_none());
    let fw = g.firewall().unwrap();
    assert_eq!(
        (fw.block.state, fw.block.addresses.clone(), fw.other_rules),
        ("ours", vec!["203.0.113.0/24".into()], 0)
    );
    let e = g.change_list(List::Block, "198.51.100.4", true, false, false).unwrap_err();
    assert_eq!(e.kind, ErrorKind::Confirm);
    assert!(
        e.message.starts_with("Block 198.51.100.4 at Cloudflare? This changes the gateway's block rule"),
        "{}",
        e.message
    );
    assert_eq!(g.change_list(List::Block, "203.0.113.9", true, false, false).unwrap_err().kind, ErrorKind::Invalid);
    assert_eq!(g.change_list(List::Block, "example.org", true, false, true).unwrap_err().kind, ErrorKind::Invalid);
    let e = g.change_list(List::Block, "198.51.100.4", true, false, true).unwrap_err();
    assert!(e.kind == ErrorKind::Failed && e.message.contains("(403)"), "{e:?}");
    let _ = std::fs::remove_dir_all(dir);
}

/// An older gateway says nothing of idle runs and counts them as waiting; that stays readable.
#[test]
fn idle_runs_are_told_from_waiting_ones_where_the_gateway_says_so() {
    let run = |idle: serde_json::Value| serde_json::json!({"id": "a", "parked_secs": 5, "idle": idle});
    let of = |v: serde_json::Value| {
        let g = super::types::Running::of(&v);
        (g.waiting_for_tools, g.idle, g.runs.iter().map(|r| r.idle).collect::<Vec<_>>())
    };
    let new = serde_json::json!({"parked": 3, "idle": 1, "runs": [run(true.into()), run(false.into())]});
    assert_eq!(of(new), (2, 1, vec![true, false]));
    let old = serde_json::json!({"parked": 3, "runs": [{"id": "a", "parked_secs": 5}]});
    assert_eq!(of(old), (3, 0, vec![false]));
}
