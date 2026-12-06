//! Blocking addresses at Cloudflare, against a zone of the tests' own making (see
//! `support/cf.rs`). The real Cloudflare API is never called: the first half of these tests
//! reaches the fake zone through the gateway's `Transport` trait, the second half runs the real
//! `blocked`, `block` and `unblock` commands, which run the system's curl against the same fake
//! zone behind an HTTP server on 127.0.0.1.

mod support;

use std::path::Path;
use std::process::Stdio;

use model_gateway::cloudflare::{self, List, Net, Rule, ALLOW_DESCRIPTION, DESCRIPTION};
use serde_json::{json, Value};
use support::cf::*;
use support::*;

fn net(text: &str) -> Net {
    Net::parse(text).unwrap()
}

fn ours(expression: &str) -> Value {
    json!({"id": "1111222233334444aaaabbbbccccdddd", "version": "2", "action": "block", "enabled": true,
        "description": DESCRIPTION, "expression": expression})
}

/// The writes a zone saw (everything but the reads).
fn writes(zone: &FakeZone) -> Vec<String> {
    zone.seen().into_iter().filter(|r| !r.starts_with("GET ")).collect()
}

#[test]
fn one_rule_of_its_own_is_added_changed_and_deleted_and_no_other_is_touched() {
    let zone = FakeZone::with(vec![other_rule()]);
    let other_before = serde_json::to_string(&zone.rules()[0]).unwrap();
    let (direct, s) = (Direct(zone.clone()), settings("unused"));
    let other_is_untouched = || {
        let rules = zone.rules();
        let other = rules.iter().find(|r| r["description"] == "shop: challenge abroad").expect("the other site's rule");
        assert_eq!(serde_json::to_string(other).unwrap(), other_before, "byte for byte");
    };

    // Nothing of the gateway's yet.
    let before = cloudflare::read(&direct, &s).unwrap();
    assert_eq!((before.ruleset.as_str(), &before.block, before.others), (RULESET, &Rule::None, 1));
    assert!(cloudflare::snapshot_text(&before, List::Block, &s)
        .starts_with("no address is blocked at Cloudflare for gateway.example.org"));

    // The first address adds the rule: one POST of one rule.
    let now = cloudflare::change(&direct, &s, List::Block, net("203.0.113.9"), true, false).unwrap();
    assert_eq!(now.nets(List::Block), [net("203.0.113.9")]);
    assert_eq!(writes(&zone), [format!("POST zones/{ZONE}/rulesets/{RULESET}/rules")]);
    let rule = zone.ours().unwrap();
    assert_eq!(
        (rule["description"].as_str(), rule["action"].as_str(), rule["enabled"].as_bool(), rule["expression"].as_str()),
        (
            Some(DESCRIPTION),
            Some("block"),
            Some(true),
            Some("(http.host eq \"gateway.example.org\" and ip.src in {203.0.113.9})")
        )
    );
    let id = rule["id"].as_str().unwrap().to_string();
    other_is_untouched();
    assert_eq!(zone.rules().len(), 2);

    // More addresses change that one rule: a PATCH on it each time.
    cloudflare::change(&direct, &s, List::Block, net("2001:db8:1:2::/64"), true, false).unwrap();
    let now = cloudflare::change(&direct, &s, List::Block, net("198.51.100.4"), true, false).unwrap();
    assert_eq!(now.nets(List::Block), [net("198.51.100.4"), net("203.0.113.9"), net("2001:db8:1:2::/64")]);
    assert_eq!(
        zone.ours().unwrap()["expression"],
        "(http.host eq \"gateway.example.org\" and ip.src in {198.51.100.4 203.0.113.9 2001:db8:1:2::/64})"
    );
    let patch = format!("PATCH zones/{ZONE}/rulesets/{RULESET}/rules/{id}");
    assert_eq!(writes(&zone)[1..], [patch.clone(), patch.clone()]);
    assert_eq!(zone.ours().unwrap()["id"], id.as_str(), "the same rule, not another");
    other_is_untouched();
    let text = cloudflare::snapshot_text(&now, List::Block, &s);
    assert!(text.contains("  203.0.113.9\n") && text.contains("3 addresses blocked."), "{text}");
    assert!(text.contains("1 other custom rule is not the gateway's and is never touched"), "{text}");

    // What does nothing is refused before anything is sent.
    let sent = writes(&zone).len();
    assert_eq!(
        cloudflare::change(&direct, &s, List::Block, net("203.0.113.9"), true, false).unwrap_err(),
        "203.0.113.9 is blocked already"
    );
    assert_eq!(
        cloudflare::change(&direct, &s, List::Block, net("192.0.2.1"), false, false).unwrap_err(),
        "192.0.2.1 is not blocked"
    );
    assert_eq!(writes(&zone).len(), sent);

    // Unblocking changes the rule, and the last address deletes it.
    cloudflare::change(&direct, &s, List::Block, net("198.51.100.4"), false, false).unwrap();
    cloudflare::change(&direct, &s, List::Block, net("2001:db8:1:2::/64"), false, false).unwrap();
    assert_eq!(
        zone.ours().unwrap()["expression"],
        "(http.host eq \"gateway.example.org\" and ip.src in {203.0.113.9})"
    );
    let now = cloudflare::change(&direct, &s, List::Block, net("203.0.113.9"), false, false).unwrap();
    assert_eq!(now.block, Rule::None);
    assert!(zone.ours().is_none(), "an empty list deletes the rule");
    assert_eq!(writes(&zone).last().unwrap(), &format!("DELETE zones/{ZONE}/rulesets/{RULESET}/rules/{id}"));
    assert_eq!(zone.rules().len(), 1);
    other_is_untouched();
    // In all of it the whole ruleset was never written.
    assert!(!zone.seen().iter().any(|r| r.starts_with("PUT ")), "{:?}", zone.seen());
    assert!(zone.seen().iter().all(|r| r.starts_with("GET ") || r.contains(&format!("/rulesets/{RULESET}/rules"))));
}

#[test]
fn refusals_of_the_api_are_explained_and_change_nothing() {
    // The token may read but not change (the owner's token today, if it lacks the permission).
    let zone = FakeZone::with(vec![other_rule()]);
    *zone.mode.lock().unwrap() = Mode::ReadOnly;
    let (direct, s) = (Direct(zone.clone()), settings("unused"));
    assert_eq!(cloudflare::read(&direct, &s).unwrap().block, Rule::None);
    let e = cloudflare::change(&direct, &s, List::Block, net("203.0.113.9"), true, false).unwrap_err();
    assert!(e.contains("(403)") && e.contains("Zone > Zone WAF > Edit") && e.contains("may read"), "{e}");
    assert_eq!(zone.rules(), [other_rule()]);

    // It may not even read.
    *zone.mode.lock().unwrap() = Mode::Forbidden;
    let e = cloudflare::read(&direct, &s).unwrap_err();
    assert!(e.contains("refused to show") && e.contains("Zone > Zone WAF > Edit"), "{e}");
    assert!(cloudflare::change(&direct, &s, List::Block, net("203.0.113.9"), true, false).is_err());

    // The rate limit.
    *zone.mode.lock().unwrap() = Mode::RateLimited;
    let e = cloudflare::read(&direct, &s).unwrap_err();
    assert!(e.contains("rate limit") && e.contains("(429)") && e.contains("wait"), "{e}");

    // A wrong token: said, and the token is in no message.
    *zone.mode.lock().unwrap() = Mode::Full;
    let mut wrong = settings("unused");
    wrong.token = model_gateway::secret::Secret::new("wrong-token-0123456789abcdefghij".into());
    let e = cloudflare::read(&direct, &wrong).unwrap_err();
    assert!(e.contains("does not accept the API token (401)") && !e.contains("wrong-token"), "{e}");
    assert!(writes(&zone).iter().all(|w| w.starts_with("POST ")), "only the refused attempts: {:?}", zone.seen());
    assert_eq!(zone.rules(), [other_rule()], "nothing was changed by any of it");

    // A zone that never had a custom rule has no ruleset: said, with what to do, and none is made.
    let empty = FakeZone::without_ruleset();
    let direct = Direct(empty.clone());
    for result in [
        cloudflare::read(&direct, &s).map(|_| ()),
        cloudflare::change(&direct, &s, List::Block, net("203.0.113.9"), true, false).map(|_| ()),
    ] {
        let e = result.unwrap_err();
        assert!(e.contains("no custom-rules ruleset yet (404)") && e.contains("Security > WAF > Custom rules"), "{e}");
    }
    assert!(writes(&empty).is_empty() && empty.ruleset.lock().unwrap().is_none(), "{:?}", empty.seen());

    // A ruleset with no rules at all, with and without the list in the answer.
    for rules in [Some(json!([])), None] {
        let zone = FakeZone::with(Vec::new());
        if rules.is_none() {
            zone.ruleset.lock().unwrap().as_mut().unwrap().as_object_mut().unwrap().remove("rules");
        }
        let read = cloudflare::read(&Direct(zone), &s).unwrap();
        assert_eq!((read.block, read.others), (Rule::None, 0));
    }
}

#[test]
fn a_rule_changed_by_hand_is_shown_and_not_overwritten_unless_that_is_said() {
    let s = settings("unused");
    for (rule, why) in [
        (
            ours("(http.host eq \"gateway.example.org\" and ip.src in {203.0.113.9}) or (ip.src eq 198.51.100.4)"),
            "after the hostname",
        ),
        (ours("(ip.geoip.country eq \"XX\")"), "does not start as the gateway writes it"),
        (
            ours("(http.host eq \"other.example.org\" and ip.src in {203.0.113.9})"),
            "for the hostname other.example.org",
        ),
        (
            {
                let mut r = ours("(http.host eq \"gateway.example.org\" and ip.src in {203.0.113.9})");
                r["action"] = json!("log");
                r
            },
            "its action is `log`, not `block`",
        ),
        (
            {
                let mut r = ours("(http.host eq \"gateway.example.org\" and ip.src in {203.0.113.9})");
                r["enabled"] = json!(false);
                r
            },
            "it is switched off",
        ),
    ] {
        let zone = FakeZone::with(vec![other_rule(), rule.clone()]);
        let direct = Direct(zone.clone());
        let read = cloudflare::read(&direct, &s).unwrap();
        let Rule::Edited { expression, why: said, .. } = &read.block else { panic!("not seen as edited: {read:?}") };
        assert!(said.contains(why), "{said}");
        assert_eq!(expression, rule["expression"].as_str().unwrap());
        assert!(read.nets(List::Block).is_empty());
        let text = cloudflare::snapshot_text(&read, List::Block, &s);
        assert!(text.contains("changed by hand") && text.contains(rule["expression"].as_str().unwrap()), "{text}");
        // Neither a block nor an unblock touches it.
        for block in [true, false] {
            let e = cloudflare::change(&direct, &s, List::Block, net("192.0.2.1"), block, false).unwrap_err();
            assert!(e.contains("changed by hand and is not overwritten"), "{e}");
        }
        assert!(
            cloudflare::change(&direct, &s, List::Block, net("192.0.2.1"), false, true).is_err(),
            "an unblock never replaces it"
        );
        assert!(writes(&zone).is_empty());
        assert_eq!(zone.rules(), [other_rule(), rule.clone()]);
        // Said explicitly, a block replaces it: the same rule, now the gateway's again.
        let now = cloudflare::change(&direct, &s, List::Block, net("192.0.2.1"), true, true).unwrap();
        assert_eq!(now.nets(List::Block), [net("192.0.2.1")]);
        let mended = zone.ours().unwrap();
        assert_eq!(
            (
                mended["id"].clone(),
                mended["action"].as_str(),
                mended["enabled"].as_bool(),
                mended["expression"].as_str()
            ),
            (
                rule["id"].clone(),
                Some("block"),
                Some(true),
                Some("(http.host eq \"gateway.example.org\" and ip.src in {192.0.2.1})")
            )
        );
        assert_eq!(zone.rules()[0], other_rule());
    }
    // Two rules with the gateway's description: it cannot know which is its own, and touches neither.
    let twice = FakeZone::with(vec![ours("(ip.src eq 1.2.3.4)"), other_rule(), ours("(ip.src eq 5.6.7.8)")]);
    let e = cloudflare::change(&Direct(twice.clone()), &s, List::Block, net("192.0.2.1"), true, true).unwrap_err();
    assert!(e.contains("2 rules of the zone carry the description of the gateway's block rule"), "{e}");
    assert!(writes(&twice).is_empty());
}

/// An operator command with the Cloudflare options for the fake zone; `input` goes to its standard input.
fn cf_command(args: &[&str], served: &Served, token_file: &Path, input: &str) -> (bool, String, String) {
    use std::io::Write;
    let mut child = operator_command()
        .args(args)
        .args(["--cloudflare-zone", ZONE, "--cloudflare-host", HOST, "--cloudflare-api", &served.base()])
        .arg("--cloudflare-token-file")
        .arg(token_file)
        .env_remove(cloudflare::TOKEN_ENV)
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
}

#[test]
fn the_commands_block_and_unblock_with_the_systems_curl() {
    if !has_curl() {
        eprintln!("no curl on this machine: the commands' own calls are not tested here");
        return;
    }
    let dir = unique_dir();
    let token_file = dir.join("cf-token");
    model_gateway::keys::write_private(&token_file, format!("{TOKEN}\n").as_bytes()).unwrap();
    let zone = FakeZone::with(vec![other_rule()]);
    let other_before = serde_json::to_string(&zone.rules()[0]).unwrap();
    let served = serve(zone.clone());
    let run = |args: &[&str], input: &str| cf_command(args, &served, &token_file, input);

    let (ok, out, err) = run(&["blocked"], "");
    assert!(ok, "{err}");
    assert!(out.starts_with("no address is blocked at Cloudflare for gateway.example.org"), "{out}");

    // It asks first, with exactly what will change, and anything but y leaves it.
    let (ok, out, err) = run(&["block", "203.0.113.9/24"], "n\n");
    assert!(ok, "{err}");
    assert!(err.contains("Block 203.0.113.0/24 at Cloudflare? This adds one rule"), "{err}");
    assert!(err.contains("The zone's 1 other custom rule is not touched."), "{err}");
    assert!(out.contains("nothing was changed"), "{out}");
    assert!(writes(&zone).is_empty());
    let (ok, out, _) = run(&["block", "203.0.113.9"], "");
    assert!(ok && out.contains("nothing was changed") && writes(&zone).is_empty(), "no answer is a no");

    // y does it, and what Cloudflare holds afterwards is read back and shown.
    let (ok, out, err) = run(&["block", "203.0.113.9"], "y\n");
    assert!(ok, "{err}");
    assert!(
        out.starts_with("blocked 203.0.113.9. Cloudflare now holds:\n")
            && out.contains("  203.0.113.9\n1 address blocked."),
        "{out}"
    );
    let (ok, out, err) = run(&["block", "2001:db8:1:2:9::1/64", "--yes"], "");
    assert!(ok && err.is_empty(), "{err}");
    assert!(out.contains("  203.0.113.9\n  2001:db8:1:2::/64\n2 addresses blocked."), "{out}");
    assert_eq!(
        zone.ours().unwrap()["expression"],
        "(http.host eq \"gateway.example.org\" and ip.src in {203.0.113.9 2001:db8:1:2::/64})"
    );
    let (ok, out, _) = run(&["blocked", "--json"], "");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert!(ok);
    assert_eq!(v, json!({"rule": "ours", "addresses": ["203.0.113.9", "2001:db8:1:2::/64"], "other_rules": 1}));

    // Mistakes: no address, something that is none, one that is blocked already.
    for (args, said) in [
        (&["block"][..], "takes one address"),
        (&["block", "example.org", "--yes"][..], "an address is"),
        (&["block", "10.0.0.0/8", "--yes"][..], "too wide"),
        (&["block", "203.0.113.9", "--yes"][..], "is blocked already"),
        (&["unblock", "192.0.2.1", "--yes"][..], "is not blocked"),
    ] {
        let (ok, _, err) = run(args, "");
        assert!(!ok && err.contains(said), "{args:?}: {err}");
    }

    // A token that may not change the rules: the 403 arrives with its body and is explained.
    *zone.mode.lock().unwrap() = Mode::ReadOnly;
    let (ok, _, err) = run(&["block", "198.51.100.4", "--yes"], "");
    assert!(
        !ok && err.contains("Zone > Zone WAF > Edit") && err.contains("Cloudflare says: Authentication error"),
        "{err}"
    );
    *zone.mode.lock().unwrap() = Mode::Full;

    // Unblock, down to the empty list, which deletes the rule.
    let (ok, out, err) = run(&["unblock", "203.0.113.9"], "y\n");
    assert!(
        ok && err.contains("Unblock 203.0.113.9 at Cloudflare?") && out.starts_with("unblocked 203.0.113.9."),
        "{out}{err}"
    );
    let (ok, out, err) = run(&["unblock", "2001:db8:1:2::/64"], "y\n");
    assert!(
        ok && err.contains("deletes the gateway's block rule") && out.contains("no address is blocked"),
        "{out}{err}"
    );
    assert!(zone.ours().is_none());
    assert_eq!(serde_json::to_string(&zone.rules()[0]).unwrap(), other_before, "the other site's rule, byte for byte");
    assert!(!zone.seen().iter().any(|r| r.starts_with("PUT ")));

    // A rule changed by hand: --yes alone does not replace it; --overwrite says it.
    zone.ruleset.lock().unwrap().as_mut().unwrap()["rules"].as_array_mut().unwrap().push(ours("(ip.src eq 1.2.3.4)"));
    let (ok, out, _) = run(&["blocked"], "");
    assert!(ok && out.contains("changed by hand") && out.contains("(ip.src eq 1.2.3.4)"), "{out}");
    let (ok, _, err) = run(&["block", "203.0.113.9", "--yes"], "");
    assert!(!ok && err.contains("changed by hand") && err.contains("--overwrite"), "{err}");
    assert_eq!(zone.ours().unwrap()["expression"], "(ip.src eq 1.2.3.4)");
    let (ok, out, err) = run(&["block", "203.0.113.9", "--overwrite"], "y\n");
    assert!(ok && err.contains("REPLACES") && out.contains("1 address blocked."), "{out}{err}");

    // A wrong token, a token file that is missing, and no settings at all.
    let wrong = dir.join("wrong-token");
    model_gateway::keys::write_private(&wrong, b"wrong-token-0123456789abcdefghij\n").unwrap();
    let (ok, out, err) = cf_command(&["blocked"], &served, &wrong, "");
    assert!(!ok && err.contains("does not accept the API token (401)"), "{err}");
    for text in [&out, &err] {
        assert!(!text.contains("wrong-token") && !text.contains(TOKEN));
    }
    let (ok, _, err) = cf_command(&["blocked"], &served, &dir.join("nothing"), "");
    assert!(!ok && err.contains("the Cloudflare token file does not exist"), "{err}");
    let out = operator_command().args(["blocked"]).env_remove(cloudflare::TOKEN_ENV).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && err.contains("is not set up") && err.contains("--cloudflare-zone"), "{err}");
    // The token may come from the environment instead of a file.
    let out = operator_command()
        .args(["blocked", "--cloudflare-zone", ZONE, "--cloudflare-host", HOST, "--cloudflare-api", &served.base()])
        .env(cloudflare::TOKEN_ENV, TOKEN)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // Nothing answers at the API's address: said as that.
    drop(served);
    let gone = Served::nowhere();
    let (ok, _, err) = cf_command(&["blocked"], &gone, &token_file, "");
    assert!(!ok && err.contains("curl cannot connect"), "{err}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_allow_list_is_a_second_rule_of_its_own_and_the_two_never_touch_each_other() {
    let zone = FakeZone::with(vec![other_rule()]);
    let other_before = serde_json::to_string(&zone.rules()[0]).unwrap();
    let (direct, s) = (Direct(zone.clone()), settings("unused"));
    let other_is_untouched = || {
        let rules = zone.rules();
        let other = rules.iter().find(|r| r["description"] == "shop: challenge abroad").expect("the other site's rule");
        assert_eq!(serde_json::to_string(other).unwrap(), other_before, "byte for byte");
    };
    let before = cloudflare::read(&direct, &s).unwrap();
    assert_eq!((&before.block, &before.allow, before.others), (&Rule::None, &Rule::None, 1));
    assert!(cloudflare::snapshot_text(&before, List::Allow, &s).starts_with("no allow list at Cloudflare"));

    // A block rule first, then the allow rule beside it: each one POST of its own.
    cloudflare::change(&direct, &s, List::Block, net("198.51.100.4"), true, false).unwrap();
    let block_rule = zone.ours().unwrap();
    let now = cloudflare::change(&direct, &s, List::Allow, net("203.0.113.0/24"), true, false).unwrap();
    assert_eq!(now.nets(List::Allow), [net("203.0.113.0/24")]);
    assert_eq!(now.nets(List::Block), [net("198.51.100.4")]);
    assert_eq!(now.others, 1, "neither of the gateway's rules is counted as another");
    let allow = zone.allow_rule().unwrap();
    assert_eq!(
        (
            allow["description"].as_str(),
            allow["action"].as_str(),
            allow["enabled"].as_bool(),
            allow["expression"].as_str()
        ),
        (
            Some(ALLOW_DESCRIPTION),
            Some("block"),
            Some(true),
            Some("(http.host eq \"gateway.example.org\" and not ip.src in {203.0.113.0/24})")
        )
    );
    let allow_id = allow["id"].as_str().unwrap().to_string();
    assert_eq!(writes(&zone)[1], format!("POST zones/{ZONE}/rulesets/{RULESET}/rules"));
    assert_eq!(zone.ours().unwrap(), block_rule, "the block rule is not touched by the allow list");
    other_is_untouched();

    // More allowed addresses: a PATCH of the allow rule alone.
    cloudflare::change(&direct, &s, List::Allow, net("2001:db8:1:2::/64"), true, false).unwrap();
    assert_eq!(writes(&zone).last().unwrap(), &format!("PATCH zones/{ZONE}/rulesets/{RULESET}/rules/{allow_id}"));
    assert_eq!(zone.ours().unwrap(), block_rule);
    // A change of the block list leaves the allow rule as it is.
    let allow_now = zone.allow_rule().unwrap();
    cloudflare::change(&direct, &s, List::Block, net("192.0.2.7"), true, false).unwrap();
    assert_eq!(zone.allow_rule().unwrap(), allow_now);
    let text = cloudflare::snapshot_text(&cloudflare::read(&direct, &s).unwrap(), List::Allow, &s);
    assert!(text.contains("  203.0.113.0/24\n  2001:db8:1:2::/64\n2 addresses allowed; every other"), "{text}");

    // Refusals before anything is sent.
    let sent = writes(&zone).len();
    let e = cloudflare::change(&direct, &s, List::Allow, net("203.0.113.9"), true, false).unwrap_err();
    assert_eq!(e, "203.0.113.9 is allowed already, by 203.0.113.0/24");
    assert!(cloudflare::change(&direct, &s, List::Allow, net("192.0.2.1"), false, false).is_err());
    assert_eq!(writes(&zone).len(), sent);

    // Down to the empty list, which deletes the allow rule and only that.
    cloudflare::change(&direct, &s, List::Allow, net("203.0.113.0/24"), false, false).unwrap();
    let now = cloudflare::change(&direct, &s, List::Allow, net("2001:db8:1:2::/64"), false, false).unwrap();
    assert_eq!(now.allow, Rule::None);
    assert_eq!(writes(&zone).last().unwrap(), &format!("DELETE zones/{ZONE}/rulesets/{RULESET}/rules/{allow_id}"));
    assert!(zone.allow_rule().is_none());
    assert_eq!(now.nets(List::Block), [net("192.0.2.7"), net("198.51.100.4")]);
    other_is_untouched();
    assert!(!zone.seen().iter().any(|r| r.starts_with("PUT ")), "{:?}", zone.seen());

    // An allow rule changed by hand is refused, and the block list still works beside it.
    let edited = json!({"id": "9999888877776666aaaabbbbccccdddd", "action": "block", "enabled": true,
        "description": ALLOW_DESCRIPTION, "expression": "(http.host eq \"gateway.example.org\" and ip.src ne 1.2.3.4)"});
    zone.ruleset.lock().unwrap().as_mut().unwrap()["rules"].as_array_mut().unwrap().push(edited.clone());
    let read = cloudflare::read(&direct, &s).unwrap();
    assert!(matches!(&read.allow, Rule::Edited { why, .. } if why.contains("and not ip.src in")), "{read:?}");
    let e = cloudflare::change(&direct, &s, List::Allow, net("203.0.113.9"), true, false).unwrap_err();
    assert!(e.contains("allow rule at Cloudflare was changed by hand"), "{e}");
    cloudflare::change(&direct, &s, List::Block, net("192.0.2.7"), false, false).unwrap();
    assert_eq!(zone.allow_rule().unwrap(), edited, "the edited allow rule, untouched");
    other_is_untouched();
    // Two rules with the allow list's description: neither is touched, nor is anything else.
    let twice = FakeZone::with(vec![edited.clone(), other_rule(), edited.clone()]);
    let e = cloudflare::change(&Direct(twice.clone()), &s, List::Block, net("192.0.2.1"), true, false).unwrap_err();
    assert!(e.contains("2 rules of the zone carry the description of the gateway's allow rule"), "{e}");
    assert!(writes(&twice).is_empty());
}

#[test]
fn the_commands_allow_and_disallow_with_the_systems_curl() {
    if !has_curl() {
        eprintln!("no curl on this machine: the commands' own calls are not tested here");
        return;
    }
    let dir = unique_dir();
    let token_file = dir.join("cf-token");
    model_gateway::keys::write_private(&token_file, format!("{TOKEN}\n").as_bytes()).unwrap();
    let zone = FakeZone::with(vec![other_rule()]);
    let served = serve(zone.clone());
    let run = |args: &[&str], input: &str| cf_command(args, &served, &token_file, input);

    let (ok, out, err) = run(&["allowed"], "");
    assert!(ok && out.starts_with("no allow list at Cloudflare for gateway.example.org"), "{out}{err}");
    // The first address: the question says that every other address is refused, Access or not.
    let (ok, out, err) = run(&["allow", "203.0.113.9"], "n\n");
    assert!(ok && out.contains("nothing was changed") && writes(&zone).is_empty(), "{out}");
    assert!(err.contains("Allow 203.0.113.9 at Cloudflare, and refuse every other address?"), "{err}");
    assert!(err.contains("whether Cloudflare Access would let it through"), "{err}");
    let (ok, out, err) = run(&["allow", "203.0.113.9"], "y\n");
    assert!(ok, "{err}");
    assert!(out.starts_with("allowed 203.0.113.9. Cloudflare now holds:\nonly these addresses"), "{out}");
    let (ok, out, err) = run(&["allow", "198.51.100.0/24", "--yes"], "");
    assert!(ok && err.is_empty() && out.contains("2 addresses allowed"), "{out}{err}");
    let (ok, out, _) = run(&["allowed", "--json"], "");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert!(ok);
    assert_eq!(v, json!({"rule": "ours", "addresses": ["198.51.100.0/24", "203.0.113.9"], "other_rules": 1}));
    // A block beside it: the two lists are two rules.
    let (ok, _, err) = run(&["block", "192.0.2.1", "--yes"], "");
    assert!(ok, "{err}");
    let (ok, out, _) = run(&["blocked", "--json"], "");
    assert!(ok && serde_json::from_str::<Value>(&out).unwrap()["addresses"] == json!(["192.0.2.1"]), "{out}");
    for (args, said) in [
        (&["allow"][..], "takes one address"),
        (&["allow", "203.0.113.9", "--yes"][..], "is allowed already"),
        (&["disallow", "192.0.2.99", "--yes"][..], "is not allowed"),
        (&["disallow", "203.0.113.9", "--overwrite"][..], "--overwrite goes with allow"),
        (&["allowed", "x"][..], "allowed takes no word"),
    ] {
        let (ok, _, err) = run(args, "");
        assert!(!ok && err.contains(said), "{args:?}: {err}");
    }
    // The last one out: the question says the host is open again.
    let (ok, _, err) = run(&["disallow", "198.51.100.0/24", "--yes"], "");
    assert!(ok, "{err}");
    let (ok, out, err) = run(&["disallow", "203.0.113.9"], "y\n");
    assert!(ok && err.contains("is open to every address again") && out.contains("no allow list"), "{out}{err}");
    assert!(zone.allow_rule().is_none() && zone.ours().is_some());
    assert_eq!(zone.rules()[0], other_rule());
    assert!(!zone.seen().iter().any(|r| r.starts_with("PUT ")));
    let _ = std::fs::remove_dir_all(dir);
}
