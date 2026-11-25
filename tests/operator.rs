//! The operator's side, against the real bridge: named keys from a file, the admin channel and
//! the `keys`, `status` and `usage` commands.

mod support;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use support::*;

fn ctl(args: &[&str], keys: &Path, state: &Path) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_kweb-bridge"))
        .args(args)
        .arg("--keys")
        .arg(keys)
        .arg("--state-dir")
        .arg(state)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn hello() -> Value {
    json!({"model": "haiku", "messages": [user("Say hello")]})
}

/// Sends one raw line to the admin channel and reads the answer.
fn raw_admin(state: &Path, line: &str) -> Value {
    use std::io::{BufRead, BufReader, Write};
    let info: Value = serde_json::from_str(&std::fs::read_to_string(state.join("admin.json")).unwrap()).unwrap();
    let mut answer = String::new();
    #[cfg(unix)]
    {
        let mut s = std::os::unix::net::UnixStream::connect(info["socket"].as_str().unwrap()).unwrap();
        s.write_all(line.as_bytes()).unwrap();
        BufReader::new(s).read_line(&mut answer).unwrap();
    }
    #[cfg(not(unix))]
    {
        let port = info["port"].as_u64().unwrap() as u16;
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(line.as_bytes()).unwrap();
        BufReader::new(s).read_line(&mut answer).unwrap();
    }
    serde_json::from_str(&answer).unwrap()
}

#[test]
fn named_keys_admin_channel_and_operator_commands() {
    let files = unique_dir();
    let keys = files.join("keys.json");
    let early_state = files.join("unused-state");

    // Keys are made before the bridge first starts, straight in the file.
    let (ok, out, err) =
        ctl(&["keys", "new", "phone", "--max-runs", "1", "--routes", "chat,responses"], &keys, &early_state);
    assert!(ok, "{err}");
    let phone = out.lines().next().unwrap().to_string();
    assert!(phone.starts_with("kweb_") && out.contains("shown only now"));
    let (ok, out, _) = ctl(&["keys", "new", "laptop", "--models", "sonnet"], &keys, &early_state);
    assert!(ok);
    let laptop = out.lines().next().unwrap().to_string();
    let text = std::fs::read_to_string(&keys).unwrap();
    assert!(!text.contains(&phone) && !text.contains(&laptop), "the file holds only hashes");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&keys).unwrap().permissions().mode() & 0o777, 0o600);
    }

    let bridge = Bridge::start(
        json!({"scenarios": [{"when": "Say hello", "steps": [{"text": "Hello."}]}]}),
        &["--keys", keys.to_str().unwrap(), "--state-dir", files.join("state").to_str().unwrap()],
        None,
    );
    let state = files.join("state");

    // The keys are required now, even on loopback, and each one keeps to its own limits.
    assert_eq!(bridge.chat(None, &hello()).status, 401);
    assert_eq!(bridge.chat(Some(&phone), &hello()).status, 200);
    let refused = messages(
        bridge.addr,
        Some(&phone),
        &json!({"model": "haiku", "max_tokens": 50, "messages": [user("Say hello")]}),
    );
    assert_eq!(refused.status, 403, "the phone's key is for chat and responses only");
    assert_eq!(bridge.chat(Some(&laptop), &hello()).status, 403, "the laptop's key is for sonnet only");
    let start = Instant::now();
    while !bridge.log().contains("key=phone") {
        assert!(start.elapsed() < Duration::from_secs(10), "the log names the key");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!bridge.log().contains(&phone));

    // The admin channel refuses a wrong token, and holds no secret in what it says.
    assert_eq!(raw_admin(&state, "{\"token\":\"wrong\",\"cmd\":\"status\"}\n")["error"], "unauthorized");
    assert_eq!(raw_admin(&state, "not json\n")["ok"], false);

    let (ok, out, err) = ctl(&["status"], &keys, &state);
    assert!(ok, "{err}");
    assert!(out.contains("keys: required") && out.contains("2 named live"), "{out}");
    let (ok, out, _) = ctl(&["status", "--json"], &keys, &state);
    assert!(ok && !out.contains(&phone) && !out.contains(KEY));
    let status: Value = serde_json::from_str(&out).unwrap();
    assert!(status["stats"]["requests"].as_u64().unwrap() >= 4);

    let (ok, out, _) = ctl(&["usage"], &keys, &state);
    assert!(ok && out.contains("from the running bridge") && out.contains("phone"), "{out}");

    // Revoking takes effect at once, without a restart.
    let (ok, out, _) = ctl(&["keys", "revoke", "phone"], &keys, &state);
    assert!(ok && out.contains("has read the keys file again"), "{out}");
    assert_eq!(bridge.chat(Some(&phone), &hello()).status, 401);
    // A key made while the bridge runs works at once too.
    let (ok, out, _) = ctl(&["keys", "new", "tablet"], &keys, &state);
    assert!(ok);
    let tablet = out.lines().next().unwrap().to_string();
    assert_eq!(bridge.chat(Some(&tablet), &hello()).status, 200);
    let (_, list, _) = ctl(&["keys", "list"], &keys, &state);
    assert!(list.contains("revoked") && list.contains("tablet") && !list.contains(&tablet));

    // Live limits change through the channel and are checked as on the command line.
    let client = kweb_bridge::admin::Client::new(&state).unwrap();
    assert!(client.call(json!({"cmd": "set", "name": "max-runs", "value": "3"})).is_ok());
    assert!(client.call(json!({"cmd": "set", "name": "max-body", "value": "3"})).is_err());
    assert_eq!(client.call(json!({"cmd": "status"})).unwrap()["slots"]["max"], 3);
    assert!(client.call(json!({"cmd": "drain", "on": true})).is_ok());
    assert_eq!(bridge.chat(Some(&tablet), &hello()).status, 503, "draining refuses new runs");
    assert!(client.call(json!({"cmd": "drain", "on": false})).is_ok());
    let logs = client.call(json!({"cmd": "logs", "after": 0})).unwrap();
    assert!(logs["lines"].as_array().unwrap().iter().any(|l| l[1].as_str().unwrap_or("").contains("key=tablet")));

    // A bridge that stops in order saves its usage and takes its admin file away.
    #[cfg(unix)]
    {
        let status = Command::new("kill").args(["-TERM", &bridge.pid().to_string()]).status().unwrap();
        assert!(status.success());
        bridge.wait_exit(Duration::from_secs(20)).expect("the bridge did not stop");
        assert!(!state.join("admin.json").exists(), "the admin file goes with the bridge");
        let (ok, out, _) = ctl(&["usage"], &keys, &state);
        assert!(ok && out.contains("from the usage file") && out.contains("tablet"), "{out}");
    }
    #[cfg(not(unix))]
    bridge.stop();
    let (ok, _, err) = ctl(&["status"], &keys, &state);
    // After a kill the admin file is left behind; the command still says plainly that none runs.
    assert!(!ok && (err.contains("no bridge") || err.contains("does not answer")), "{err}");
    let _ = std::fs::remove_dir_all(files);
}
