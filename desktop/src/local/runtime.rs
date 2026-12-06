use super::paths::{registered_server, LocalPaths};
use serde::Deserialize;
use serde_json::Value;
use std::{
    env,
    ffi::OsStr,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};
use zeroize::Zeroizing;

pub fn opencode_program(paths: &LocalPaths) -> Option<PathBuf> {
    opencode_executable(paths).ok()
}

fn opencode_executable(paths: &LocalPaths) -> Result<PathBuf, String> {
    select_opencode_program(paths, env::var_os("OPENCODE_EXE").as_deref(), env::var_os("PATH").as_deref())
}

fn select_opencode_program(
    paths: &LocalPaths,
    explicit: Option<&OsStr>,
    path: Option<&OsStr>,
) -> Result<PathBuf, String> {
    if let Some(explicit) = explicit {
        let path = Path::new(explicit);
        return (path.is_absolute() && path.is_file())
            .then(|| path.to_owned())
            .ok_or_else(|| "OPENCODE_EXE must be the absolute path to an existing executable.".into());
    }
    let exe = if cfg!(windows) { "opencode.exe" } else { "opencode" };
    let real = |dir: &Path| dir.join("node_modules").join("@opencode").join("cli").join("bin").join(exe);
    let home = paths.home();
    path.into_iter()
        .flat_map(env::split_paths)
        .flat_map(|dir| [real(&dir), dir.join(exe)])
        .chain([
            real(&home.join("scoop/apps/nodejs/current/bin")),
            real(&home.join("scoop/persist/nodejs/bin")),
            real(&paths.appdata().join("npm")),
            paths.local_appdata().join("Programs/opencode").join(exe),
            home.join(".opencode/bin").join(exe),
            home.join(".local/bin").join(exe),
        ])
        .find(|p| p.is_absolute() && p.is_file())
        .ok_or_else(|| "OpenCode executable not found. Set OPENCODE_EXE to its full path.".into())
}

fn studio_opencode(paths: &LocalPaths, args: &'static [&'static str], secs: u64) -> Result<String, String> {
    let exe = opencode_executable(paths)?;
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
    let _guard = OPENCODE_MUTATION.lock().map_err(|_| "The OpenCode operation was interrupted.")?;
    let exe = opencode_executable(paths)?;
    match service_command(&exe, &["reload"])? {
        CommandOutcome::Success => Ok("Personal OpenCode configuration reloaded".into()),
        CommandOutcome::Failed => Err("Personal OpenCode reload failed.".into()),
    }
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
    let _guard = OPENCODE_MUTATION.lock().map_err(|_| "The OpenCode operation was interrupted.")?;
    let exe = opencode_executable(paths)?;
    restart_with(|args| service_command(&exe, args), || studio_opencode(paths, &["api", "session.active"], 60))
}

static OPENCODE_MUTATION: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(PartialEq)]
enum CommandOutcome {
    Success,
    Failed,
}

fn service_command(exe: &Path, args: &[&str]) -> Result<CommandOutcome, String> {
    let mut command = Command::new(exe);
    command.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let status = command
        .status()
        .map_err(|e| format!("Couldn't confirm that personal OpenCode {} exited: {e}", args.join(" ")))?;
    Ok(if status.success() { CommandOutcome::Success } else { CommandOutcome::Failed })
}

fn restart_with(
    mut run: impl FnMut(&[&str]) -> Result<CommandOutcome, String>,
    probe: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    if run(&["service", "restart"])? == CommandOutcome::Failed {
        run(&["service", "stop"])?;
        if run(&["service", "start"])? == CommandOutcome::Failed {
            return Err("Personal OpenCode did not start.".into());
        }
    }
    probe().map_err(|e| format!("Personal OpenCode restarted but does not answer: {e}"))?;
    Ok("Personal OpenCode restarted".into())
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

#[derive(Debug)]
pub struct BridgeStatus {
    pub dir: PathBuf,
    pub installed: bool,
    pub version: Option<String>,
    pub bundled_version: Option<String>,
    pub git_checkout: bool,
    pub claude_code: bool,
    pub claude_desktop: bool,
    pub node: bool,
    pub claude: bool,
    pub opencode: bool,
    pub codex: bool,
    pub unmigrated: Option<PathBuf>,
}

impl BridgeStatus {
    pub fn setup_label(&self) -> &'static str {
        if self.unmigrated.is_some() {
            "Migrate earlier installation"
        } else if !self.installed {
            "Install bridge"
        } else {
            "Run bundled setup"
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

fn claude_program_found(paths: &LocalPaths) -> bool {
    let name = if cfg!(windows) { "claude.exe" } else { "claude" };
    on_path("claude")
        || [".local/bin", ".claude/local"].iter().any(|dir| paths.home().join(dir).join(name).is_file())
}

fn node_program() -> Option<PathBuf> {
    if on_path("node") {
        return Some(PathBuf::from("node"));
    }
    // A running copy of the app can still have the PATH from before Node was installed.
    #[cfg(windows)]
    for key in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Some(path) = env::var_os(key).map(|dir| PathBuf::from(dir).join("nodejs/node.exe")) {
            if path.is_file() {
                return Some(path);
            }
        }
    }
    None
}

/// Reads the installed bridge and registrations from disk.
pub fn bridge_status(paths: &LocalPaths) -> BridgeStatus {
    let default = paths.home().join(".claude/mcp-servers/workers/server.mjs");
    let code = registered_server(&paths.claude_code_config).filter(|path| path.is_file());
    let desktop = registered_server(&paths.claude_desktop_config).filter(|path| path.is_file());
    let server = code.as_ref().or(desktop.as_ref()).unwrap_or(&default);
    let text = fs::read_to_string(server).ok();
    let dir = server.parent().unwrap_or_else(|| Path::new("")).to_owned();
    BridgeStatus {
        git_checkout: dir.join(".git").exists(),
        dir,
        installed: text.is_some(),
        version: text.as_deref().and_then(server_version),
        bundled_version: server_version(include_str!("../../../server.mjs")),
        claude_code: code.is_some(),
        claude_desktop: desktop.is_some(),
        node: node_program().is_some(),
        claude: claude_program_found(paths),
        opencode: opencode_program(paths).is_some(),
        codex: on_path("codex") || codex_install(paths).is_file(),
        unmigrated: paths.unmigrated(),
    }
}

pub fn bridge_install(update: bool) -> Result<String, String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let app = env::current_exe().map_err(|e| format!("Could not locate the bridge bundle: {e}"))?;
        let script = app.with_file_name("bridge").join("setup.ps1");
        #[cfg(debug_assertions)]
        let script = if script.is_file() { script } else { Path::new(env!("CARGO_MANIFEST_DIR")).join("../setup.ps1") };
        if !script.is_file() {
            return Err("Run the Claude Workers installer to get the bundled bridge files.".into());
        }
        let mut command = Command::new("powershell.exe");
        command
            .creation_flags(0x10)
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(script)
            .arg("-Bundled");
        if update {
            command.arg("-UpdateBridge");
        }
        let status = command.status().map_err(|e| format!("Could not run bridge setup: {e}"))?;
        if !status.success() {
            return Err(format!("Bridge setup ended with {status}."));
        }
        let paths = LocalPaths::resolve();
        if registered_server(&paths.claude_code_config).is_some_and(|path| path.is_file()) {
            Ok("Bridge registered. Start a new Claude Code session.".into())
        } else if !claude_program_found(&paths) {
            Ok("Bridge files installed. Install Claude Code, then run Bridge setup to register them.".into())
        } else {
            Err("Bridge files are installed, but Claude Code registration could not be confirmed.".into())
        }
    }
    #[cfg(not(windows))]
    {
        let _ = update;
        Err("Run setup.sh from the Claude Workers repository in a terminal.".into())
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
    let mut cmd = Command::new(node_program().ok_or("Install Node.js to manage worker sign-ins.")?);
    cmd.arg(script);
    cmd.env("OPENCODE_EXE", opencode_executable(paths)?);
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
    fn restart_falls_back_only_after_a_confirmed_failed_exit() {
        let mut calls = Vec::new();
        assert!(restart_with(
            |args| {
                calls.push(args.join(" "));
                Err("restart exit unknown".into())
            },
            || panic!("Unknown exit must stop the sequence")
        )
        .is_err());
        assert_eq!(calls, ["service restart"]);
        calls.clear();
        restart_with(
            |args| {
                calls.push(args.join(" "));
                Ok(if args[1] == "restart" { CommandOutcome::Failed } else { CommandOutcome::Success })
            },
            || Ok(String::new()),
        )
        .unwrap();
        assert_eq!(calls, ["service restart", "service stop", "service start"]);
    }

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
        let result = restart_with(
            |args| {
                calls.push(args.join(" "));
                Ok(CommandOutcome::Success)
            },
            || Ok("not JSON".into()),
        );
        assert_eq!(result, Ok("Personal OpenCode restarted".into()));
        assert_eq!(calls, ["service restart"]);
    }

    #[test]
    fn restart_ignores_stop_errors_and_reports_a_failed_probe() {
        let mut calls = Vec::new();
        let result = restart_with(
            |args| {
                calls.push(args.join(" "));
                Ok(if args[1] == "start" { CommandOutcome::Success } else { CommandOutcome::Failed })
            },
            || Err("probe failed".into()),
        );
        assert_eq!(result, Err("Personal OpenCode restarted but does not answer: probe failed".into()));
        assert_eq!(calls, ["service restart", "service stop", "service start"]);
    }

    #[test]
    fn failed_start_is_reported_without_probing() {
        let result = restart_with(|_| Ok(CommandOutcome::Failed), || panic!("must not probe after a failed start"));
        assert_eq!(result, Err("Personal OpenCode did not start.".into()));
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
    fn opencode_discovery_skips_relative_paths_and_validates_explicit_overrides() {
        let cwd = env::current_dir().unwrap();
        let fixture = tempfile::tempdir_in(&cwd).unwrap();
        let absolute = fixture.path().join("absolute");
        let relative = fixture.path().strip_prefix(&cwd).unwrap();
        fs::create_dir(&absolute).unwrap();
        let dirs = env::join_paths([relative, &absolute]).unwrap();
        let exe = if cfg!(windows) { "opencode.exe" } else { "opencode" };
        let relative_exe = relative.join(exe);
        let absolute_exe = absolute.join(exe);
        fs::write(&relative_exe, b"relative fixture").unwrap();
        fs::write(&absolute_exe, b"absolute fixture").unwrap();
        let paths = LocalPaths::for_home(fixture.path(), fixture.path());
        let find = |explicit: Option<&OsStr>| select_opencode_program(&paths, explicit, Some(&dirs));
        assert_eq!(find(None).unwrap(), absolute_exe);
        assert_eq!(find(Some(absolute_exe.as_os_str())).unwrap(), absolute_exe);
        for invalid in [relative_exe, absolute.clone(), absolute.join("missing.exe")] {
            assert!(find(Some(invalid.as_os_str())).unwrap_err().contains("OPENCODE_EXE must be the absolute path"));
        }
    }
}
