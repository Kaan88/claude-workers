//! Cloudflare Access, against the tests' own account (see `support/cf.rs`): the view of the
//! applications of the gateway's hostname and the account's reusable policies, and the one write
//! there is, the list of policies of such an application. Nothing here talks to Cloudflare.

mod support;

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use model_gateway::access;
use model_gateway::panel::{ErrorKind, Gateway};
use serde_json::{json, Value};
use support::cf::*;
use support::*;

fn names(policies: &[access::Policy]) -> Vec<&str> {
    policies.iter().map(|p| p.name.as_str()).collect()
}

/// The requests that were not reads.
fn writes(zone: &FakeZone) -> Vec<String> {
    zone.seen().into_iter().filter(|r| !r.starts_with("GET ")).collect()
}

#[test]
fn the_view_shows_the_applications_of_the_hostname_and_the_reusable_policies() {
    let zone = FakeZone::with(vec![other_rule()]);
    let (direct, s) = (Direct(zone.clone()), settings("unused"));
    let view = access::read(&direct, &s).unwrap();
    assert_eq!((view.account.as_str(), view.host.as_str(), view.note.as_ref()), (ACCOUNT, HOST, None));
    assert_eq!(view.apps.len(), 1, "only the gateway's application, not the shop's");
    let app = &view.apps[0];
    assert_eq!((app.id.as_str(), app.name.as_str(), app.kind.as_str()), (APP, "kweb-bridge api", "self_hosted"));
    assert!(app.domains.contains(&format!("{HOST}/v1/*")) && app.domains.contains(&format!("{HOST}/healthz")));
    assert_eq!(names(&app.policies), ["ips"]);
    let ips = &app.policies[0];
    assert_eq!((ips.decision.as_str(), ips.reusable, ips.precedence), ("bypass", true, Some(1)));
    assert_eq!(ips.include, ["ip 203.0.113.9/32", "ip 198.51.100.0/24"]);
    assert_eq!(ips.summary, "bypass: 2 IP addresses or ranges");
    assert_eq!(names(&view.policies), ["ips", "everyone", "nobody"]);
    assert!(view.policies[1].everyone && view.policies[1].lets_in && !view.policies[2].lets_in);
    let text = access::view_text(&view);
    assert!(text.contains("application \"kweb-bridge api\"") && text.contains("include: ip 203.0.113.9/32"), "{text}");
    assert!(writes(&zone).is_empty(), "reading writes nothing");

    // Many applications, in pages: all are read.
    {
        let mut apps = zone.apps.lock().unwrap();
        for n in 0..120 {
            let mut a = other_app();
            a["id"] = json!(format!("aaaaaaaa-0000-4000-8000-{n:012}"));
            apps.insert(0, a);
        }
    }
    assert_eq!(access::read(&direct, &s).unwrap().apps.len(), 1);
    assert!(zone.seen().iter().any(|r| r.contains("access/apps?page=3&per_page=50")), "{:?}", zone.seen());

    // A token that may not read Access: said plainly, with the permission it needs.
    *zone.access_mode.lock().unwrap() = Mode::Forbidden;
    let e = access::read(&direct, &s).unwrap_err();
    assert!(e.contains("(403)") && e.contains("Access: Apps and Policies > Read") && e.contains(ACCOUNT), "{e}");
    // No account: how to give one.
    let mut without = settings("unused");
    without.account = None;
    assert!(access::read(&direct, &without).unwrap_err().contains("--cloudflare-account"));
    // No application covers the hostname: said, as what it means.
    *zone.access_mode.lock().unwrap() = Mode::Full;
    zone.apps.lock().unwrap().retain(|a| a["id"] != APP);
    let view = access::read(&direct, &s).unwrap();
    assert!(view.apps.is_empty() && view.note.unwrap().contains("does not guard it"));
}

#[test]
fn only_the_policies_of_the_gateways_application_are_written_after_a_backup() {
    let zone = FakeZone::with(vec![other_rule()]);
    let (direct, s) = (Direct(zone.clone()), settings("unused"));
    let backups = unique_dir().join("model-gateway");
    let before = zone.app(APP).unwrap();
    let other_before = serde_json::to_string(&zone.app(OTHER_APP).unwrap()).unwrap();
    let policies_before = zone.policies.lock().unwrap().clone();
    let plan = |chosen: &[&str]| {
        let chosen: Vec<String> = chosen.iter().map(|c| c.to_string()).collect();
        access::plan(&direct, &s, None, &chosen, &backups)
    };

    // Refused before anything is written: none, an unknown one, one named twice, an application not there.
    for (chosen, said) in [
        (&[][..], "at least one policy"),
        (&["nope"][..], "is not a reusable Access policy"),
        (&["ips", "IPS"][..], "named twice"),
    ] {
        let e = plan(chosen).err().unwrap();
        assert!(matches!(&e, access::NotPlanned::Choice(m) if m.contains(said)), "{e:?}");
    }
    let e = access::plan(&direct, &s, Some("shop admin"), &["ips".into()], &backups).err().unwrap();
    assert!(matches!(&e, access::NotPlanned::Choice(m) if m.contains("no Access application")), "{e:?}");

    // The question: what changes, and the warnings.
    let p = plan(&["ips", EVERYONE]).unwrap();
    assert!(p.question.starts_with("Set the policies of the Access application \"kweb-bridge api\""), "{}", p.question);
    assert!(p.question.contains("1. ips (bypass: 2 IP addresses or ranges); 2. everyone (bypass: everyone)"));
    assert!(p.question.contains("It has now: 1. ips") && p.question.contains("the other applications"));
    assert!(
        p.warnings.iter().any(|w| w.starts_with("everyone includes everyone") && w.contains("only guard")),
        "{:?}",
        p.warnings
    );
    assert!(!p.question.contains("WARNING"), "the warnings are apart from the question");
    assert!(p.question.contains(&backups.display().to_string()));
    let p = plan(&["nobody"]).unwrap();
    assert!(p.warnings.iter().any(|w| w.starts_with("none of these policies lets anyone in")), "{:?}", p.warnings);
    assert!(!p.warnings.iter().any(|w| w.contains("includes everyone")), "a deny of everyone opens nothing");
    assert!(writes(&zone).is_empty(), "planning writes nothing");

    // Carried out: a backup, one PUT of the application, a read back.
    let p = plan(&["everyone", "ips"]).unwrap();
    let changed = access::apply(&direct, &s, &p, &backups).unwrap();
    assert_eq!(names(&changed.app.policies), ["everyone", "ips"]);
    assert_eq!(writes(&zone), [format!("PUT accounts/{ACCOUNT}/access/apps/{APP}")]);
    let put = zone.puts.lock().unwrap()[0].clone();
    assert_eq!(put["policies"], json!([{"id": EVERYONE, "precedence": 1}, {"id": IPS, "precedence": 2}]));
    for field in ["id", "uid", "aud", "created_at", "updated_at"] {
        assert!(put.get(field).is_none(), "{field} is not sent");
    }
    // Everything else of the application is sent back as it was.
    let mut expected = before.clone();
    for field in ["id", "uid", "aud", "created_at", "updated_at", "policies"] {
        expected.as_object_mut().unwrap().remove(field);
    }
    let mut sent = put.clone();
    sent.as_object_mut().unwrap().remove("policies");
    assert_eq!(sent, expected);
    // The backup: the application as it was, in a file of the operator's own.
    let backup = Path::new(&changed.backup);
    assert!(backup.starts_with(&backups) && changed.note.contains(&changed.backup));
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(backup).unwrap()).unwrap();
    assert_eq!(saved, before);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(backup).unwrap().permissions().mode() & 0o077, 0);
    }
    // Nothing else changed: the other application, the policies themselves, the custom rules.
    assert_eq!(serde_json::to_string(&zone.app(OTHER_APP).unwrap()).unwrap(), other_before);
    assert_eq!(*zone.policies.lock().unwrap(), policies_before);
    assert_eq!(zone.rules(), [other_rule()]);
    assert!(!zone.seen().iter().any(|r| r.starts_with("POST ") || r.starts_with("DELETE ") || r.starts_with("PATCH ")));

    // A token that may read but not edit Access: said, with where the backup is; nothing changed.
    *zone.access_mode.lock().unwrap() = Mode::ReadOnly;
    let p = plan(&["ips"]).unwrap();
    let e = access::apply(&direct, &s, &p, &backups).unwrap_err();
    assert!(e.contains("(403)") && e.contains("Access: Apps and Policies > Edit") && e.contains("saved to"), "{e}");
    assert_eq!(names(&access::read(&direct, &s).unwrap().apps[0].policies), ["everyone", "ips"]);
    let _ = std::fs::remove_dir_all(backups.parent().unwrap());
}

#[test]
fn the_panel_asks_and_names_the_application_when_several_cover_the_hostname() {
    let zone = FakeZone::with(vec![]);
    let backups = unique_dir();
    let g = Gateway::local(backups.join("state"), None)
        .with_cloudflare(Some(settings("unused")), Arc::new(Direct(zone.clone())))
        .with_backup_dir(backups.clone());
    assert_eq!(g.location().backup_dir.as_deref(), Some(backups.display().to_string().as_str()));
    let view = g.access().unwrap();
    assert_eq!(view.apps.len(), 1);
    let ask = g.set_access_policies(None, &["ips".into(), "everyone".into()], false).unwrap_err();
    assert_eq!(ask.kind, ErrorKind::Confirm);
    assert!(ask.message.contains("includes everyone"), "{}", ask.message);
    assert_eq!(g.set_access_policies(None, &[], true).unwrap_err().kind, ErrorKind::Invalid);
    assert!(writes(&zone).is_empty());
    let changed = g.set_access_policies(None, &[IPS.into(), "everyone".into()], true).unwrap();
    assert_eq!(names(&changed.app.policies), ["ips", "everyone"]);

    // A second application for the hostname: it must be named.
    let mut second = gateway_app();
    second["id"] = json!("22222222-519a-43d8-bc7f-7e5c963a8389");
    second["name"] = json!("kweb-bridge health");
    zone.apps.lock().unwrap().push(second);
    let e = g.set_access_policies(None, &["ips".into()], true).unwrap_err();
    assert!(e.kind == ErrorKind::Invalid && e.message.contains("name one"), "{e:?}");
    let changed = g.set_access_policies(Some("kweb-bridge health"), &["ips".into()], true).unwrap();
    assert_eq!(changed.app.id, "22222222-519a-43d8-bc7f-7e5c963a8389");
    assert_eq!(names(&g.access().unwrap().apps[0].policies), ["ips", "everyone"], "the first one, untouched");

    // Access refused: said as that kind.
    *zone.access_mode.lock().unwrap() = Mode::Forbidden;
    let e = g.access().unwrap_err();
    assert!(e.kind == ErrorKind::Failed && e.message.contains("(403)"), "{e:?}");
    // Without an account: not set up.
    let mut without = settings("unused");
    without.account = None;
    let g = Gateway::local(backups.join("state"), None).with_cloudflare(Some(without), Arc::new(Direct(zone)));
    assert_eq!(g.access().unwrap_err().kind, ErrorKind::NotSetUp);
    let _ = std::fs::remove_dir_all(backups);
}

#[test]
fn the_access_command_shows_and_sets_the_policies_with_the_systems_curl() {
    if !has_curl() {
        eprintln!("no curl on this machine: the command's own calls are not tested here");
        return;
    }
    let dir = unique_dir();
    let token_file = dir.join("cf-token");
    model_gateway::keys::write_private(&token_file, format!("{TOKEN}\n").as_bytes()).unwrap();
    // The operator's config file names everything; the backup goes beside it.
    let conf_dir = dir.join("conf");
    std::fs::create_dir_all(&conf_dir).unwrap();
    let config = conf_dir.join("operator.conf");
    let zone = FakeZone::with(vec![other_rule()]);
    let served = serve(zone.clone());
    std::fs::write(
        &config,
        format!(
            "cloudflare-zone = {ZONE}\ncloudflare-host = {HOST}\ncloudflare-account = {ACCOUNT}\n\
             cloudflare-api = {}\ncloudflare-token-file = {}\n",
            served.base(),
            token_file.display()
        ),
    )
    .unwrap();
    let run = |args: &[&str], input: &str| {
        use std::io::Write;
        let mut child = operator_command()
            .args(args)
            .arg("--config")
            .arg(&config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let (ok, out, err) = run(&["access"], "");
    assert!(ok, "{err}");
    assert!(
        out.contains("application \"kweb-bridge api\"") && out.contains("reusable policies of the account"),
        "{out}"
    );
    let (ok, out, _) = run(&["access", "--json"], "");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert!(ok && v["apps"][0]["policies"][0]["name"] == "ips", "{v}");

    // It asks; no is no.
    let (ok, out, err) = run(&["access", "policies", "ips", "everyone"], "n\n");
    assert!(ok && out.contains("nothing was changed") && err.contains("includes everyone"), "{out}{err}");
    assert!(writes(&zone).is_empty());
    let (ok, out, err) = run(&["access", "policies", "everyone", "ips"], "y\n");
    assert!(ok, "{err}");
    assert!(out.contains("now has the policies everyone, ips") && out.contains("saved before to"), "{out}");
    let backups: Vec<_> = std::fs::read_dir(&conf_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("access-app-73ded50f-"))
        .collect();
    assert_eq!(backups.len(), 1, "one backup beside operator.conf");
    let (ok, _, err) = run(&["access", "policies", "ips", "--yes"], "");
    assert!(ok, "{err}");
    assert_eq!(zone.app(APP).unwrap()["policies"].as_array().unwrap().len(), 1);
    for (args, said) in [
        (&["access", "policies"][..], "at least one policy"),
        (&["access", "policies", "nope", "--yes"][..], "is not a reusable Access policy"),
        (&["access", "frobnicate"][..], "access takes"),
        (&["access", "--yes"][..], "go with `access policies`"),
        (&["access", "--cloudflare-account", "xyz"][..], "32 hex digits"),
    ] {
        let (ok, _, err) = run(args, "");
        assert!(!ok && err.contains(said), "{args:?}: {err}");
    }
    assert!(!zone.seen().iter().any(|r| r.starts_with("POST ") || r.starts_with("DELETE ")));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn only_a_self_hosted_application_of_this_host_alone_is_written_and_a_backup_is_never_overwritten() {
    let zone = FakeZone::with(vec![]);
    let (direct, s) = (Direct(zone.clone()), settings("unused"));
    let backups = unique_dir();
    let chosen = vec!["ips".to_string()];
    let edit = |f: &dyn Fn(&mut Value)| {
        let mut apps = zone.apps.lock().unwrap();
        f(apps.iter_mut().find(|a| a["id"] == APP).unwrap());
    };
    // An application that also guards another host: refused unless it is named, then warned of.
    edit(&|a| a["self_hosted_domains"].as_array_mut().unwrap().push(json!("shop.example.org/admin")));
    let e = access::plan(&direct, &s, None, &chosen, &backups).err().unwrap();
    assert!(matches!(&e, access::NotPlanned::Choice(m) if m.contains("also covers shop.example.org/admin")), "{e:?}");
    let p = access::plan(&direct, &s, Some(APP), &chosen, &backups).unwrap();
    assert!(p.warnings.iter().any(|w| w.contains("also covers shop.example.org/admin")), "{:?}", p.warnings);
    // An application that is not self-hosted is never written, named or not.
    edit(&|a| {
        a["self_hosted_domains"].as_array_mut().unwrap().pop();
        a["type"] = json!("saas");
    });
    let e = access::plan(&direct, &s, Some(APP), &chosen, &backups).err().unwrap();
    assert!(matches!(&e, access::NotPlanned::Choice(m) if m.contains("not self_hosted")), "{e:?}");
    edit(&|a| a["type"] = json!("self_hosted"));
    assert!(writes(&zone).is_empty());
    // Two changes in the same second: two backups, neither in the other's place.
    let p = access::plan(&direct, &s, None, &chosen, &backups).unwrap();
    let first = access::apply(&direct, &s, &p, &backups).unwrap();
    let second = access::apply(&direct, &s, &p, &backups).unwrap();
    assert_ne!(first.backup, second.backup);
    let before = std::fs::read(&first.backup).unwrap();
    let e = model_gateway::keys::write_mine_new(Path::new(&first.backup), b"{}").unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&first.backup).unwrap(), before, "a backup is never overwritten");
    let _ = std::fs::remove_dir_all(backups);
}

#[test]
fn a_change_is_done_only_as_it_was_asked() {
    let zone = FakeZone::with(vec![]);
    let backups = unique_dir();
    let g = Gateway::local(backups.join("state"), None)
        .with_cloudflare(Some(settings("unused")), Arc::new(Direct(zone.clone())))
        .with_backup_dir(backups.clone());
    let chosen = vec!["everyone".to_string(), "ips".to_string()];
    let ask = g.set_access_policies_planned(None, &chosen, None).unwrap_err();
    assert_eq!(ask.kind, ErrorKind::Confirm);
    let token = ask.plan.clone().expect("a plan's token");
    assert!(!ask.message.contains("WARNING") && ask.warnings.iter().any(|w| w.contains("includes everyone")));
    let json = serde_json::to_value(&ask).unwrap();
    assert!(json["plan"] == token.as_str() && json["warnings"].is_array(), "{json}");
    // Someone changes the application meanwhile: the old answer is refused, and asked anew.
    {
        let mut apps = zone.apps.lock().unwrap();
        let app = apps.iter_mut().find(|a| a["id"] == APP).unwrap();
        app["policies"] = json!([]);
        app["updated_at"] = json!("2026-12-03T12:30:00Z");
    }
    let again = g.set_access_policies_planned(None, &chosen, Some(&token)).unwrap_err();
    assert_eq!(again.kind, ErrorKind::Confirm);
    assert!(again.message.starts_with("It changed since you were asked; look again."), "{}", again.message);
    assert_ne!(again.plan.as_deref(), Some(token.as_str()));
    assert!(writes(&zone).is_empty());
    assert_eq!(
        g.set_access_policies_planned(None, &chosen, Some("0000000000000000")).unwrap_err().kind,
        ErrorKind::Confirm
    );
    let done = g.set_access_policies_planned(None, &chosen, again.plan.as_deref()).unwrap();
    assert_eq!(names(&done.app.policies), ["everyone", "ips"]);
    let _ = std::fs::remove_dir_all(backups);
}
