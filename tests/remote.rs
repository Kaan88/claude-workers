//! `--remote`: the operator's commands against a gateway "on another machine", through ssh.
//!
//! No ssh connection is made. `fake-ssh` (see its source) takes ssh's place: it gets the very
//! arguments ssh would get and runs the far side's command, `model-gateway admin-stdio`, on this
//! machine. What is tested is everything of the gateway's own: the command line it gives ssh,
//! the relay, the keys commands carried out by the gateway, what the operator is told when ssh
//! cannot log in, and what happens when the connection drops.

mod support;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use model_gateway::remote::{Link, Remote};
use serde_json::{json, Value};
use support::*;

/// A path as the far side's command line takes it: plain, with forward slashes on Windows too.
fn plain(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    assert!(model_gateway::remote::plain_word(&text), "the test's own path is not plain: {text}");
    text
}

fn gateway_program() -> String {
    plain(Path::new(env!("CARGO_BIN_EXE_model-gateway")))
}

/// An operator command with `--remote`, through fake-ssh, against the gateway of `state`.
fn remote_ctl(args: &[&str], state: &Path, extra: &[&str]) -> (bool, String, String) {
    let mut command = operator_command();
    command
        .args(args)
        .args(["--remote", "me@far.example", "--ssh-program", env!("CARGO_BIN_EXE_fake-ssh")])
        .args(["--remote-command", &gateway_program(), "--remote-state-dir", &plain(state)])
        .args(extra);
    let out = command.output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn remote(state: &Path, options: &[&str]) -> Remote {
    Remote {
        host: "me@far.example".into(),
        command: Some(gateway_program()),
        state_dir: Some(plain(state)),
        options: options.iter().map(|o| o.to_string()).collect(),
        program: Some(PathBuf::from(env!("CARGO_BIN_EXE_fake-ssh"))),
    }
}

fn start(files: &Path) -> (Gateway, PathBuf, PathBuf) {
    let (keys, state) = (files.join("keys.json"), files.join("state"));
    let gateway = Gateway::start(
        json!({"scenarios": [{"when": "Say hello", "steps": [{"text": "Hello."}]}]}),
        &["--keys", keys.to_str().unwrap(), "--state-dir", state.to_str().unwrap(), "--trusted-proxy", "127.0.0.2"],
        Some(KEY),
    );
    (gateway, keys, state)
}

fn hello() -> Value {
    json!({"model": "haiku", "messages": [user("Say hello")]})
}

#[test]
fn the_operator_commands_work_through_ssh() {
    let files = unique_dir();
    let (gateway, keys, state) = start(&files);

    // Status, as text and whole.
    let (ok, out, err) = remote_ctl(&["status"], &state, &[]);
    assert!(ok, "{err}");
    assert!(out.starts_with("model-gateway ") && out.contains("keys: required"), "{out}");
    let (ok, out, _) = remote_ctl(&["status", "--json"], &state, &[]);
    assert!(ok);
    let status: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(status["pid"], gateway.pid());
    assert!(status.get("id").is_none() && status.get("token").is_none(), "nothing of the relay is in the answer");

    // What ssh was given: fixed words, each value an argument of its own, no prompt allowed.
    let record = files.join("ssh-args.txt");
    let (ok, _, err) = remote_ctl(
        &["status"],
        &state,
        &["--ssh-option", &format!("FakeRecord={}", plain(&record)), "--ssh-option", "Port=2222"],
    );
    assert!(ok, "{err}");
    let said = std::fs::read_to_string(&record).unwrap();
    let args: Vec<&str> = said.trim_end().split('\t').collect();
    assert_eq!(args[..3], ["-T", "-o", "BatchMode=yes"]);
    let expected: Vec<String> = ["-o", "Port=2222", "-o", "ConnectTimeout=15", "--", "me@far.example"]
        .iter()
        .map(|s| s.to_string())
        .chain([gateway_program(), "admin-stdio".to_string(), "--state-dir".to_string(), plain(&state)])
        .collect();
    assert_eq!(args[args.len() - expected.len()..], expected[..]);

    // The keys commands are carried out by the far gateway on its own keys file.
    let (ok, out, err) = remote_ctl(&["keys", "new", "phone", "--max-runs", "1", "--routes", "chat"], &state, &[]);
    assert!(ok, "{err}");
    let phone = out.lines().next().unwrap().to_string();
    assert!(phone.starts_with("kweb_") && out.contains("shown only now") && out.contains("on me@far.example"), "{out}");
    assert_eq!(gateway.chat(Some(&phone), &hello()).status, 200, "the new key works at once");
    let file = std::fs::read_to_string(&keys).unwrap();
    assert!(file.contains("\"phone\"") && !file.contains(&phone), "made in the gateway's file, as a hash");
    let (ok, list, _) = remote_ctl(&["keys", "list"], &state, &[]);
    assert!(
        ok && list.contains("phone") && list.contains("max 1 runs; routes chat") && !list.contains(&phone),
        "{list}"
    );
    let (ok, list, _) = remote_ctl(&["keys", "list", "--json"], &state, &[]);
    assert!(ok && !list.contains("hash") && !list.contains("salt") && list.contains("\"label\": \"phone\""), "{list}");
    let (ok, out, err) = remote_ctl(&["keys", "rotate", "phone", "--expires", "30"], &state, &[]);
    assert!(ok && out.contains("The old key is revoked") && out.contains("The new key expires 20"), "{out}{err}");
    let rotated = out.lines().next().unwrap().to_string();
    assert_eq!(gateway.chat(Some(&phone), &hello()).status, 401);
    assert_eq!(gateway.chat(Some(&rotated), &hello()).status, 200);
    let (ok, out, _) = remote_ctl(&["keys", "revoke", "phone"], &state, &[]);
    assert!(ok && out.starts_with("revoked phone ("), "{out}");
    assert_eq!(gateway.chat(Some(&rotated), &hello()).status, 401, "revoked before the command returned");
    let (ok, out, _) = remote_ctl(&["keys", "prune"], &state, &[]);
    assert!(ok && out.starts_with("removed 2 revoked keys from "), "{out}");
    // Mistakes are said as they are locally, and change nothing.
    for (args, said) in [
        (&["keys", "new", "x", "--routes", "admin"][..], "routes are"),
        (&["keys", "revoke", "nobody"][..], "no live key"),
        (&["keys", "new", "key-file"][..], ""),
        (&["keys", "revoke", "phone", "--expires", "3"][..], "keys new"),
        (&["keys", "list", "--keys", "here.json"][..], "its own keys file"),
        (&["keys", "frobnicate"][..], "keys takes"),
    ] {
        let (ok, _, err) = remote_ctl(args, &state, &[]);
        assert!(!ok && err.contains(said), "{args:?}: {err}");
    }
    // No key or secret of the commands is in the gateway's log.
    assert!(!gateway.log().contains(&phone) && !gateway.log().contains(&rotated));
    assert!(gateway.log().contains("admin: a key was made (phone)"));

    // Usage, the tunnel switch and the recent addresses.
    let (ok, out, _) = remote_ctl(&["usage", "--days", "1"], &state, &[]);
    assert!(ok && out.contains("from the running gateway") && out.contains("phone"), "{out}");
    let (ok, out, _) = remote_ctl(&["public", "off"], &state, &[]);
    assert!(ok && out.starts_with("tunnel: OFF, public requests (through 127.0.0.2) are refused"), "{out}");
    let (ok, out, _) = remote_ctl(&["public", "on"], &state, &[]);
    assert!(ok && out.starts_with("tunnel: ON"), "{out}");
    let (ok, out, _) = remote_ctl(&["recent"], &state, &[]);
    assert!(ok && out.starts_with("no public request has come"), "{out}");

    // With the options in the operator's config file every command is remote by itself, and
    // --local goes back to this machine's gateway.
    let config = files.join("operator.conf");
    std::fs::write(
        &config,
        format!(
            "# the gateway on the server\nremote = me@far.example\nssh-program = {}\nremote-command = {}\n\
             remote-state-dir = {}\nssh-option = Port=2222\n",
            env!("CARGO_BIN_EXE_fake-ssh"),
            gateway_program(),
            plain(&state)
        ),
    )
    .unwrap();
    let with_config = |args: &[&str]| {
        let out = operator_command().args(args).arg("--config").arg(&config).output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    assert!(with_config(&["status"]).0);
    let elsewhere = files.join("no-gateway-here");
    let (ok, err) = with_config(&["status", "--local", "--state-dir", elsewhere.to_str().unwrap()]);
    assert!(!ok && err.contains("no gateway is running"), "{err}");
    std::fs::write(&config, "remote = me@far.example\ncancel = true\n").unwrap();
    let (ok, err) = with_config(&["status"]);
    assert!(!ok && err.contains("line 2") && err.contains("cannot be set there"), "{err}");

    // The gateway is stopped: the far side says so, in the same words as locally, and `public`
    // does not fall back to a file on this machine.
    gateway.stop();
    let (ok, _, err) = remote_ctl(&["status"], &state, &[]);
    assert!(!ok && (err.contains("no gateway") || err.contains("does not answer")), "{err}");
    let (ok, _, err) = remote_ctl(&["public", "off"], &state, &[]);
    assert!(!ok && (err.contains("no gateway") || err.contains("does not answer")), "{err}");
    let _ = std::fs::remove_dir_all(files);
}

#[test]
fn a_login_that_fails_is_said_in_plain_words_and_at_once() {
    let state = unique_dir();
    let start = Instant::now();
    let (ok, out, err) = remote_ctl(&["status"], &state, &["--ssh-option", "FakeMode=denied"]);
    assert!(!ok && out.is_empty());
    assert!(err.contains("Permission denied") && err.contains("ssh key") && err.contains("me@far.example"), "{err}");
    let (ok, _, err) = remote_ctl(&["status"], &state, &["--ssh-option", "FakeMode=hostkey"]);
    assert!(!ok && err.contains("Connect once by hand") && err.contains("`ssh me@far.example`"), "{err}");
    // The far side has no such program on its PATH.
    let (ok, _, err) = remote_ctl(&["status"], &state, &["--remote-command", "no-such-gateway-program"]);
    assert!(!ok && err.contains("--remote-command ~/.local/bin/model-gateway"), "{err}");
    // Something else answers on the far side.
    let (ok, _, err) = remote_ctl(&["status"], &state, &["--ssh-option", "FakeMode=banner"]);
    assert!(!ok && err.contains("not as `model-gateway admin-stdio` does"), "{err}");
    // No ssh program at all.
    let (ok, _, err) = remote_ctl(&["status"], &state, &["--ssh-program", "no-such-ssh-program"]);
    assert!(!ok && err.contains("was not found") && err.contains("--ssh-program"), "{err}");
    assert!(start.elapsed() < Duration::from_secs(30), "none of these waits for a timeout");
    // What is not plain never reaches ssh: nothing is started, and the value is not echoed.
    for (flag, value) in [
        ("--remote", "-oProxyCommand=calc"),
        ("--remote", "host;id"),
        ("--remote-command", "model-gateway;id"),
        ("--remote-command", "$(id)"),
        ("--remote-state-dir", "/tmp/a b"),
        ("--remote-state-dir", "`id`"),
    ] {
        let record = state.join("never.txt");
        let (ok, _, err) =
            remote_ctl(&["status"], &state, &[flag, value, "--ssh-option", &format!("FakeRecord={}", plain(&record))]);
        assert!(!ok && err.contains(flag) && !err.contains(value), "{flag} {value}: {err}");
        assert!(!record.exists(), "{flag} {value}");
    }
    let out = operator_command().args(["status", "--remote-command", "x"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("--remote-command goes with --remote"));
    let _ = std::fs::remove_dir_all(state);
}

#[test]
fn one_session_carries_every_request_and_a_lost_one_is_found_again() {
    let files = unique_dir();
    let (gateway, _keys, state) = start(&files);
    let record = files.join("starts.txt");
    let recorded = format!("FakeRecord={}", plain(&record));
    let starts = || std::fs::read_to_string(&record).map(|t| t.lines().count()).unwrap_or(0);

    // One ssh process for the whole session, requests side by side on it.
    let link = std::sync::Arc::new(Link::remote(remote(&state, &[&recorded])));
    assert_eq!(link.connect().unwrap().as_deref(), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(link.host(), Some("me@far.example"));
    let threads: Vec<_> = (0..12)
        .map(|n| {
            let link = link.clone();
            std::thread::spawn(move || {
                let cmd = ["status", "usage", "logs", "recent"][n % 4];
                link.call(json!({"cmd": cmd})).map(|v| v["ok"] == true)
            })
        })
        .collect();
    for thread in threads {
        // More at once than the far side works on are told so; none hangs, none gets another's answer.
        match thread.join().unwrap() {
            Ok(ok) => assert!(ok),
            Err(e) => assert!(e.contains("too many requests at once"), "{e}"),
        }
    }
    assert_eq!(link.call(json!({"cmd": "status"})).unwrap()["pid"], gateway.pid());
    assert_eq!(link.call(json!({"cmd": "nope"})).unwrap_err(), "unknown command");
    assert_eq!(starts(), 1, "one ssh process carried them all");
    // The far gateway stops and starts again: the session stays, and says each in turn.
    let pid = gateway.pid();
    gateway.stop();
    let down = link.call(json!({"cmd": "status"})).unwrap_err();
    assert!(
        !down.starts_with("remote: ") && (down.contains("no gateway") || down.contains("does not answer")),
        "{down}"
    );
    let (gateway, _, _) = start(&files);
    let up = link.call(json!({"cmd": "status"})).unwrap();
    assert_ne!(up["pid"], pid);
    assert_eq!(starts(), 1);
    link.close();
    assert!(link.call(json!({"cmd": "status"})).is_ok(), "a closed link connects again when it is used");
    assert_eq!(starts(), 2);
    drop(link);

    // A connection that drops after the hello and two answers.
    let link = Link::remote(remote(&state, &["FakeDieAfter=3"]));
    assert!(link.call(json!({"cmd": "status"})).is_ok());
    assert!(link.call(json!({"cmd": "status"})).is_ok());
    let start_at = Instant::now();
    let lost = link.call(json!({"cmd": "status"})).unwrap_err();
    assert!(lost.starts_with("remote: the ssh connection to me@far.example was lost"), "{lost}");
    assert!(start_at.elapsed() < Duration::from_secs(20), "said at once, not after the answer's time ran out");
    // Asked again in the same moment: not connected, and when the next try is.
    let waiting = link.call(json!({"cmd": "status"})).unwrap_err();
    assert!(waiting.starts_with("remote: ") && waiting.contains("trying again in"), "{waiting}");
    // After the wait it connects again by itself (and this fake drops again, three lines later).
    let again = Instant::now();
    loop {
        match link.call(json!({"cmd": "status"})) {
            Ok(v) => {
                assert_eq!(v["pid"], gateway.pid());
                break;
            }
            Err(e) => assert!(e.starts_with("remote: ") && again.elapsed() < Duration::from_secs(20), "{e}"),
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    gateway.stop();
    let _ = std::fs::remove_dir_all(files);
}

/// `admin-stdio` by itself: nothing but the protocol on standard output, errors on standard error.
#[test]
fn the_far_end_prints_only_the_protocol() {
    use std::io::Write;
    let state = unique_dir();
    let run = |input: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_model-gateway"))
            .args(["admin-stdio", "--state-dir"])
            .arg(&state)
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
    // An empty input: the hello, and a quiet end.
    let (ok, out, err) = run("");
    assert!(ok && err.is_empty(), "{err}");
    assert_eq!(
        serde_json::from_str::<Value>(out.trim()).unwrap(),
        json!({"relay": 1, "version": env!("CARGO_PKG_VERSION")})
    );
    // Something that is not the protocol: said on standard error, and standard output holds no word of it.
    let (ok, out, err) = run("what is this\n");
    assert!(!ok && err.contains("far end of `--remote`"), "{err}");
    assert_eq!(out.lines().count(), 1, "{out}");
    // It takes no other option, and never goes on to another machine itself.
    for extra in [&["--remote", "elsewhere"][..], &["status"][..], &["--config", "x"][..]] {
        let out = Command::new(env!("CARGO_BIN_EXE_model-gateway"))
            .args(["admin-stdio", "--state-dir"])
            .arg(&state)
            .args(extra)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!out.status.success() && out.stdout.is_empty(), "{extra:?}");
    }
    let _ = std::fs::remove_dir_all(state);
}

/// The panel's own logic over the relay: what its keys ask for is carried out by the far gateway,
/// and what comes back is taken in, as in the real loop (which only adds the terminal).
#[test]
fn the_panel_works_over_the_relay() {
    use model_gateway::tui::app::{App, Conn, Key, Level, Mode, KEYS, TUNNEL};
    use model_gateway::tui::work::{work, Backend, Job};
    use std::sync::Arc;
    let files = unique_dir();
    let (gateway, keys, state) = start(&files);
    let backend = |options: &[&str]| Backend {
        link: Arc::new(Link::remote(remote(&state, options))),
        state_dir: None,
        keys_path: PathBuf::new(),
        cloudflare: None,
        transport: Arc::new(model_gateway::cloudflare::Curl::default()),
    };
    // Every job the panel asks for is done, and what it asks for in turn, until it asks for nothing.
    fn pump(app: &mut App, backend: &Backend, mut jobs: Vec<Job>) {
        while let Some(job) = jobs.pop() {
            jobs.extend(app.apply(work(backend, job)));
        }
    }
    let press = |app: &mut App, backend: &Backend, text: &str| {
        for c in text.chars() {
            let jobs = app.on_key(if c == '\n' { Key::Enter } else { Key::Char(c) });
            pump(app, backend, jobs);
        }
    };
    let b = backend(&[]);
    let mut app = App { remote: Some("me@far.example".into()), hold: Duration::ZERO, ..App::default() };
    assert_eq!(app.conn, Conn::Connecting);
    let jobs = app.poll(true);
    pump(&mut app, &b, jobs);
    assert!(app.up(), "{:?}", app.conn);
    assert_eq!(app.status["pid"], gateway.pid());
    assert!(app.version_note().is_none(), "the far side is this version");
    let jobs = app.poll(true);
    pump(&mut app, &b, jobs);
    assert!(app.usage_live && app.keys.is_empty() && app.keys_error.is_none());
    assert!(app.logs.iter().any(|(_, line)| line.contains("listening on")), "the far gateway's log");

    // A key is made on the far gateway and shown here once.
    press(&mut app, &b, "3ntablet --max-runs 1\ny");
    let Mode::Shown(secret, label) = &app.mode else { panic!("no key shown: {:?} {:?}", app.mode, app.message) };
    assert_eq!(label, "tablet");
    let tablet = secret.expose().to_string();
    assert_eq!(gateway.chat(Some(&tablet), &hello()).status, 200);
    assert!(std::fs::read_to_string(&keys).unwrap().contains("\"tablet\""), "in the far gateway's own file");
    press(&mut app, &b, "\n");
    assert!(matches!(app.mode, Mode::Normal));
    assert_eq!((app.tab, app.keys.len(), app.keys[0].label.as_str()), (KEYS, 1, "tablet"));
    // Rotated, then revoked, from here.
    press(&mut app, &b, "oy");
    let Mode::Shown(rotated, _) = &app.mode else { panic!("no rotated key: {:?}", app.message) };
    let rotated = rotated.expose().to_string();
    assert_eq!(gateway.chat(Some(&tablet), &hello()).status, 401);
    assert_eq!(gateway.chat(Some(&rotated), &hello()).status, 200);
    press(&mut app, &b, "\n");
    // The list holds the old key (revoked) and the new one; the new one is revoked.
    let live = app.keys.iter().position(|k| k.live()).unwrap();
    app.key_sel = live;
    press(&mut app, &b, "ry");
    assert_eq!(app.message, Some(("revoked tablet; its next request is refused".to_string(), Level::Good)));
    assert_eq!(gateway.chat(Some(&rotated), &hello()).status, 401);
    assert!(app.keys.iter().all(|k| !k.live()));

    // The public switch and the recent addresses.
    press(&mut app, &b, "5py");
    assert_eq!(app.tab, TUNNEL);
    assert_eq!(app.status["public"]["on"], false);
    assert!(app.message.as_ref().unwrap().0.starts_with("public access OFF"));
    assert_eq!(app.recent["configured"], true);
    press(&mut app, &b, "py");
    assert_eq!(app.status["public"]["on"], true);
    // Blocking is not set up on this side: said, and nothing is asked of Cloudflare.
    press(&mut app, &b, "a");
    assert!(matches!(app.mode, Mode::Normal) && app.message.as_ref().unwrap().0.contains("--cloudflare-zone"));

    // The far gateway stops: ssh still gets there, and the panel says that the gateway is not running.
    gateway.stop();
    let jobs = app.poll(false);
    pump(&mut app, &b, jobs);
    assert!(matches!(app.conn, Conn::NotRunning(_)), "{:?}", app.conn);
    let (gateway, _, _) = start(&files);
    let jobs = app.poll(false);
    pump(&mut app, &b, jobs);
    assert!(app.up() && app.logs.len() < 20, "another gateway, and its log from the start");

    // The connection itself drops (after the hello and one answer): unreachable, then up again by itself.
    let dropping = backend(&["FakeDieAfter=2"]);
    let mut app = App { remote: Some("me@far.example".into()), ..App::default() };
    let ask = |app: &mut App| {
        app.waiting.clear();
        let jobs = app.poll(false);
        let status: Vec<Job> =
            jobs.into_iter().filter(|j| matches!(j, Job::Admin(model_gateway::tui::work::Tag::Status, _))).collect();
        pump(app, &dropping, status);
    };
    ask(&mut app);
    assert!(app.up());
    ask(&mut app);
    assert!(matches!(&app.conn, Conn::Unreachable(why) if why.contains("was lost")), "{:?}", app.conn);
    ask(&mut app);
    assert!(matches!(&app.conn, Conn::Unreachable(why) if why.contains("trying again in")), "{:?}", app.conn);
    let start_at = Instant::now();
    while !app.up() {
        assert!(start_at.elapsed() < Duration::from_secs(20), "{:?}", app.conn);
        std::thread::sleep(Duration::from_millis(200));
        ask(&mut app);
    }
    gateway.stop();
    let _ = std::fs::remove_dir_all(files);
}
