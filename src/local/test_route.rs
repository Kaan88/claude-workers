//! Bounded inference checks. Observations are safe labels, identifiers and timings.
use super::{LocalDraft, LocalPaths, ModelRef, WorkerRuns};
use crate::local::test_runtime::{named_subagent, worker_job, WorkerCheck};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const ROUTE_PROMPT: &str = "Reply with exactly OK.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteTarget {
    Gateway(String, String),
    Agent(String),
    Worker(String),
}

impl RouteTarget {
    pub fn name(&self) -> &str {
        match self {
            Self::Gateway(_, m) | Self::Agent(m) | Self::Worker(m) => m,
        }
    }
    pub fn path(&self) -> usize {
        match self {
            Self::Gateway(..) => 0,
            Self::Agent(_) => 1,
            Self::Worker(_) => 2,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RouteStage {
    pub name: String,
    pub observed: String,
    pub elapsed_ms: u128,
    pub passed: bool,
}

#[derive(Clone, Debug, Default)]
pub struct RouteReport {
    pub stages: Vec<RouteStage>,
    pub result: Option<Result<(), String>>,
    pub job: Option<String>,
    pub run: Option<String>,
    pub key: Option<String>,
}

#[derive(Clone, Default)]
pub struct RouteProgress {
    inner: Arc<Mutex<RouteReport>>,
    cancelled: Arc<AtomicBool>,
}

impl RouteProgress {
    pub fn snapshot(&self) -> RouteReport {
        self.inner.lock().map(|report| report.clone()).unwrap_or_default()
    }
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
    fn update(&self, f: impl FnOnce(&mut RouteReport)) {
        if let Ok(mut r) = self.inner.lock() {
            f(&mut r);
        }
    }
    pub fn job(&self, id: &str) {
        self.update(|r| r.job = Some(id.into()));
    }
    pub fn stage(&self, start: Instant, name: impl Into<String>, passed: bool) {
        let utc = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let secs = utc.as_secs() % 86400;
        let observed = format!("{:02}:{:02}:{:02}.{:03}", secs / 3600, secs / 60 % 60, secs % 60, utc.subsec_millis());
        let stage = RouteStage { name: name.into(), observed, elapsed_ms: start.elapsed().as_millis(), passed };
        self.update(|r| r.stages.push(stage));
    }
}

pub fn test_directory(_paths: &LocalPaths) -> PathBuf {
    std::env::temp_dir()
}

pub fn route_expected(
    draft: &LocalDraft,
    target: &RouteTarget,
    gateway: Option<&str>,
) -> Result<(String, String), String> {
    let cfg = draft.opencode();
    match target {
        RouteTarget::Gateway(p, m) => {
            let model = ModelRef { provider: p.clone(), model: m.clone(), ..Default::default() };
            super::check_gateway_agent_target(cfg, &model)?;
            let p = &cfg["providers"][p];
            let endpoint = p["settings"]["baseURL"].as_str().ok_or("This provider has no inference endpoint.")?;
            let model = p["models"][m]["modelID"].as_str().unwrap_or(m);
            let account = if gateway.is_some_and(|gw| super::same_endpoint(gw, endpoint)) {
                if model.starts_with("gpt-") {
                    "Server Codex"
                } else {
                    "Server Claude"
                }
            } else {
                p["name"].as_str().unwrap_or("Provider credential")
            };
            Ok((model.into(), account.into()))
        }
        RouteTarget::Agent(name) => {
            let a = &cfg["agents"][name];
            if !a.is_object() || a["disabled"] == true || super::AgentMode::of(a) == super::AgentMode::Primary {
                return Err("Choose a saved, enabled agent that can run as a subagent.".into());
            }
            if !super::bridge_guarded_agent(a) {
                return Err("The test requires approval or denial rules for edits and shell commands.".into());
            }
            let mut r = ModelRef::parse(&a["model"]);
            if r.base().is_empty() {
                r = super::default_model(cfg);
            }
            if r.base().is_empty() {
                return Err("Choose an explicit model for the subagent or for OpenCode’s default.".into());
            }
            let fake = json!({"runs":"opencode","agent":name});
            let route = super::resolve_worker_route(cfg, &fake, gateway);
            Ok((r.base(), route.account))
        }
        RouteTarget::Worker(name) => {
            let worker = &draft.workers()["workers"][name];
            if WorkerRuns::of(worker).is_none() {
                return Err("Choose a saved worker.".into());
            }
            let route = super::resolve_worker_route(cfg, worker, gateway);
            if let Some(problem) = route.problem {
                return Err(problem);
            }
            if route.model == "OpenCode default" {
                return Err("Choose an explicit model for this OpenCode worker.".into());
            }
            Ok((route.model, route.account))
        }
    }
}

pub fn run_test_route(draft: LocalDraft, target: RouteTarget, timeout: u64, progress: &RouteProgress) -> RouteReport {
    let start = Instant::now();
    let timeout = Duration::from_secs(timeout.clamp(5, 120));
    let result = run(&draft, target, start, timeout, progress);
    if let Err(error) = &result {
        let word = if progress.cancelled() { "Test cancelled" } else { "Test failed" };
        progress.stage(start, word, false);
        progress.update(|r| r.result = Some(Err(error.clone())));
    } else {
        progress.update(|r| r.result = Some(Ok(())));
    }
    progress.snapshot()
}

fn run(
    d: &LocalDraft,
    target: RouteTarget,
    start: Instant,
    timeout: Duration,
    progress: &RouteProgress,
) -> Result<(), String> {
    if d.changed_on_disk()? {
        return Err("Local configuration changed outside the app. Reload and review the target.".into());
    }
    let expected = route_expected(d, &target, None)?.0;
    if progress.cancelled() {
        return Err("Cancelled before starting.".into());
    }
    match target {
        RouteTarget::Gateway(p, m) => gateway_test(d, &p, &m, &expected, start, timeout, progress),
        RouteTarget::Agent(name) => with_workspace(d.paths(), |workspace| {
            named_subagent(d.paths(), workspace, &name, &expected, timeout, start, progress)
        }),
        RouteTarget::Worker(name) => {
            let direct = WorkerRuns::of(&d.workers()["workers"][&name]) != Some(WorkerRuns::OpenCode);
            let personal = super::worker_service(d.workers()) == super::WorkerService::Personal;
            with_workspace(d.paths(), |workspace| {
                worker_job(
                    d.paths(),
                    workspace,
                    WorkerCheck { name: &name, expected: &expected, direct, personal },
                    timeout,
                    start,
                    progress,
                )
            })
        }
    }
}

fn with_workspace(paths: &LocalPaths, run: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
    with_workspace_at(paths, &test_directory(paths), run)
}

fn with_workspace_at(
    paths: &LocalPaths,
    root: &Path,
    run: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    paths.check_migrated()?;
    let root = root.canonicalize().map_err(|e| format!("Could not locate the system temporary directory: {e}"))?;
    for tree in [
        paths.settings_dir.clone(),
        paths.home().join(".config/claude-workers"),
        paths.home().join(".config/opencode-bridge"),
    ] {
        let tree = tree.canonicalize().unwrap_or(tree);
        if root.starts_with(&tree) {
            return Err("The system temporary directory must be outside the bridge configuration trees.".into());
        }
    }
    let dir = tempfile::Builder::new()
        .prefix("route-")
        .tempdir_in(&root)
        .map_err(|e| format!("Could not open an empty test workspace: {e}"))?;
    run(dir.path())
}

fn gateway_test(
    d: &LocalDraft,
    p: &str,
    m: &str,
    model: &str,
    start: Instant,
    timeout: Duration,
    progress: &RouteProgress,
) -> Result<(), String> {
    let p = &d.opencode()["providers"][p];
    let endpoint = p["settings"]["baseURL"].as_str().ok_or("This provider has no inference endpoint.")?;
    let mut url = super::discovery::http_url(endpoint)?;
    if url.query().is_some() || url.fragment().is_some() {
        return Err("Remove the query or fragment from the provider URL before testing.".into());
    }
    let bearer = super::discovery::resolve_provider_origin_key(
        endpoint,
        p["settings"]["apiKey"].as_str().or_else(|| p["apiKey"].as_str()).unwrap_or(""),
    )?;
    let base = url.path().trim_end_matches('/').to_owned();
    let list = if base.ends_with("/v1") && !bearer.is_empty() {
        super::gateway_listing(endpoint, bearer.trim())?
    } else {
        url.set_path(&format!("{base}/models"));
        let headers = if bearer.is_empty() {
            BTreeMap::new()
        } else {
            BTreeMap::from([("Authorization".into(), format!("Bearer {}", bearer.trim()))])
        };
        let reply = super::http_get(url.as_str(), &headers, Some(7000))?;
        if !(200..300).contains(&reply.status) {
            return Err(http_problem(reply.status, &reply.body));
        }
        let body: Value = serde_json::from_str(&reply.body).map_err(|_| "The model listing was invalid.")?;
        super::normalise_listing(&body, false).into_iter().map(|m| m.id).collect()
    };
    if !list.contains(model) {
        return Err(format!("The endpoint did not list {model}."));
    }
    progress.stage(start, format!("Listed {model}"), true);
    if progress.cancelled() {
        return Err("Cancelled before sending an inference request.".into());
    }
    if let Some(id) = bearer
        .trim()
        .strip_prefix("kweb_")
        .and_then(|k| k.split_once('_'))
        .map(|(id, _)| id)
        .filter(|id| id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        progress.update(|r| r.key = Some(id.into()));
    }
    url.set_path(&format!("{base}/chat/completions"));
    let time = timeout.saturating_sub(start.elapsed());
    if time.is_zero() {
        return Err("The test timed out before inference.".into());
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(time))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .into();
    let mut post = agent.post(url.as_str()).header("Content-Type", "application/json");
    if !bearer.is_empty() {
        post = post.header("Authorization", format!("Bearer {}", bearer.trim()));
    }
    let payload =
        json!({"model":model,"messages":[{"role":"user","content":ROUTE_PROMPT}],"max_tokens":128,"stream":false});
    let mut response = post.send(payload.to_string()).map_err(|_| "The inference endpoint did not answer.")?;
    if progress.cancelled() {
        return Err("Cancelled after sending the request. The HTTP request may have used quota.".into());
    }
    let status = response.status().as_u16();
    let observed_id = response.headers().get("x-request-id").and_then(|h| h.to_str().ok()).filter(|id| safe_id(id));
    if let Some(run) = response
        .headers()
        .get("x-model-gateway-run-id")
        .and_then(|value| value.to_str().ok())
        .filter(|id| id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        progress.update(|report| report.run = Some(run.into()));
    }
    if let Some(id) = observed_id {
        progress.stage(start, format!("Inference response · {id}"), (200..300).contains(&status));
    } else {
        progress.stage(start, "Inference response", (200..300).contains(&status));
    }
    let body = response
        .body_mut()
        .with_config()
        .limit(1024 * 1024)
        .read_to_string()
        .map_err(|_| "Could not read the inference response.")?;
    if !(200..300).contains(&status) {
        return Err(http_problem(status, &body));
    }
    let answer: Value = serde_json::from_str(&body).map_err(|_| "The inference response was invalid.")?;
    if answer["model"].as_str().is_some_and(|id| id != model && id != m) {
        return Err("The API reported a different model.".into());
    }
    if answer["choices"][0]["message"]["content"].as_str().map(str::trim) != Some("OK") {
        return Err("The response differed from the expected text OK.".into());
    }
    progress.stage(start, "Reply “OK”", true);
    Ok(())
}

pub(super) fn safe_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 160 && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn http_problem(status: u16, body: &str) -> String {
    if status == 429 {
        let text = body.to_ascii_lowercase();
        if text.contains("claude") && (text.contains("usage limit") || text.contains("rate limit")) {
            "Claude login reached a usage limit. Reset time unavailable.".into()
        } else if text.contains("concurren") || text.contains("no free slot") {
            "The gateway is at its concurrency limit.".into()
        } else {
            "Rate limited · cause unknown.".into()
        }
    } else if status == 401 {
        "The endpoint refused the provider credential.".into()
    } else if status == 403 {
        "The credential does not permit this model or route.".into()
    } else {
        format!("The inference endpoint returned HTTP {status}.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
    };

    #[test]
    fn workspace_checks_migration_and_uses_disposable_system_temp() {
        let fixture = tempfile::tempdir().unwrap();
        let paths = LocalPaths::for_home(fixture.path(), fixture.path());
        let legacy = fixture.path().join(".config/opencode-bridge");
        let temp = fixture.path().join("scratch");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir(&temp).unwrap();
        assert!(with_workspace_at(&paths, &temp, |_| panic!("migrated first")).is_err());
        assert_eq!(temp.read_dir().unwrap().count(), 0);
        std::fs::create_dir(&paths.settings_dir).unwrap();
        for tree in [&legacy, &paths.settings_dir] {
            assert!(with_workspace_at(&paths, tree, |_| panic!("outside config")).is_err());
        }
        with_workspace_at(&paths, &temp, |workspace| {
            assert_eq!(workspace.parent(), Some(temp.canonicalize().unwrap().as_path()));
            assert_eq!(workspace.read_dir().unwrap().count(), 0);
            Ok(())
        })
        .unwrap();
        assert_eq!(temp.read_dir().unwrap().count(), 0);
    }

    #[test]
    fn gateway_route_checks_membership_and_sends_one_bounded_prompt() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1", server.local_addr().unwrap());
        let handler = std::thread::spawn(move || {
            for (method, expected, body) in [
                ("GET", "/v1/models?", "{\"data\":[{\"id\":\"sonnet\"}],\"has_more\":false}"),
                (
                    "POST",
                    "/v1/chat/completions",
                    "{\"model\":\"sonnet\",\"choices\":[{\"message\":{\"content\":\"OK\"}}]}",
                ),
            ] {
                let (mut stream, _) = server.accept().unwrap();
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with(&format!("{method} {expected}")));
                let mut size = 0;
                let mut authenticated = false;
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    let header = line.trim_end().to_ascii_lowercase();
                    if let Some(len) = header.strip_prefix("content-length: ") {
                        size = len.parse().unwrap();
                    }
                    if header == "authorization: bearer fixture-route-key" {
                        authenticated = true;
                    }
                }
                assert!(authenticated);
                if method == "POST" {
                    let mut request = vec![0; size];
                    reader.read_exact(&mut request).unwrap();
                    let value: Value = serde_json::from_slice(&request).unwrap();
                    assert_eq!(value["messages"][0]["content"], ROUTE_PROMPT);
                    assert_eq!(value["max_tokens"], 128);
                }
                write!(stream,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nX-Request-Id: 01234567\r\n\r\n{body}",body.len()).unwrap();
            }
        });
        let folder = tempfile::tempdir().unwrap();
        let paths = LocalPaths::for_home(folder.path(), folder.path());
        std::fs::create_dir_all(paths.opencode.parent().unwrap()).unwrap();
        let mut provider = super::super::new_backend("Fixture", &endpoint, Some("fixture-route-key"));
        provider["models"]["sonnet"] = json!({"name":"Sonnet"});
        std::fs::write(&paths.opencode, json!({"providers":{"fixture":provider}}).to_string()).unwrap();
        let draft = LocalDraft::open(paths).unwrap();
        let report = run_test_route(
            draft,
            RouteTarget::Gateway("fixture".into(), "sonnet".into()),
            10,
            &RouteProgress::default(),
        );
        assert_eq!(report.result, Some(Ok(())));
        assert_eq!(report.stages.len(), 3);
        assert!(report.run.is_none());
        handler.join().unwrap();
    }
}
