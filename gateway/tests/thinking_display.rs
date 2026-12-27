//! A Claude CLI that does not know `--thinking-display` ends at once when it gets it. The real
//! gateway, with fake-claude refusing the option as CLI 2.1.70 does.

mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{json, Value};
use support::*;

const HELLO: &str = "Hello from the fake CLI.";

fn script(older: bool) -> Value {
    json!({"no_thinking_display": older, "count_option_checks": true,
        "scenarios": [{"when": "Say hello", "steps": [{"text": HELLO}]}],
        "terminal": {"prompt": "Say hello", "thinking": "Plan it.", "text": HELLO}})
}

/// A copy of fake-claude that the test may change, in a directory of its own.
fn own_cli(script: &Value) -> (PathBuf, PathBuf) {
    let dir = unique_dir();
    let program = dir.join(format!("fake-claude{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_fake-claude"), &program).unwrap();
    std::fs::write(dir.join("script.json"), script.to_string()).unwrap();
    (dir, program)
}

fn ask(g: &Gateway, stream: bool) -> Resp {
    g.chat(None, &json!({"model": "haiku", "stream": stream, "messages": [user("Say hello")]}))
}

fn said(resp: &Resp, stream: bool) -> String {
    assert_eq!(resp.status, 200, "{}", resp.body);
    if stream {
        return read_sse(&resp.body).text;
    }
    resp.json()["choices"][0]["message"]["content"].as_str().unwrap().to_owned()
}

/// How many of the runs recorded in `dir` got the option, and how many did not.
fn with_and_without(dir: &Path) -> (usize, usize) {
    let files = std::fs::read_dir(dir).unwrap().flatten();
    let runs: Vec<Value> = files
        .filter(|f| f.file_name().to_str().is_some_and(|n| n.starts_with("run-") && n.ends_with(".json")))
        .map(|f| serde_json::from_str(&std::fs::read_to_string(f.path()).unwrap()).unwrap())
        .collect();
    let with = runs.iter().filter(|r| r["args"].to_string().contains("\"--thinking-display\",\"summarized\"")).count();
    assert_eq!(runs.iter().filter(|r| r["args"].to_string().contains("--thinking-display")).count(), with);
    (with, runs.len() - with)
}

fn checks(g: &Gateway) -> usize {
    std::fs::read_to_string(g.dir.join("option-checks")).unwrap_or_default().lines().count()
}

#[test]
fn an_older_cli_works_without_the_option_until_its_program_file_changes() {
    let (dir, program) = own_cli(&script(true));
    let g = Gateway::start(script(true), &["--claude", program.to_str().unwrap()], None);
    for stream in [false, true, false] {
        assert_eq!(said(&ask(&g, stream), stream), HELLO);
    }
    assert_eq!((with_and_without(&g.dir), checks(&g)), ((0, 3), 1), "asked once: {}", g.log());
    let told = "this Claude CLI does not know --thinking-display";
    assert_eq!(g.log().matches(told).count(), 1, "{}", g.log());
    assert!(g.log().contains("Seen to work with Claude Code 2.1.334"));
    g.assert_no_cli_left();

    // An update puts another file in its place.
    std::fs::write(g.dir.join("script.json"), script(false).to_string()).unwrap();
    let file = std::fs::File::options().write(true).open(&program).unwrap();
    file.set_modified(SystemTime::now() + Duration::from_secs(60)).unwrap();
    drop(file);
    assert_eq!(said(&ask(&g, false), false), HELLO);
    assert_eq!((with_and_without(&g.dir), checks(&g)), ((1, 3), 2));
    g.assert_no_cli_left();
    drop(g);
    let _ = std::fs::remove_dir_all(dir);
}

/// The program can become older behind a file that stays the same (a script that starts it): one
/// run fails, and the client's next try works.
#[test]
fn a_cli_that_turns_older_unseen_fails_one_run_only() {
    let g = Gateway::start(script(false), &[], None);
    assert_eq!(said(&ask(&g, false), false), HELLO);
    assert_eq!((with_and_without(&g.dir), checks(&g)), ((1, 0), 1));
    std::fs::write(g.dir.join("script.json"), script(true).to_string()).unwrap();
    let failed = ask(&g, false);
    assert_eq!(failed.status, 502, "{}", failed.body);
    assert!(failed.head.to_ascii_lowercase().contains("x-should-retry: true"));
    assert_eq!(said(&ask(&g, false), false), HELLO);
    assert_eq!((with_and_without(&g.dir), checks(&g)), ((1, 1), 2));
}

#[test]
fn a_terminal_run_of_an_older_cli_works_without_the_option() {
    for older in [false, true] {
        // The run has a configuration directory of its own, so the script is beside the program.
        let (dir, program) = own_cli(&script(older));
        let args = ["--claude", program.to_str().unwrap(), "--claude-mode", "cli"];
        let g = Gateway::start(script(older), &args, None);
        assert_eq!(said(&ask(&g, false), false), HELLO, "older={older}: {}", g.log());
        assert_eq!(with_and_without(&dir), if older { (0, 1) } else { (1, 0) });
        drop(g);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn an_older_cli_still_gives_its_catalog() {
    let script = json!({"catalog": true, "no_thinking_display": true});
    let g = Gateway::start(script, &["--claude-catalog", "on"], None);
    let model = g.request("GET", "/v1/models/claude-sonnet-test", None, None);
    assert_eq!(model.status, 200, "{}", g.log());
    assert_eq!(model.json()["context_window"], 200000);
    assert!(!g.log().contains("probe incomplete"), "{}", g.log());
}
