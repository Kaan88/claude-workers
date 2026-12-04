use super::{
    http_get,
    paths::{registered_server, LocalPaths},
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};
use zeroize::Zeroizing;

pub fn opencode_program(paths: &LocalPaths) -> Option<PathBuf> {
    // Keep explicit overrides even if invalid: Studio reports their launch error, not "not found".
    if let Some(p) = std::env::var_os("OPENCODE_EXE") {
        return Some(PathBuf::from(p));
    }
    let path = std::env::var_os("PATH");
    let dirs: Vec<_> = path.iter().flat_map(std::env::split_paths).collect();
    let appdata = paths.appdata();
    let local = paths.local_appdata();
    let h = paths.home();
    let shared_home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    if legacy_search_needed(&dirs, h, shared_home.as_deref(), appdata, local) {
        legacy_opencode_search(&dirs, h, appdata, local, Path::is_file)
    } else {
        opencode_cli::find_program()
    }
}

fn legacy_search_needed(
    dirs: &[PathBuf],
    home: &Path,
    shared_home: Option<&Path>,
    appdata: &Path,
    local: &Path,
) -> bool {
    shared_home != Some(home)
        || [home, appdata, local].into_iter().chain(dirs.iter().map(PathBuf::as_path)).any(|p| !p.is_absolute())
}

// The shared finder excludes relative paths and uses a platform-specific home variable.
// Keep Studio's original search order when relative candidates or a different home are possible.
fn legacy_opencode_search(
    dirs: &[PathBuf],
    home: &Path,
    appdata: &Path,
    local: &Path,
    is_file: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let exe = if cfg!(windows) { "opencode.exe" } else { "opencode" };
    let real = |dir: &Path| dir.join("node_modules").join("@opencode").join("cli").join("bin").join(exe);
    dirs.iter()
        .flat_map(|dir| [real(dir), dir.join(exe)])
        .chain([
            real(&home.join("scoop/apps/nodejs/current/bin")),
            real(&home.join("scoop/persist/nodejs/bin")),
            real(&appdata.join("npm")),
            local.join("Programs/opencode").join(exe),
            home.join(".opencode/bin").join(exe),
            home.join(".local/bin").join(exe),
        ])
        .find(|p| is_file(p))
}

fn studio_opencode(paths: &LocalPaths, args: &'static [&'static str], secs: u64) -> Result<String, String> {
    let exe = opencode_program(paths).ok_or("OpenCode executable not found. Set OPENCODE_EXE to its full path.")?;
    // Studio's deadline stops waiting but does not terminate the CLI (which may be reloading or restarting).
    wait_for_opencode(args, secs, move || opencode_cli::run(Command::new(exe), args, Duration::MAX))
}

fn wait_for_opencode(
    args: &[&str],
    secs: u64,
    work: impl FnOnce() -> Result<String, String> + Send + 'static,
) -> Result<String, String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    rx.recv_timeout(Duration::from_secs(secs))
        .unwrap_or_else(|_| Err(format!("opencode {} did not finish within {secs} s.", args.join(" "))))
}

pub fn opencode_reload(paths: &LocalPaths) -> Result<String, String> {
    let text = studio_opencode(paths, &["reload"], 20)?;
    Ok(if text.is_empty() { "Configuration reloaded".into() } else { text })
}

// How many OpenCode sessions are working right now: a restart interrupts them, so the window asks first.
// `None` when the service does not answer (it is down or failed to start), which a restart is the cure for.
pub fn opencode_active(paths: &LocalPaths) -> Option<usize> {
    // The crate's active_sessions only counts entries of type "running"; Studio warns for every entry.
    studio_opencode(paths, &["api", "session.active"], 20).ok().and_then(|text| active_count(&text))
}

fn active_count(text: &str) -> Option<usize> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    Some(v.get("data")?.as_object()?.len())
}

// Stops the background service and starts a fresh one: for what a reload does not reach (plugins, MCP
// servers, providers, a service that failed at boot). If the restart itself fails, stop and start apart.
pub fn opencode_restart(paths: &LocalPaths) -> Result<String, String> {
    restart_with(|args, secs| studio_opencode(paths, args, secs))
}

fn restart_with(mut run: impl FnMut(&'static [&'static str], u64) -> Result<String, String>) -> Result<String, String> {
    if run(&["service", "restart"], 60).is_err() {
        let _ = run(&["service", "stop"], 30);
        run(&["service", "start"], 60)?;
    }
    // Unlike the crate's restart_service, Studio treats any successful exit as an answer.
    run(&["api", "session.active"], 60).map_err(|e| format!("OpenCode restarted but does not answer: {e}"))?;
    Ok("OpenCode restarted".into())
}

// Every model OpenCode knows (cloud and local) with its effort variants: feeds the model pickers.
pub fn opencode_models(paths: &LocalPaths) -> Result<String, String> {
    studio_opencode(paths, &["api", "model.list"], 20)
}

fn openable(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    url.len() <= 2000
        && rest.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && url.bytes().all(|b| b.is_ascii_graphic() && !b"\"'`\\<>^|{}".contains(&b))
}

// Opens documentation links in the default browser (https only).
pub fn open_url(url: &str) -> Result<(), String> {
    if !openable(url) {
        return Err("Only https links can be opened.".into());
    }
    #[cfg(windows)]
    let r = Command::new("explorer").arg(url).spawn();
    #[cfg(target_os = "macos")]
    let r = Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = Command::new("xdg-open").arg(url).spawn();
    r.map(|_| ()).map_err(|e| e.to_string())
}

const SERVER_URL: &str = "https://raw.githubusercontent.com/Kaan88/claude-workers/main/server.mjs";
const SETUP_PS1_URL: &str = "https://raw.githubusercontent.com/Kaan88/claude-workers/main/setup.ps1";
const SETUP_SH_URL: &str = "https://raw.githubusercontent.com/Kaan88/claude-workers/main/setup.sh";

#[derive(Debug)]
pub struct BridgeStatus {
    pub dir: PathBuf,
    pub installed: bool,
    pub version: Option<String>,
    pub latest: Option<String>,
    pub claude_code: bool,
    pub claude_desktop: bool,
    pub node: bool,
    pub claude: bool,
    pub opencode: bool,
    pub codex: bool,
    pub command: String,
    pub unmigrated: Option<PathBuf>,
}

impl BridgeStatus {
    pub fn setup_label(&self) -> String {
        if self.unmigrated.is_some() {
            return "Migrate earlier installation".into();
        }
        if !self.installed {
            return "Install bridge".into();
        }
        match (&self.version, &self.latest) {
            (Some(version), Some(latest)) if version != latest => format!("Update to {latest}"),
            _ => "Run setup again".into(),
        }
    }
}

fn server_version(text: &str) -> Option<String> {
    if let Some((_, version)) = text.split_once("const VERSION = \"") {
        return Some(version.split_once('"')?.0.to_string());
    }
    let rest = &text[text.find("serverInfo:")?..];
    let from = rest.find("version: \"")? + 10;
    let len = rest[from..].find('"')?;
    Some(rest[from..from + len].to_string())
}

fn on_path(name: &str) -> bool {
    let exts: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ".bat"] } else { &[""] };
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| exts.iter().any(|e| dir.join(format!("{name}{e}")).is_file()))
        })
        .unwrap_or(false)
}

// Where OpenAI's installer puts the Codex CLI on Windows when it is not on PATH.
fn codex_install(paths: &LocalPaths) -> PathBuf {
    paths.local_appdata().join("Programs").join("OpenAI").join("Codex").join("bin").join("codex.exe")
}

// The one-step setup of the bridge's README: installs what is missing, updates the bridge, registers it.
pub fn bridge_setup_command() -> String {
    if cfg!(windows) {
        format!("irm {SETUP_PS1_URL} | iex")
    } else {
        format!("curl -fsSL {SETUP_SH_URL} | bash")
    }
}

// Where the setup installs the bridge when it is registered nowhere.

/// Reads bridge registration and dependency status. The network check is optional.
pub fn bridge_status(paths: &LocalPaths, check_latest: bool) -> BridgeStatus {
    let code = registered_server(&paths.claude_code_config);
    let desktop = registered_server(&paths.claude_desktop_config);
    // Use the current registrations even if setup ran after the path snapshot was resolved.
    let default = paths.home().join(".claude/mcp-servers/workers/server.mjs");
    let server = code.as_ref().or(desktop.as_ref()).unwrap_or(&default);
    let text = fs::read_to_string(server).ok();
    let latest = check_latest
        .then(|| {
            http_get(SERVER_URL, &BTreeMap::new(), Some(6000))
                .ok()
                .filter(|r| r.status == 200)
                .and_then(|r| server_version(&r.body))
        })
        .flatten();
    let claude_exe = if cfg!(windows) { "claude.exe" } else { "claude" };
    BridgeStatus {
        dir: server.parent().unwrap_or_else(|| Path::new("")).to_owned(),
        installed: text.is_some(),
        version: text.as_deref().and_then(server_version),
        latest,
        claude_code: code.is_some(),
        claude_desktop: desktop.is_some(),
        node: on_path("node"),
        claude: on_path("claude") || paths.home().join(".local/bin").join(claude_exe).is_file(),
        opencode: opencode_program(paths).is_some(),
        codex: on_path("codex") || codex_install(paths).is_file(),
        command: bridge_setup_command(),
        unmigrated: paths.unmigrated(),
    }
}

pub fn bridge_install() -> Result<String, String> {
    #[cfg(windows)]
    {
        let command = bridge_setup_command();
        Command::new("cmd")
            .args([
                "/c",
                "start",
                "Claude Workers setup",
                "powershell",
                "-NoExit",
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                command.as_str(),
            ])
            .spawn()
            .map(|_| "A terminal window is running the setup. When it finishes, press Check again.".to_string())
            .map_err(|e| format!("Could not open a terminal: {e}"))
    }
    #[cfg(not(windows))]
    {
        Err(format!("Run this in a terminal: {}", bridge_setup_command()))
    }
}

#[derive(Debug, Deserialize)]
pub struct WorkerAuthStatus {
    pub personal: bool,
    pub providers: Vec<WorkerProviderAuth>,
}

#[derive(Debug, Deserialize)]
pub struct WorkerProviderAuth {
    pub id: String,
    pub status: String,
    pub key: bool,
    pub stored: bool,
}

impl WorkerProviderAuth {
    pub fn can_sign_in(&self) -> bool {
        self.status != "No sign-in required"
    }
}

#[derive(Debug, Clone, Copy)]
pub enum WorkerAuthAction {
    Login,
    Logout,
}

fn worker_helper(paths: &LocalPaths) -> Result<Command, String> {
    paths.check_migrated()?;
    let script = env::var_os("STUDIO_WORKER_AUTH_HELPER")
        .map(PathBuf::from)
        .unwrap_or_else(|| paths.current_bridge_server().with_file_name("bridge-auth.mjs"));
    if !script.is_absolute() || !script.is_file() {
        return Err("Install bridge 3.4.0 or newer to manage worker sign-ins.".into());
    }
    let mut cmd = Command::new("node");
    cmd.arg(script);
    if let Some(exe) = opencode_program(paths) {
        cmd.env("OPENCODE_EXE", exe);
    }
    match fs::read(paths.settings_dir.join("job-service.json")) {
        Ok(bytes) => {
            for (key, path) in profile_paths(&bytes)? {
                cmd.env(key, path);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(profile_error()),
    }
    Ok(cmd)
}

fn profile_error() -> String {
    "Cannot read the worker service profile. Check the bridge installation.".into()
}

fn profile_paths(bytes: &[u8]) -> Result<[(&'static str, PathBuf); 3], String> {
    let v: Value = serde_json::from_slice(bytes).map_err(|_| profile_error())?;
    if v["version"] != 1 {
        return Err(profile_error());
    }
    let absolute = |field: &Value| -> Result<PathBuf, String> {
        field.as_str().map(PathBuf::from).filter(|p| p.is_absolute()).ok_or_else(profile_error)
    };
    Ok([
        ("OPENCODE_CONFIG_DIR", absolute(&v["sourceConfig"])?),
        ("WORKERS_OPENCODE_CONFIG_DIR", absolute(&v["env"]["OPENCODE_CONFIG_DIR"])?),
        ("WORKERS_FILE", absolute(&v["workers"])?),
    ])
}

/// Calls the helper for the providers used by the saved workers.
pub fn worker_auth_status(paths: &LocalPaths) -> Result<WorkerAuthStatus, String> {
    let out = worker_helper(paths)?
        .arg("status")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|_| "Could not start the worker sign-in helper.")?;
    if !out.status.success() {
        return Err("Could not read worker sign-ins. Check the bridge installation.".into());
    }
    serde_json::from_slice(&out.stdout).map_err(|_| "Invalid worker sign-in status.".into())
}

/// Takes ownership of the key and clears the UI buffer before invoking the sender.
pub fn submit_worker_key<T>(
    input: &mut String,
    provider: &str,
    send: impl FnOnce(&str, Zeroizing<String>) -> Result<T, String>,
) -> Result<T, String> {
    if input.is_empty() {
        return Err("Enter an API key.".into());
    }
    send(provider, Zeroizing::new(std::mem::take(input)))
}

/// Enters a key through the trusted bridge helper's stdin.
pub fn worker_auth_key(paths: &LocalPaths, provider: &str, key: Zeroizing<String>) -> Result<(), String> {
    if !super::workers::valid_worker_name(provider) || key.is_empty() || key.len() > 65536 {
        return Err("Invalid provider or key.".into());
    }
    let mut child = worker_helper(paths)?
        .args(["key", provider])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "Could not start worker key entry.")?;
    let sent = child.stdin.take().expect("piped stdin").write_all(key.as_bytes());
    drop(key);
    if !child.wait().is_ok_and(|s| s.success()) || sent.is_err() {
        return Err("OpenCode could not save the worker key.".into());
    }
    Ok(())
}

/// Opens a terminal for interactive sign-in or sign-out.
pub fn worker_auth_terminal(paths: &LocalPaths, action: WorkerAuthAction, provider: &str) -> Result<(), String> {
    if !super::workers::valid_worker_name(provider) {
        return Err("Invalid worker sign-in action.".into());
    }
    let action = match action {
        WorkerAuthAction::Login => "login",
        WorkerAuthAction::Logout => "logout",
    };
    let cmd = worker_helper(paths)?;
    let script = cmd.get_args().next().expect("helper script");
    #[cfg(windows)]
    {
        let mut ps = Command::new("powershell");
        for (name, value) in cmd.get_envs() {
            if let Some(value) = value {
                ps.env(name, value);
            }
        }
        ps.env("STUDIO_AUTH_HELPER", script).env("STUDIO_AUTH_ACTION", action).env("STUDIO_AUTH_PROVIDER", provider)
            .args(["-NoProfile", "-NonInteractive", "-Command",
                "$ErrorActionPreference='Stop'; Start-Process node -ArgumentList @(([char]34 + $env:STUDIO_AUTH_HELPER + [char]34), $env:STUDIO_AUTH_ACTION, $env:STUDIO_AUTH_PROVIDER)"])
            .status().map_err(|_| "Could not open a worker sign-in terminal.")?
            .success().then_some(()).ok_or_else(|| "Could not open a worker sign-in terminal.".into())
    }
    #[cfg(not(windows))]
    {
        Err(format!("In a terminal run: node \"{}\" {action} {provider}", Path::new(script).display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_contract_accepts_only_three_absolute_profile_paths() {
        let dir = tempfile::tempdir().unwrap();
        let mut value = serde_json::json!({
            "version":1, "sourceConfig":dir.path().join("personal"),
            "env":{"OPENCODE_CONFIG_DIR":dir.path().join("worker"),"DANGEROUS_SETTING":"ignore"},
            "workers":dir.path().join("workers.json"), "address":"https://example.invalid",
            "command":"ignore"
        });
        let parsed = profile_paths(value.to_string().as_bytes()).unwrap();
        assert_eq!(
            parsed,
            [
                ("OPENCODE_CONFIG_DIR", dir.path().join("personal")),
                ("WORKERS_OPENCODE_CONFIG_DIR", dir.path().join("worker")),
                ("WORKERS_FILE", dir.path().join("workers.json")),
            ]
        );
        value["workers"] = "relative/workers.json".into();
        assert!(profile_paths(value.to_string().as_bytes()).is_err());
        value["workers"] = value["sourceConfig"].clone();
        value["version"] = 2.into();
        assert!(profile_paths(value.to_string().as_bytes()).is_err());
    }
    #[test]
    fn only_a_plain_https_address_is_opened() {
        assert!(openable("https://opencode.ai/v2/docs/models"));
        assert!(openable("https://example.com/a?b=c&d=%20e#f"));
        for bad in [
            "http://opencode.ai",
            "file:///C:/Windows/System32/calc.exe",
            "https://",
            "https:// example.com",
            "https://example.com/a b",
            "https://example.com/\" & calc",
            "https://example.com/\n",
            "https://-option",
            "https://example.com\\..\\x",
            "C:\\Windows\\System32\\calc.exe",
        ] {
            assert!(!openable(bad), "{bad}");
        }
    }

    #[test]
    fn the_active_sessions_are_counted_and_anything_else_is_unknown() {
        assert_eq!(active_count(r#"{"data":{}}"#), Some(0));
        assert_eq!(active_count(r#"{"data":{"ses_a":{"type":"running"},"ses_b":{"type":"waiting"}}}"#), Some(2));
        assert_eq!(active_count("Error: Background service failed to start"), None);
        assert_eq!(active_count(r#"{"data":[]}"#), None);
    }

    #[test]
    fn restart_accepts_a_non_json_answer_and_only_falls_back_if_restart_fails() {
        let mut calls = Vec::new();
        let result = restart_with(|args, secs| {
            calls.push((args.join(" "), secs));
            Ok("not JSON".into())
        });
        assert_eq!(result, Ok("OpenCode restarted".into()));
        assert_eq!(calls, [("service restart".to_owned(), 60), ("api session.active".to_owned(), 60)]);
    }

    #[test]
    fn restart_ignores_stop_errors_and_reports_a_failed_probe() {
        let mut calls = Vec::new();
        let result = restart_with(|args, secs| {
            calls.push((args.join(" "), secs));
            match args {
                ["service", "start"] => Ok(String::new()),
                ["api", "session.active"] => Err("probe failed".into()),
                _ => Err("service command failed".into()),
            }
        });
        assert_eq!(result, Err("OpenCode restarted but does not answer: probe failed".into()));
        assert_eq!(
            calls,
            [
                ("service restart".to_owned(), 60),
                ("service stop".to_owned(), 30),
                ("service start".to_owned(), 60),
                ("api session.active".to_owned(), 60),
            ]
        );
    }

    #[test]
    fn failed_start_is_reported_without_probing() {
        let result = restart_with(|args, _| match args {
            ["service", "start"] => Err("start failed".into()),
            ["service", "restart" | "stop"] => Err("restart or stop failed".into()),
            _ => panic!("must not probe after a failed start"),
        });
        assert_eq!(result, Err("start failed".into()));
    }

    #[test]
    fn timeout_keeps_studios_message_and_lets_work_finish() {
        let (release, blocked) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        assert_eq!(
            wait_for_opencode(&["api", "model.list"], 0, move || {
                blocked.recv().unwrap();
                done.send(()).unwrap();
                Ok(String::new())
            }),
            Err("opencode api model.list did not finish within 0 s.".into()),
        );
        release.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            wait_for_opencode(&["reload"], 20, || Err("Could not run OpenCode: test".into())),
            Err("Could not run OpenCode: test".into()),
        );
    }

    #[test]
    fn an_earlier_relative_path_keeps_precedence_over_an_absolute_executable() {
        let absolute = Path::new(if cfg!(windows) { r"C:\studio-fixture" } else { "/studio-fixture" });
        let dirs = [PathBuf::from("relative"), absolute.to_path_buf()];
        let exe = if cfg!(windows) { "opencode.exe" } else { "opencode" };
        let relative_exe = dirs[0].join(exe);
        let absolute_exe = dirs[1].join(exe);
        assert!(legacy_search_needed(&dirs, absolute, Some(absolute), absolute, absolute));
        assert!(!legacy_search_needed(&dirs[1..], absolute, Some(absolute), absolute, absolute));
        assert!(legacy_search_needed(&dirs[1..], absolute, None, absolute, absolute));
        assert!(legacy_search_needed(&dirs[1..], absolute, Some(absolute), absolute, Path::new("")));
        assert_eq!(
            legacy_opencode_search(&dirs, absolute, absolute, absolute, |p| p == relative_exe || p == absolute_exe),
            Some(relative_exe),
        );
    }
}
