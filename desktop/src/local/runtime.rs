use super::paths::{registered_server, LocalPaths, BRIDGE_BIN};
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

/// The Antigravity model catalog, or None when the CLI is missing.
pub fn antigravity_models(paths: &LocalPaths) -> Result<Option<Vec<(String, String)>>, String> {
    let name = if cfg!(windows) { "agy.exe" } else { "agy" };
    let path = env::var_os("PATH");
    let directories = || path.iter().flat_map(env::split_paths);
    let executable = if let Some(override_path) = env::var_os("AGY_EXE").filter(|p| !p.is_empty()) {
        let explicit = PathBuf::from(override_path);
        std::iter::once(explicit.clone()).chain(directories().map(|dir| dir.join(&explicit))).find(|p| p.is_file())
    } else {
        directories()
            .map(|dir| dir.join(name))
            .chain(cfg!(windows).then(|| paths.local_appdata().join("agy/bin").join(name)))
            .find(|p| p.is_file())
    };
    let Some(executable) = executable else { return Ok(None) };
    let executable = fs::canonicalize(executable).map_err(|_| "Antigravity CLI could not be opened.")?;
    let output = opencode_cli::run(Command::new(executable), &["models"], Duration::from_secs(5))
        .map_err(|_| "Antigravity could not list models. Enter a model ID or leave it blank.".to_owned())?;
    Ok(Some(parse_antigravity_models(&output)))
}

#[cfg(test)]
#[test]
fn antigravity_models_parse_ids_and_labels() {
    assert_eq!(parse_antigravity_models("warning\ngemini-4-hydrogen-high\tGemini 4 Hydrogen (High)\r\ninvalid/id\tNo\nmodel:preview\tPreview\n"),
        vec![("gemini-4-hydrogen-high".into(), "Gemini 4 Hydrogen (High)".into()), ("model:preview".into(), "Preview".into())]);
}

fn parse_antigravity_models(output: &str) -> Vec<(String, String)> {
    output.lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(id, label)| super::workers::valid_cli_model(id) && !label.trim().is_empty())
        .map(|(id, label)| (id.into(), label.trim().into()))
        .collect()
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
    pub accounts: Result<(usize, usize), String>,
    pub prerequisites: Result<Vec<super::PrerequisiteStatus>, String>,
    pub unmigrated: Option<PathBuf>,
}

impl BridgeStatus {
    pub fn setup_label(&self) -> &'static str {
        if !self.installed {
            "Install bridge"
        } else {
            "Run bundled setup"
        }
    }
}

pub const BUNDLED_BRIDGE_VERSION: &str = env!("WORKERS_BRIDGE_VERSION");

fn parse_bridge_version(output: &str) -> Option<String> {
    for token in output.split_whitespace() {
        let token = token.trim_start_matches('v');
        let mut parts = token.split('.');
        let major = parts.next().filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        let minor = parts.next().filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        let patch = parts.next().filter(|p| {
            let head = p.split(['-', '+']).next().unwrap_or("");
            !head.is_empty() && head.bytes().all(|b| b.is_ascii_digit())
        });
        if major.is_some() && minor.is_some() && patch.is_some() {
            return Some(token.to_string());
        }
    }
    None
}

fn bridge_exe_version(exe: &Path) -> Option<String> {
    parse_bridge_version(&bridge_info(exe, "--version")?)
}

fn bridge_info(exe: &Path, flag: &str) -> Option<String> {
    let mut cmd = Command::new(exe);
    cmd.arg(flag)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut child = cmd.spawn().ok()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let output = child.wait_with_output().ok()?;
                return Some(String::from_utf8_lossy(&output.stdout).into_owned());
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(15));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

pub fn configure_opencode_mcp(
    draft: &mut super::LocalDraft,
    enabled: bool,
    alias: &str,
) -> Result<(), String> {
    let paths = draft.paths();
    let base = paths
        .opencode
        .parent()
        .ok_or("Missing OpenCode directory.")?
        .join("worker-bridge");
    let home = paths.home();
    let standard = home.join(".config/opencode");
    let workers = home.join(".config/claude-workers");
    if enabled && (paths.opencode.parent() != Some(standard.as_path())
        || !matches!(paths.opencode.file_name().and_then(|s| s.to_str()), Some("opencode.json" | "opencode.jsonc"))
        || paths.settings_dir != workers || paths.workers != workers.join("workers.json")
        || paths.legacy_workers != home.join(".claude/claude-workers.json")) {
        return Err("OpenCode MCP setup requires the standard OpenCode and Workers configuration paths.".into());
    }
    let mut candidates = Vec::new();
    // Only probe the known per-user installation, never an executable beside an
    // arbitrary OPENCODE_GUI_CONFIG override.
    let local = super::paths::home_path().join(".config/opencode/worker-bridge");
    if base == local {
        candidates.push(local.join(BRIDGE_BIN));
    }
    let bundled = bundled_bridge_exe();
    if let Some(exe) = &bundled {
        candidates.insert(0, exe.with_file_name("opencode-v1").join(BRIDGE_BIN));
    }
    let entry = &draft.opencode()["mcp"]["servers"]["cliworkers"];
    if let Some(exe) = entry["command"][0].as_str().map(PathBuf::from) {
        if candidates.contains(&exe) {
            candidates.retain(|path| path != &exe);
            candidates.insert(0, exe);
        } else if bundled.as_ref() != Some(&exe) {
            return Err("The cliworkers server uses a custom executable. It was left unchanged.".into());
        }
        // Earlier drafts registered the main bundled executable. Allow
        // removing or migrating the exact managed entry, never launching it.
    }
    let exe = if enabled {
        Some(
            candidates
                .iter()
                .find(|p| {
                    p.is_absolute()
                        && p.is_file()
                        && bridge_info(p, "--help").is_some_and(|s| s.contains("--opencode-mcp"))
                })
                .ok_or("Install a Workers bridge with --opencode-mcp support first.")?,
        )
    } else {
        None
    };
    let mut config = draft.opencode().clone();
    edit_mcp(
        &mut config,
        exe.map(PathBuf::as_path),
        alias,
        &base.join("state"),
    )?;
    *draft.opencode_mut() = config;
    Ok(())
}

fn edit_mcp(
    config: &mut Value,
    exe: Option<&Path>,
    alias: &str,
    state: &Path,
) -> Result<(), String> {
    use serde_json::json;
    if !config.is_object() || config["mcp"].get("cliworkers").is_some() {
        return Err("Check the OpenCode configuration for an existing legacy cliworkers server.".into());
    }
    for section in [config.get("mcp"), config["mcp"].get("servers")]
        .into_iter()
        .flatten()
    {
        if !section.is_object() {
            return Err("The OpenCode MCP configuration is not an object.".into());
        }
    }
    let current = config["mcp"]["servers"].get("cliworkers");
    let legacy = |command: Value| json!({"type":"local","protocol":"legacy","command":command,"environment":{"WORKERS_STATE_DIR":state}});
    let server = |command: Value| {
        let mut entry = legacy(command);
        if let Some(dir) = state.parent().and_then(Path::parent) {
            if let Some(config) = dir.parent() {
                entry["environment"]["OPENCODE_CONFIG_DIR"] = json!(dir);
                entry["environment"]["WORKERS_HOME"] = json!(config.join("claude-workers"));
                entry["environment"]["WORKERS_FILE"] = json!(config.join("claude-workers/workers.json"));
            }
        }
        entry
    };
    if let Some(old) = current {
        if (old != &server(old["command"].clone()) && old != &legacy(old["command"].clone()))
            || old["command"][1] != "--opencode-mcp"
            || !old["command"]
                .as_array()
                .is_some_and(|a| (2..=3).contains(&a.len()) && a.iter().all(Value::is_string))
        {
            return Err("A custom cliworkers entry already exists. It was left unchanged.".into());
        }
    }
    if let Some(exe) = exe {
        let mut args = vec![json!(exe), json!("--opencode-mcp")];
        if !alias.is_empty() {
            if !["cc-", "codex-", "agy-"]
                .iter()
                .any(|p| alias.starts_with(p) && alias.len() > p.len())
                || alias.contains(char::is_whitespace)
            {
                return Err("Use a cc-, codex- or agy- worker alias without spaces.".into());
            }
            args.push(json!(alias));
        }
        config["mcp"]["servers"]["cliworkers"] = server(json!(args));
    } else if current.is_some() {
        config["mcp"]["servers"]
            .as_object_mut()
            .unwrap()
            .remove("cliworkers");
    }
    Ok(())
}

#[test]
fn opencode_mcp_round_trip_preserves_native_config() {
    use serde_json::json;
    let original = json!({"agents":{"local":{}},"providers":{"native":{}},"mcp":{"servers":{"other":{"type":"local"}}}});
    let mut cfg = original.clone();
    let exe = Some(Path::new(BRIDGE_BIN));
    let state = Path::new("sample-home/.config/opencode/worker-bridge/state");
    assert!(edit_mcp(&mut cfg, exe, "native", state).is_err());
    edit_mcp(&mut cfg, exe, "codex-fast", state).unwrap();
    let environment = &cfg["mcp"]["servers"]["cliworkers"]["environment"];
    assert_eq!(environment["WORKERS_STATE_DIR"], json!(state));
    let config = Path::new("sample-home/.config");
    assert_eq!(environment["OPENCODE_CONFIG_DIR"], json!(Path::new("sample-home/.config/opencode")));
    assert_eq!(environment["WORKERS_FILE"], json!(config.join("claude-workers/workers.json")));
    assert_eq!(environment["WORKERS_HOME"], json!(config.join("claude-workers")));
    assert_eq!(
        cfg["mcp"]["servers"]["cliworkers"]["command"],
        json!([BRIDGE_BIN, "--opencode-mcp", "codex-fast"])
    );
    edit_mcp(&mut cfg, None, "", state).unwrap();
    assert_eq!(cfg, original);
    cfg["mcp"]["servers"]["cliworkers"] = json!({"type":"remote"});
    let custom = cfg.clone();
    assert!(edit_mcp(&mut cfg, None, "", state).is_err());
    assert!(edit_mcp(&mut cfg, exe, "", state).is_err());
    assert_eq!(cfg, custom);
    let mut fresh = json!({});
    edit_mcp(&mut fresh,exe,"",state).unwrap();
    let schema = super::ConfigSchema::bundled().unwrap();
    let issues = schema.validate_edit(&json!({}),&fresh);
    assert!(issues.is_empty(),"{issues:?}");
    let mut legacy = json!({"mcp":{"cliworkers":{"type":"local"}}});
    assert!(edit_mcp(&mut legacy,exe,"",state).is_err());
}

fn bundled_bridge_exe() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?.with_file_name("bridge").join(BRIDGE_BIN);
    exe.is_file().then_some(exe)
}

fn bridge_status_with(
    paths: &LocalPaths,
    bundled_exe: Option<PathBuf>,
    prerequisites: Result<Vec<super::PrerequisiteStatus>, String>,
) -> BridgeStatus {
    let default = bundled_exe.unwrap_or_else(|| paths.default_bridge_exe());
    let code = registered_server(&paths.claude_code_config).filter(|path| path.is_file());
    let desktop = registered_server(&paths.claude_desktop_config).filter(|path| path.is_file());
    let server = code.as_ref().or(desktop.as_ref()).unwrap_or(&default);
    let accounts = workers_core::registration::targets(paths.home(), paths.workers.clone(), Some(paths.claude_desktop_config.clone()))
        .map(|files| {
            let mut total = 0;
            let mut ready = 0;
            for file in files {
                if file == paths.claude_desktop_config { continue; }
                total += 1;
                if registered_server(&file).is_some_and(|exe| exe.is_file() && workers_core::registration::same_path(&exe, server)) {
                    ready += 1;
                }
            }
            (ready, total)
        });
    let installed = server.is_absolute() && server.is_file();
    let version = installed.then(|| bridge_exe_version(server)).flatten();
    let dir = server.parent().unwrap_or_else(|| Path::new("")).to_owned();
    BridgeStatus {
        git_checkout: dir.join(".git").exists(),
        dir,
        installed,
        version,
        bundled_version: Some(BUNDLED_BRIDGE_VERSION.to_string()),
        claude_code: code.is_some(),
        claude_desktop: desktop.as_ref().is_some_and(|exe| workers_core::registration::same_path(exe, server)),
        accounts,
        prerequisites,
        unmigrated: paths.unmigrated(),
    }
}

/// Reads the installed bridge and registrations from disk.
pub fn bridge_status(paths: &LocalPaths) -> BridgeStatus {
    bridge_status_with(paths, bundled_bridge_exe(), super::prerequisites::prerequisite_status())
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

fn bridge_executable(
    paths: &LocalPaths,
    bundled: Option<PathBuf>,
    explicit: Option<&OsStr>,
) -> Result<PathBuf, String> {
    if let Some(explicit) = explicit.filter(|s| !s.is_empty()) {
        let path = PathBuf::from(explicit);
        return (path.is_absolute() && path.is_file())
            .then_some(path)
            .ok_or_else(|| "WORKERS_BRIDGE_BIN must be the absolute path to an existing workers-bridge binary.".into());
    }
    let candidates = [
        registered_server(&paths.claude_code_config),
        registered_server(&paths.claude_desktop_config),
        bundled,
        Some(paths.default_bridge_exe()),
    ];
    candidates
        .into_iter()
        .flatten()
        .find(|p| p.is_absolute() && p.is_file())
        .ok_or_else(|| "Install the Claude Workers bridge to manage worker sign-ins.".into())
}

fn worker_helper_with(
    paths: &LocalPaths,
    bundled: Option<PathBuf>,
    explicit: Option<&OsStr>,
    opencode: PathBuf,
) -> Result<Command, String> {
    super::paths::check_migrated(paths)?;
    let exe = bridge_executable(paths, bundled, explicit)?;
    let mut cmd = Command::new(exe);
    cmd.arg("auth");
    cmd.env("OPENCODE_EXE", opencode);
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

fn worker_helper(paths: &LocalPaths) -> Result<Command, String> {
    worker_helper_with(
        paths,
        bundled_bridge_exe(),
        env::var_os("WORKERS_BRIDGE_BIN").as_deref(),
        opencode_executable(paths)?,
    )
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

/// Calls `workers-bridge auth status` for the providers used by the saved workers.
pub fn worker_auth_status(paths: &LocalPaths) -> Result<WorkerAuthStatus, String> {
    let mut cmd = worker_helper(paths)?;
    cmd.arg("status").stdin(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let out = cmd.output().map_err(|_| "Could not start the worker sign-in helper.")?;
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

/// Enters a key through `workers-bridge auth key <provider>` on stdin.
pub fn worker_auth_key(paths: &LocalPaths, provider: &str, key: Zeroizing<String>) -> Result<(), String> {
    if !super::workers::valid_worker_name(provider) || key.is_empty() || key.len() > 65536 {
        return Err("Invalid provider or key.".into());
    }
    let mut cmd = worker_helper(paths)?;
    cmd.args(["key", provider]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut child = cmd.spawn().map_err(|_| "Could not start worker key entry.")?;
    let sent = child.stdin.take().expect("piped stdin").write_all(key.as_bytes());
    drop(key);
    if !child.wait().is_ok_and(|s| s.success()) || sent.is_err() {
        return Err("OpenCode could not save the worker key.".into());
    }
    Ok(())
}

/// Opens a terminal for interactive sign-in or sign-out via `workers-bridge auth`.
pub fn worker_auth_terminal(paths: &LocalPaths, action: WorkerAuthAction, provider: &str) -> Result<(), String> {
    if !super::workers::valid_worker_name(provider) {
        return Err("Invalid worker sign-in action.".into());
    }
    let action = match action {
        WorkerAuthAction::Login => "login",
        WorkerAuthAction::Logout => "logout",
    };
    let cmd = worker_helper(paths)?;
    let exe = cmd.get_program();
    #[cfg(windows)]
    {
        let mut ps = Command::new("powershell");
        for (name, value) in cmd.get_envs() {
            if let Some(value) = value {
                ps.env(name, value);
            }
        }
        ps.env("STUDIO_BRIDGE_EXE", exe)
            .env("STUDIO_AUTH_ACTION", action)
            .env("STUDIO_AUTH_PROVIDER", provider)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$ErrorActionPreference='Stop'; Start-Process -FilePath $env:STUDIO_BRIDGE_EXE -ArgumentList @('auth', $env:STUDIO_AUTH_ACTION, $env:STUDIO_AUTH_PROVIDER)",
            ])
            .status()
            .map_err(|_| "Could not open a worker sign-in terminal.")?
            .success()
            .then_some(())
            .ok_or_else(|| "Could not open a worker sign-in terminal.".into())
    }
    #[cfg(not(windows))]
    {
        Err(format!("In a terminal run: \"{}\" auth {action} {provider}", Path::new(exe).display()))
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

    #[test]
    fn bridge_version_parser_extracts_semver_and_rejects_noise() {
        assert_eq!(parse_bridge_version("workers-bridge 4.5.1\n").as_deref(), Some("4.5.1"));
        assert_eq!(parse_bridge_version("v4.6.0-rc.1").as_deref(), Some("4.6.0-rc.1"));
        assert_eq!(parse_bridge_version("no version here"), None);
        assert_eq!(parse_bridge_version("1.2"), None);
        assert!(!BUNDLED_BRIDGE_VERSION.is_empty());
        assert!(parse_bridge_version(BUNDLED_BRIDGE_VERSION).is_some());
    }

    /// Stands in for a bridge that reports no version. The status starts it, and Windows shows a
    /// message box ("Unsupported 16-Bit Application") for a file that is no program, so there it
    /// is a copy of a real one that rejects `--version`.
    fn write_program_without_version(path: &Path) {
        #[cfg(windows)]
        fs::copy(PathBuf::from(env::var_os("SystemRoot").unwrap()).join("System32").join("where.exe"), path).unwrap();
        #[cfg(not(windows))]
        fs::write(path, b"stub").unwrap();
    }

    #[test]
    fn bridge_status_and_auth_helper_discover_rust_bridge_without_node() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let bundled_dir = dir.path().join("app").join("bridge");
        let reg_dir = dir.path().join("registered");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&bundled_dir).unwrap();
        fs::create_dir_all(&reg_dir).unwrap();

        let bundled_exe = bundled_dir.join(BRIDGE_BIN);
        let reg_exe = reg_dir.join(BRIDGE_BIN);
        write_program_without_version(&bundled_exe);
        write_program_without_version(&reg_exe);

        let paths = LocalPaths::for_home(&home, &home);

        // Legacy Node registration is ignored; status falls back to the bundled Rust bridge.
        fs::write(
            &paths.claude_code_config,
            serde_json::json!({
                "mcpServers": {
                    "workers": { "command": "node", "args": [home.join("server.mjs")] }
                }
            })
            .to_string(),
        )
        .unwrap();
        let legacy_status = bridge_status_with(&paths, Some(bundled_exe.clone()), Ok(Vec::new()));
        assert!(legacy_status.installed);
        assert!(!legacy_status.claude_code);
        assert!(!legacy_status.claude_desktop);
        assert_eq!(legacy_status.dir, bundled_dir);
        assert_eq!(legacy_status.version, None);
        assert_eq!(legacy_status.bundled_version.as_deref(), Some(BUNDLED_BRIDGE_VERSION));

        // Registered Rust bridge takes precedence over bundled copy.
        fs::write(
            &paths.claude_code_config,
            serde_json::json!({
                "mcpServers": {
                    "workers": { "type": "stdio", "command": reg_exe, "args": [] }
                }
            })
            .to_string(),
        )
        .unwrap();
        let status = bridge_status_with(&paths, Some(bundled_exe.clone()), Ok(Vec::new()));
        assert!(status.installed);
        assert!(status.claude_code);
        assert!(!status.claude_desktop);
        assert_eq!(status.dir, reg_dir);
        assert_eq!(status.accounts, Ok((1, 1)));
        let second = home.join("secondary");
        fs::create_dir_all(&second).unwrap();
        fs::create_dir_all(&paths.settings_dir).unwrap();
        fs::write(&paths.workers, serde_json::json!({"claudeAccounts":[second]}).to_string()).unwrap();
        assert_eq!(bridge_status_with(&paths, Some(bundled_exe.clone()), Ok(vec![])).accounts, Ok((1, 2)));

        // worker_helper_with invokes workers-bridge auth directly (never node) with profile paths.
        fs::create_dir_all(&paths.settings_dir).unwrap();
        let source_cfg = dir.path().join("personal-oc");
        let worker_cfg = dir.path().join("worker-oc");
        let workers_file = paths.settings_dir.join("workers.json");
        fs::write(
            paths.settings_dir.join("job-service.json"),
            serde_json::json!({
                "version": 1,
                "sourceConfig": source_cfg,
                "env": { "OPENCODE_CONFIG_DIR": worker_cfg },
                "workers": workers_file,
            })
            .to_string(),
        )
        .unwrap();
        let fake_oc = dir.path().join("opencode");
        let cmd = worker_helper_with(&paths, Some(bundled_exe.clone()), None, fake_oc.clone()).unwrap();
        assert_eq!(cmd.get_program(), reg_exe.as_os_str());
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), vec![OsStr::new("auth")]);
        assert!(cmd.get_envs().any(|(k, v)| k == "OPENCODE_EXE" && v == Some(fake_oc.as_os_str())));
        assert!(cmd.get_envs().any(|(k, v)| k == "WORKERS_FILE" && v == Some(workers_file.as_os_str())));

        // Explicit WORKERS_BRIDGE_BIN override wins and rejects missing/relative paths.
        let cmd_override =
            worker_helper_with(&paths, None, Some(bundled_exe.as_os_str()), fake_oc.clone()).unwrap();
        assert_eq!(cmd_override.get_program(), bundled_exe.as_os_str());
        assert!(bridge_executable(&paths, None, Some(OsStr::new("relative-bridge"))).is_err());

        // Executable version probe reads `workers-bridge X.Y.Z` without Node.
        #[cfg(windows)]
        let version_probe = {
            let p = dir.path().join("probe-bridge.cmd");
            fs::write(&p, "@echo off\r\nif \"%~1\"==\"--version\" echo workers-bridge 4.5.1\r\n").unwrap();
            p
        };
        #[cfg(not(windows))]
        let version_probe = {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.path().join("probe-bridge.sh");
            fs::write(&p, "#!/bin/sh\necho workers-bridge 4.5.1\n").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        assert_eq!(bridge_exe_version(&version_probe).as_deref(), Some("4.5.1"));
    }
}
