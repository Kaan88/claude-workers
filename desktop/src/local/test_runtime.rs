use super::test_route::safe_id;
use super::{LocalPaths, ModelRef, RouteProgress, ROUTE_PROMPT};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

pub(super) fn worker_job(
    paths: &LocalPaths,
    workspace: &Path,
    check: WorkerCheck<'_>,
    timeout: Duration,
    start: Instant,
    progress: &RouteProgress,
) -> Result<(), String> {
    let cmd = super::paths::registered_mcp_command(paths)?;
    worker_job_with(cmd, paths, workspace, check, timeout, start, progress)
}

fn worker_job_with(
    cmd: Command,
    paths: &LocalPaths,
    workspace: &Path,
    check: WorkerCheck<'_>,
    timeout: Duration,
    start: Instant,
    progress: &RouteProgress,
) -> Result<(), String> {
    let WorkerCheck { name, expected, direct, personal } = check;
    let deadline = start + timeout;
    let mut mcp = Mcp::open_command(cmd, paths, workspace)?;
    let cancelled = || progress.cancelled();
    mcp.call("initialize",json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"Claude Workers","version":"0.1.0"}}),deadline,cancelled)?;
    mcp.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
    mcp.tool_until("list", json!({}), deadline, cancelled)?;
    progress.stage(start, "Bridge list", true);
    if progress.cancelled() {
        return Err("Cancelled before starting a worker.".into());
    }
    let label = workspace
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("Unable to label the test job.")?
        .to_ascii_lowercase();
    let acknowledged = mcp.tool_until(
        "run",
        json!({"worker":name,"directory":workspace,"prompt":ROUTE_PROMPT,
        "allow_edits":false,"files":[],"timeout_seconds":timeout.as_secs(),"label":label}),
        deadline,
        cancelled,
    );
    let job = acknowledged
        .as_deref()
        .ok()
        .and_then(|ack| ack.strip_prefix("started "))
        .and_then(|s| s.split_whitespace().next())
        .filter(|id| id.starts_with("job_") && safe_id(id));
    let Some(job) = job else {
        if let Ok(list) = mcp.tool("list", json!({}), Instant::now() + Duration::from_secs(5)) {
            let owned: std::collections::BTreeSet<_> = list
                .split(|c: char| !c.is_ascii_alphanumeric() && !"-_".contains(c))
                .filter(|id| id.starts_with("job_") && id.ends_with(&label) && safe_id(id))
                .collect();
            for id in owned {
                cancel_job(&mut mcp, id, start, progress);
            }
        }
        if !direct {
            interrupt_sessions(paths, workspace, personal, start, progress);
        }
        return Err(acknowledged.err().unwrap_or_else(|| "The bridge did not return a job ID.".into()));
    };
    let acknowledged = acknowledged.as_deref().expect("job acknowledgement");
    progress.job(job);
    progress.stage(start, "Worker started", true);
    let result = (|| {
        let assigned = acknowledged
            .split_once(&format!(" on worker {name} ("))
            .and_then(|(_, v)| v.split_once(')'))
            .map(|(m, _)| m.split('#').next().unwrap_or(m));
        let matches = assigned.is_some_and(|m| {
            m == expected
                || direct && m.rsplit('/').next() == Some(expected)
                || direct && expected == "Codex CLI default" && m == "codex/default"
                || direct && expected == "Antigravity CLI default" && m == "antigravity/default"
        });
        if !matches {
            return Err("The bridge assigned a different worker or model.".into());
        }
        let response = loop {
            if progress.cancelled() {
                return Err("Cancellation requested.".into());
            }
            if Instant::now() >= deadline {
                return Err("The worker did not finish before its deadline.".into());
            }
            let text = mcp.tool_until("result", json!({"job":job,"wait_seconds":2}), deadline, cancelled)?;
            if terminal_worker_reply(&text) {
                break text;
            }
            std::thread::sleep(Duration::from_millis(75));
        };
        if progress.cancelled() {
            return Err("Cancellation requested.".into());
        }
        let (answer, meta) = response.rsplit_once("\n\n---\n").expect("terminal reply footer");
        if !direct {
            let session = meta
                .lines()
                .find_map(|line| line.strip_prefix("session: ").and_then(|s| s.split_whitespace().next()))
                .filter(|id| safe_id(id))
                .ok_or("The bridge returned no OpenCode session ID.")?;
            let service = Service::open(paths, personal)?;
            let messages = service.messages(session)?;
            let actual = observed_model(&messages).ok_or("The worker session did not report its resolved model.")?;
            if actual != expected {
                return Err("The worker’s OpenCode session resolved a different model.".into());
            }
            progress.stage(start, format!("OpenCode resolved {actual}"), true);
        } else {
            progress.stage(start, format!("Bridge assigned {expected}"), true);
        }
        if answer.trim() != "OK" {
            return Err("The worker reply differed from the expected text OK.".into());
        }
        progress.stage(start, "Reply “OK”", true);
        Ok(())
    })();
    if result.is_err() || progress.cancelled() {
        cancel_job(&mut mcp, job, start, progress);
        if !direct {
            interrupt_sessions(paths, workspace, personal, start, progress);
        }
    }
    result
}

fn terminal_worker_reply(text: &str) -> bool {
    text.rsplit_once("\n\n---\n")
        .is_some_and(|(_, meta)| meta.lines().any(|line| line.starts_with("stats: ") || line.starts_with("session: ")))
}

fn cancel_job(mcp: &mut Mcp, job: &str, start: Instant, progress: &RouteProgress) {
    let ack = mcp.tool("cancel", json!({"job":job}), Instant::now() + Duration::from_secs(30)).is_ok_and(|text| {
        text.strip_prefix(job).is_some_and(|status| {
            [" stopped", " cancelled", " already", " has no record", " failed by", " done by", ": its server"]
                .into_iter()
                .any(|prefix| status.starts_with(prefix))
        })
    });
    progress.stage(start, if ack { "Bridge acknowledged cancellation" } else { "Cancellation unconfirmed" }, ack);
}

fn interrupt_sessions(paths: &LocalPaths, workspace: &Path, personal: bool, start: Instant, progress: &RouteProgress) {
    let acknowledged = Service::open(paths, personal).and_then(|service| service.cancel_in(workspace)).unwrap_or(false);
    progress.stage(
        start,
        if acknowledged { "OpenCode acknowledged interruption" } else { "Interruption unconfirmed" },
        acknowledged,
    );
}

pub(super) struct WorkerCheck<'a> {
    pub name: &'a str,
    pub expected: &'a str,
    pub direct: bool,
    pub personal: bool,
}

pub(super) fn named_subagent(
    paths: &LocalPaths,
    workspace: &Path,
    name: &str,
    expected: &str,
    timeout: Duration,
    start: Instant,
    progress: &RouteProgress,
) -> Result<(), String> {
    let result = run_named_subagent(paths, workspace, name, expected, timeout, start, progress);
    if result.is_err() || progress.cancelled() {
        interrupt_sessions(paths, workspace, true, start, progress);
    }
    result
}

fn run_named_subagent(
    paths: &LocalPaths,
    workspace: &Path,
    name: &str,
    expected: &str,
    timeout: Duration,
    start: Instant,
    progress: &RouteProgress,
) -> Result<(), String> {
    if !super::valid_worker_name(name) {
        return Err("Choose a valid named OpenCode agent.".into());
    }
    let program = super::opencode_program(paths).ok_or("OpenCode is not installed.")?;
    let rule = json!({"action":"subagent","resource":name,"effect":"allow"});
    let deny = json!({"action":"*","resource":"*","effect":"deny"});
    let setup = json!({"agents":{"model-gateway-route-check":{"mode":"primary","description":"Claude Workers route test","permissions":[deny,rule]}}});
    let config = workspace.join("opencode.json");
    fs::write(&config, setup.to_string()).map_err(|_| "Could not prepare the controlled parent session.")?;
    let mut child = Command::new(program);
    child.current_dir(workspace).env("PWD", workspace).env("OPENCODE_CONFIG", &paths.opencode);
    let prompt=format!("Invoke the subagent tool exactly once with the named agent {name}. Send it this instruction: {ROUTE_PROMPT} Do not use any other tools. Report the child’s reply.");
    let output = opencode_cli::run_prompt(
        child,
        expected,
        &["--format", "json", "--archived", "--agent", "model-gateway-route-check"],
        &prompt,
        timeout,
        || progress.cancelled(),
    );
    if progress.cancelled() {
        return Err("The OpenCode test was cancelled.".into());
    }
    let output = output?;
    let events: Vec<Value> = output.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
    let call = events
        .iter()
        .find_map(|ev| {
            let part = &ev["part"];
            let tool = part["tool"].as_str().or_else(|| part["name"].as_str()).or_else(|| ev["tool"].as_str())?;
            let state = &part["state"];
            let input = state.get("input").or_else(|| part.get("input"))?;
            let selected =
                ["agent", "agentName", "subagent_type", "subagentType"].into_iter().any(|k| input[k] == name);
            if tool != "subagent" || !selected {
                return None;
            }
            let meta = &state["metadata"];
            ["sessionID", "sessionId", "childSessionID", "taskId"]
                .into_iter()
                .find_map(|k| meta[k].as_str())
                .filter(|id| safe_id(id))
        })
        .ok_or("OpenCode did not report a named child session from the subagent tool.")?;
    progress.stage(start, format!("Observed named subagent {name}"), true);
    let service = Service::open(paths, true)?;
    let child_messages = service.messages(call)?;
    let actual =
        observed_model(&child_messages).ok_or("The child session did not report its resolved provider and model.")?;
    if actual != expected {
        return Err("OpenCode resolved a different model for the child session.".into());
    }
    progress.stage(start, format!("OpenCode resolved {actual}"), true);
    if observed_reply(&child_messages).as_deref().map(str::trim) != Some("OK") {
        return Err("The child’s reply differed from the expected text OK.".into());
    }
    progress.stage(start, "Reply “OK”", true);
    Ok(())
}

struct Service {
    base: url::Url,
    password: zeroize::Zeroizing<String>,
}

impl Service {
    fn open(paths: &LocalPaths, personal: bool) -> Result<Self, String> {
        let file = if personal {
            std::env::var_os("OPENCODE_SERVICE_FILE").map(PathBuf::from).unwrap_or_else(|| {
                std::env::var_os("XDG_STATE_HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| paths.home().join(".local/state"))
                    .join("opencode/service.json")
            })
        } else {
            paths.settings_dir.join("job-service/state/opencode/service.json")
        };
        let bytes = zeroize::Zeroizing::new(
            fs::read(file).map_err(|_| "The OpenCode service did not publish a session endpoint.")?,
        );
        let link: Value = serde_json::from_slice(&bytes).map_err(|_| "The OpenCode session endpoint is invalid.")?;
        let base =
            super::discovery::http_url(link["url"].as_str().ok_or("The OpenCode session endpoint is missing.")?)?;
        if base.host_str() != Some("127.0.0.1")
            || base.port().is_none()
            || base.path() != "/"
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err("The OpenCode session endpoint must use this PC’s loopback address.".into());
        }
        let password = link["password"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("The OpenCode session endpoint has no credential.")?;
        Ok(Self { base, password: zeroize::Zeroizing::new(password.into()) })
    }
    fn request(&self, path: &str, query: &[(&str, &str)], post: bool) -> Result<Value, String> {
        let mut url = self.base.clone();
        url.set_path(path);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query.iter().copied());
        }
        let token = zeroize::Zeroizing::new(STANDARD.encode(format!("opencode:{}", self.password.as_str())));
        let agent: ureq::Agent =
            ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(5))).max_redirects(0).build().into();
        let auth = format!("Basic {}", token.as_str());
        let mut response = if post {
            agent.post(url.as_str()).header("Authorization", &auth).send_empty()
        } else {
            agent.get(url.as_str()).header("Authorization", &auth).call()
        }
        .map_err(|_| "The OpenCode session endpoint did not answer.")?;
        let bytes = response
            .body_mut()
            .with_config()
            .limit(2 * 1024 * 1024)
            .read_to_vec()
            .map_err(|_| "Could not read the OpenCode session response.")?;
        if post && bytes.is_empty() {
            return Ok(Value::Null);
        }
        let mut body: Value =
            serde_json::from_slice(&bytes).map_err(|_| "The OpenCode session response was invalid.")?;
        Ok(body.get_mut("data").map(Value::take).unwrap_or(body))
    }
    fn messages(&self, session: &str) -> Result<Value, String> {
        self.request(
            &format!("/api/session/{session}/message"),
            &[("limit", "8"), ("order", "desc"), ("type", "assistant")],
            false,
        )
    }
    fn cancel_in(&self, workspace: &Path) -> Result<bool, String> {
        let workspace = workspace.to_str().ok_or("Unable to identify the test directory.")?;
        let sessions = self.request("/api/session", &[("directory", workspace)], false)?;
        let sessions = sessions.as_array().ok_or("OpenCode did not return a session list.")?;
        let normalize = |path: &str| path.strip_prefix(r"\\?\").unwrap_or(path).replace('\\', "/");
        let directory = normalize(workspace);
        let targets = sessions
            .iter()
            .filter(|v| {
                v["directory"].as_str().is_some_and(|path| {
                    let target = normalize(path);
                    if cfg!(windows) {
                        directory.eq_ignore_ascii_case(&target)
                    } else {
                        directory == target
                    }
                })
            })
            .filter_map(|v| v["id"].as_str().filter(|id| safe_id(id)))
            .collect::<std::collections::BTreeSet<_>>();
        let mut acknowledged = true;
        for id in targets {
            acknowledged &= self.request(&format!("/api/session/{id}/interrupt"), &[], true).is_ok();
        }
        Ok(acknowledged)
    }
}

fn observed_model(messages: &Value) -> Option<String> {
    messages.as_array()?.iter().find_map(|message| {
        let data = message.get("info").unwrap_or(message);
        let provider = data["providerID"].as_str().or_else(|| data["model"]["providerID"].as_str())?;
        let model = data["modelID"]
            .as_str()
            .or_else(|| data["model"]["id"].as_str())
            .or_else(|| data["model"]["modelID"].as_str())?;
        Some(ModelRef { provider: provider.into(), model: model.into(), ..Default::default() }.base())
    })
}
fn observed_reply(messages: &Value) -> Option<String> {
    messages.as_array()?.iter().find_map(|message| {
        let parts = message["parts"].as_array()?;
        let text: Vec<_> = parts.iter().filter(|p| p["type"] == "text").filter_map(|p| p["text"].as_str()).collect();
        (!text.is_empty()).then(|| text.join(""))
    })
}

struct Mcp {
    child: Child,
    input: Option<ChildStdin>,
    replies: mpsc::Receiver<Value>,
    serial: u64,
}

impl Mcp {
    fn open_command(mut cmd: Command, paths: &LocalPaths, workspace: &Path) -> Result<Self, String> {
        cmd.current_dir(workspace)
            .env("WORKERS_HOME", &paths.settings_dir)
            .env("WORKERS_FILE", &paths.workers)
            .env("WORKERS_CLAUDE_FILE", &paths.legacy_workers)
            .env_remove("WORKERS_ALLOW_ANY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(dir) = paths.opencode.parent() {
            cmd.env("OPENCODE_CONFIG_DIR", dir);
        }
        if let Some(program) = super::opencode_program(paths) {
            cmd.env("OPENCODE_EXE", program);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x08000000);
        }
        let mut child = cmd.spawn().map_err(|_| "Could not start the registered Claude Workers bridge.")?;
        let input = child.stdin.take().expect("piped stdin");
        let output = child.stdout.take().expect("piped stdout");
        let (tx, replies) = mpsc::sync_channel(64);
        std::thread::spawn(move || {
            use std::io::Read;
            let mut stream = BufReader::new(output);
            loop {
                let mut line = String::new();
                match stream.by_ref().take(1024 * 1024).read_line(&mut line) {
                    Ok(len) if len > 0 => {}
                    _ => return,
                }
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    if value["id"].is_number() && tx.send(value).is_err() {
                        return;
                    }
                }
            }
        });
        Ok(Self { child, input: Some(input), replies, serial: 0 })
    }

    fn send(&mut self, value: &Value) -> Result<(), String> {
        let input = self.input.as_mut().ok_or("The Claude Workers bridge pipe closed.")?;
        writeln!(input, "{value}").map_err(|_| "The Claude Workers bridge pipe closed.".into())
    }
    fn call(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
        cancelled: impl Fn() -> bool,
    ) -> Result<Value, String> {
        if cancelled() {
            return Err("Cancellation requested.".into());
        }
        self.serial += 1;
        let id = self.serial;
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        loop {
            if cancelled() {
                return Err("Cancellation requested.".into());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let value = match self.replies.recv_timeout(left.min(Duration::from_millis(150))) {
                Ok(value) => value,
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => continue,
                Err(_) => return Err("The Claude Workers bridge did not reply before the deadline.".into()),
            };
            if value["id"] != id {
                continue;
            }
            return value
                .get("result")
                .cloned()
                .ok_or_else(|| "The Claude Workers bridge rejected the request.".into());
        }
    }
    fn tool(&mut self, name: &str, args: Value, deadline: Instant) -> Result<String, String> {
        self.tool_until(name, args, deadline, || false)
    }

    fn tool_until(
        &mut self,
        name: &str,
        args: Value,
        deadline: Instant,
        cancelled: impl Fn() -> bool,
    ) -> Result<String, String> {
        let reply = self.call("tools/call", json!({"name":name,"arguments":args}), deadline, cancelled)?;
        if reply["isError"] == true {
            return Err(format!("The bridge reported an error during {name}. Check the worker, service and sign-in."));
        }
        reply["content"][0]["text"].as_str().map(str::to_owned).ok_or("The bridge returned no observation text.".into())
    }
}
impl Drop for Mcp {
    fn drop(&mut self) {
        drop(self.input.take());
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_observations_require_a_model_and_real_assistant_text() {
        let events = json!([{
            "info": {"model":{"providerID":"local","id":"gpt-6.2-sol"}},
            "parts": [{"type":"reasoning","text":"private"}, {"type":"text","text":"OK"}]
        }]);
        assert_eq!(observed_model(&events).as_deref(), Some("local/gpt-6.2-sol"));
        assert_eq!(observed_reply(&events).as_deref(), Some("OK"));
        assert_eq!(observed_model(&json!([{"modelID":"sol"}])), None);
    }

    #[test]
    fn only_a_final_worker_reply_ends_polling() {
        for text in ["job_a still queued", "job_a still running", "job_a starting", "OK"] {
            assert!(!terminal_worker_reply(text));
        }
        assert!(terminal_worker_reply("OK\n\n---\nstats: fixture"));
    }

    #[test]
    fn worker_test_verifies_the_job_id_over_mcp() {
        exercise_worker("good");
    }

    #[test]
    fn worker_error_cancels_the_owned_job_and_closes_bridge_stdin() {
        exercise_worker("bad");
    }

    #[test]
    fn cancelling_a_pending_worker_waits_for_bridge_acknowledgement() {
        exercise_worker("cancel");
    }

    fn exercise_worker(mode: &str) {
        if !Command::new("node")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
        {
            return;
        }
        let folder = tempfile::tempdir().unwrap();
        let paths = LocalPaths::for_home(folder.path(), folder.path());
        let script = folder.path().join("server.mjs");
        let trace = folder.path().join("trace");
        fs::write(&script,r#"
import {createInterface} from "node:readline";
import {readdirSync,appendFileSync} from "node:fs";
const io=createInterface({input:process.stdin});
const [trace, mode]=process.argv.slice(2);
let polls=0;
for await (const line of io) {
  const {id,method,params}=JSON.parse(line);
  if (id===undefined) continue;
  let result={};
  if (method==="initialize") result={protocolVersion:"2024-11-05"};
  if (method==="tools/call") {
    const {name,arguments:args}=params;
    const responses={
      list:()=> "Workers: cc-reviewer",
      run:()=> {
        if (args.worker!=="cc-reviewer" || args.prompt!=="Reply with exactly OK." || args.allow_edits || args.files.length || readdirSync(args.directory).length) throw Error("unexpected request");
        return "started job_fixture_1-route-test on worker cc-reviewer (claude-code/opus)";
      },
      result:()=> {
        if (args.job!=="job_fixture_1-route-test") throw Error("wrong job");
        if (++polls===1) return args.job+" still queued";
        if (polls===2 || mode==="cancel") return args.job+" waiting on a fixture";
        return (mode==="bad"?"wrong answer":"OK")+"\n\n---\nstats: fixture";
      },
      cancel:()=> {
        if (args.job!=="job_fixture_1-route-test") throw Error("wrong cancellation");
        appendFileSync(trace,"cancel\n");
        return args.job+" already done";
      }
    };
    result={content:[{type:"text",text:responses[name]()}],isError:false};
  }
  console.log(JSON.stringify({jsonrpc:"2.0",id,result}));
}
appendFileSync(trace,"eof "+polls+"\n");
"#).unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let progress = RouteProgress::default();
        let canceller = (mode == "cancel").then(|| {
            let progress = progress.clone();
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                while progress.snapshot().job.is_none() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                progress.cancel();
            })
        });
        let mut cmd = Command::new("node");
        cmd.args([script.as_os_str(), trace.as_os_str(), std::ffi::OsStr::new(mode)]);
        let start = Instant::now();
        let outcome = worker_job_with(
            cmd,
            &paths,
            workspace.path(),
            WorkerCheck { name: "cc-reviewer", expected: "claude-code/opus", direct: true, personal: false },
            Duration::from_secs(10),
            start,
            &progress,
        );
        if let Some(canceller) = canceller {
            canceller.join().unwrap();
        }
        let report = progress.snapshot();
        let fail = mode != "good";
        assert_eq!(outcome.is_ok(), !fail);
        assert_eq!(report.job.as_deref(), Some("job_fixture_1-route-test"));
        let trace = fs::read_to_string(trace).unwrap();
        if mode == "cancel" {
            assert!(trace.starts_with("cancel\neof "));
            assert!(outcome.unwrap_err().contains("Cancellation"));
        } else {
            assert_eq!(trace, if fail { "cancel\neof 3\n" } else { "eof 3\n" });
        }
        assert_eq!(report.stages.iter().any(|stage| stage.name == "Bridge acknowledged cancellation"), fail);
    }
}
