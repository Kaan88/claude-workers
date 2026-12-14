use serde_json::{json, Map, Value};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};
use workers_core::{
    jsonc::{decode_jsonc, patch_jsonc},
    paths::{home_path, opencode_config_path},
};

const SERVER_NAME: &str = "workers";
const DEFAULT_AGENT_MODEL: &str = "deepseek/deepseek-flash#high";

const INSTALL_HELP: &str = "\
Usage: workers-bridge install [--register-only] [--skip-smoke] [--signin] [--exe <path>]

Registers the Claude Workers MCP bridge in Claude Code (every configured account)
and Claude Desktop, replacing any earlier Node.js registration while preserving
existing environment variables.

Options:
  --register-only  Update MCP registrations only (leave OpenCode and Claude settings untouched)
  --skip-smoke     Skip any post-install check
  --signin         Accepted for setup script compatibility
  --exe <path>     Register a specific workers-bridge binary instead of the running executable";

const UNINSTALL_HELP: &str = "\
Usage: workers-bridge uninstall

Removes the Claude Workers MCP registration from Claude Code (every configured
account) and Claude Desktop. Leaves workers.json and user settings intact.";

struct InstallOptions {
    register_only: bool,
    exe_override: Option<PathBuf>,
    show_help: bool,
}

fn parse_install_args(args: &[String]) -> Result<InstallOptions, String> {
    let mut opts = InstallOptions {
        register_only: false,
        exe_override: None,
        show_help: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" | "help" => {
                opts.show_help = true;
                return Ok(opts);
            }
            "--register-only" => opts.register_only = true,
            "--skip-smoke" | "--signin" => {}
            "--exe" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err("Supply an absolute path for --exe.".into());
                };
                opts.exe_override = Some(PathBuf::from(val));
            }
            other if other.starts_with("--exe=") => {
                let val = &other["--exe=".len()..];
                if val.is_empty() {
                    return Err("Supply an absolute path for --exe.".into());
                }
                opts.exe_override = Some(PathBuf::from(val));
            }
            other => {
                return Err(format!("Unknown install option {other}.\n\n{INSTALL_HELP}"));
            }
        }
        i += 1;
    }
    Ok(opts)
}

fn parse_uninstall_args(args: &[String]) -> Result<bool, String> {
    if let Some(arg) = args.first() {
        match arg.as_str() {
            "-h" | "--help" | "help" => return Ok(true),
            other => {
                return Err(format!(
                    "Unknown uninstall option {other}.\n\n{UNINSTALL_HELP}"
                ));
            }
        }
    }
    Ok(false)
}

#[derive(Clone, Debug)]
struct InstallEnv {
    home: PathBuf,
    appdata: PathBuf,
    local_appdata: PathBuf,
    program_files: PathBuf,
    path_var: OsString,
    persistent_path: Option<OsString>,
    opencode_exe: Option<String>,
    claude_exe: Option<String>,
    workers_home: Option<PathBuf>,
    workers_file: Option<PathBuf>,
    opencode_gui_config: Option<PathBuf>,
    stamp: String,
}

impl InstallEnv {
    fn from_process() -> Self {
        let var_path = |k: &str| env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        let var_str = |k: &str| env::var(k).ok().filter(|s| !s.is_empty());
        Self {
            home: home_path(),
            appdata: var_path("APPDATA").unwrap_or_default(),
            local_appdata: var_path("LOCALAPPDATA").unwrap_or_default(),
            program_files: var_path("ProgramFiles").unwrap_or_default(),
            path_var: env::var_os("PATH").unwrap_or_default(),
            persistent_path: env::var_os("WORKERS_SETUP_PERSISTENT_PATH"),
            opencode_exe: var_str("OPENCODE_EXE"),
            claude_exe: var_str("CLAUDE_EXE"),
            workers_home: var_path("WORKERS_HOME"),
            workers_file: var_path("WORKERS_FILE"),
            opencode_gui_config: var_path("OPENCODE_GUI_CONFIG"),
            stamp: timestamp_stamp(),
        }
    }

    fn settings_dir(&self) -> PathBuf {
        self.workers_home
            .clone()
            .unwrap_or_else(|| self.home.join(".config").join("claude-workers"))
    }

    fn workers_file(&self) -> PathBuf {
        self.workers_file
            .clone()
            .unwrap_or_else(|| self.settings_dir().join("workers.json"))
    }

    fn standard_claude_dir(&self) -> PathBuf {
        self.home.join(".claude")
    }

    fn desktop_config(&self) -> Option<PathBuf> {
        if cfg!(windows) {
            (!self.appdata.as_os_str().is_empty()).then(|| {
                self.appdata
                    .join("Claude")
                    .join("claude_desktop_config.json")
            })
        } else if cfg!(target_os = "macos") {
            Some(
                self.home
                    .join("Library")
                    .join("Application Support")
                    .join("Claude")
                    .join("claude_desktop_config.json"),
            )
        } else {
            Some(
                self.home
                    .join(".config")
                    .join("Claude")
                    .join("claude_desktop_config.json"),
            )
        }
    }
}

fn timestamp_stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("{secs}-{}", std::process::id())
}

fn strip_verbatim(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

fn clean_path(path: &Path) -> PathBuf {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    strip_verbatim(&resolved)
}

fn same_path(a: &Path, b: &Path) -> bool {
    let na = strip_verbatim(a).to_string_lossy().replace('\\', "/");
    let nb = strip_verbatim(b).to_string_lossy().replace('\\', "/");
    let na = na.trim_end_matches('/');
    let nb = nb.trim_end_matches('/');
    if cfg!(windows) {
        na.eq_ignore_ascii_case(nb)
    } else {
        na == nb
    }
}

fn claude_json_of(dir: &Path, standard: &Path) -> PathBuf {
    if same_path(dir, standard) {
        standard.parent().unwrap_or(standard).join(".claude.json")
    } else {
        dir.join(".claude.json")
    }
}

fn read_json_object(file: &Path) -> Option<Value> {
    let text = fs::read_to_string(file).ok()?;
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let val: Value = serde_json::from_str(trimmed).ok()?;
    val.is_object().then_some(val)
}

fn account_folders(standard: &Path, workers_files: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = vec![standard.to_path_buf()];
    for file in workers_files {
        let Some(doc) = read_json_object(file) else {
            continue;
        };
        let Some(listed) = doc.get("claudeAccounts").and_then(Value::as_array) else {
            continue;
        };
        for item in listed {
            if let Some(dir) = item.as_str().filter(|s| !s.is_empty()) {
                let candidate = PathBuf::from(dir);
                if !out.iter().any(|existing| same_path(existing, &candidate)) {
                    out.push(candidate);
                }
            }
        }
    }
    out
}

fn opencode_in_dirs(dirs: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    let exe = if cfg!(windows) {
        "opencode.exe"
    } else {
        "opencode"
    };
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let real = dir
            .join("node_modules")
            .join("@opencode")
            .join("cli")
            .join("bin")
            .join(exe);
        if real.is_file() {
            return Some(real);
        }
        let direct = dir.join(exe);
        if direct.is_file() {
            return Some(direct);
        }
    }
    None
}

fn find_opencode(ctx: &InstallEnv) -> Option<PathBuf> {
    if let Some(ref explicit) = ctx.opencode_exe {
        return Some(PathBuf::from(explicit));
    }
    if let Some(found) = opencode_in_dirs(env::split_paths(&ctx.path_var)) {
        return Some(found);
    }
    let exe = if cfg!(windows) {
        "opencode.exe"
    } else {
        "opencode"
    };
    let mut extra = Vec::new();
    if !ctx.local_appdata.as_os_str().is_empty() {
        extra.push(ctx.local_appdata.join("Programs").join("opencode"));
        extra.push(ctx.local_appdata.join("Programs").join("OpenCode"));
        extra.push(ctx.local_appdata.join("opencode").join("bin"));
    }
    extra.push(ctx.home.join(".opencode").join("bin"));
    extra.push(ctx.home.join(".local").join("bin"));
    if !ctx.appdata.as_os_str().is_empty() {
        extra.push(
            ctx.appdata
                .join("npm")
                .join("node_modules")
                .join("@opencode")
                .join("cli")
                .join("bin"),
        );
    }
    if !ctx.program_files.as_os_str().is_empty() {
        extra.push(ctx.program_files.join("OpenCode"));
    }
    extra.into_iter().map(|d| d.join(exe)).find(|p| p.is_file())
}

fn opencode_env(ctx: &InstallEnv) -> (Option<PathBuf>, BTreeMap<String, String>) {
    let opencode = find_opencode(ctx);
    let on_path = match &opencode {
        Some(found) if ctx.opencode_exe.is_none() => match &ctx.persistent_path {
            Some(persistent) => {
                opencode_in_dirs(env::split_paths(persistent)).is_some_and(|p| same_path(&p, found))
            }
            None => {
                let mut dirs: Vec<PathBuf> = env::split_paths(&ctx.path_var).collect();
                dirs.push(ctx.home.join(".local").join("bin"));
                opencode_in_dirs(dirs).is_some_and(|p| same_path(&p, found))
            }
        },
        _ => false,
    };
    let mut env_map = BTreeMap::new();
    if let Some(ref found) = opencode {
        if !on_path {
            env_map.insert(
                "OPENCODE_EXE".to_string(),
                clean_path(found).to_string_lossy().into_owned(),
            );
        }
    }
    (opencode, env_map)
}

fn backup_and_replace(file: &Path, text: &str, stamp: &str, backup: bool) -> Result<(), String> {
    if backup && file.exists() {
        let mut bak_name = file.as_os_str().to_os_string();
        bak_name.push(format!(".bak-{stamp}"));
        fs::copy(file, PathBuf::from(bak_name))
            .map_err(|e| format!("Could not back up {}: {e}", file.display()))?;
    }
    let mut tmp_name = file.as_os_str().to_os_string();
    tmp_name.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp_name);
    if fs::write(&tmp, text).is_ok() && fs::rename(&tmp, file).is_ok() {
        return Ok(());
    }
    let _ = fs::remove_file(&tmp);
    fs::write(file, text).map_err(|e| format!("Could not write {}: {e}", file.display()))
}

enum RegisterOutcome {
    Missing,
    Unchanged,
    Updated { backed_up: bool },
    Error(String),
}

fn register_file(
    file: &Path,
    exe_str: &str,
    server_env: &BTreeMap<String, String>,
    stamp: &str,
    is_desktop: bool,
) -> RegisterOutcome {
    let fresh = is_desktop && !file.exists() && file.parent().is_some_and(Path::is_dir);
    if !fresh && !file.exists() {
        return RegisterOutcome::Missing;
    }
    let text = if fresh {
        "{}\n".to_string()
    } else {
        match fs::read_to_string(file) {
            Ok(s) => s,
            Err(e) => return RegisterOutcome::Error(e.to_string()),
        }
    };
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut doc: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(e) => return RegisterOutcome::Error(e.to_string()),
    };
    let Some(root) = doc.as_object_mut() else {
        return RegisterOutcome::Error("not a JSON object".into());
    };
    let before = serde_json::to_string(root).unwrap_or_default();

    if !root.get("mcpServers").is_some_and(Value::is_object) {
        root.insert("mcpServers".into(), Value::Object(Map::new()));
    }
    let servers = root
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .expect("mcpServers object");

    let cur = servers.get(SERVER_NAME).and_then(Value::as_object).cloned();
    let mut next_env = Map::new();
    if let Some(existing_env) = cur
        .as_ref()
        .and_then(|c| c.get("env"))
        .and_then(Value::as_object)
    {
        for (k, v) in existing_env {
            next_env.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in server_env {
        next_env.insert(k.clone(), Value::String(v.clone()));
    }

    let mut entry = Map::new();
    if !is_desktop {
        entry.insert("type".into(), Value::String("stdio".into()));
    }
    if let Some(existing) = cur {
        for (k, v) in existing {
            entry.insert(k, v);
        }
    }
    entry.insert("command".into(), Value::String(exe_str.to_string()));
    entry.insert("args".into(), Value::Array(Vec::new()));
    entry.insert("env".into(), Value::Object(next_env));

    servers.insert(SERVER_NAME.into(), Value::Object(entry));

    let after = serde_json::to_string(root).unwrap_or_default();
    if !fresh && before == after {
        return RegisterOutcome::Unchanged;
    }

    let mut rendered = match serde_json::to_string_pretty(&doc) {
        Ok(s) => s,
        Err(e) => return RegisterOutcome::Error(e.to_string()),
    };
    if fresh || text.ends_with('\n') {
        rendered.push('\n');
    }
    if let Err(e) = backup_and_replace(file, &rendered, stamp, !fresh) {
        return RegisterOutcome::Error(e);
    }
    RegisterOutcome::Updated { backed_up: !fresh }
}

fn is_workers_bridge_entry(entry: &Value) -> bool {
    let Some(obj) = entry.as_object() else {
        return false;
    };
    if let Some(cmd) = obj.get("command").and_then(Value::as_str) {
        if Path::new(cmd).file_name().is_some_and(|f| {
            let name = f.to_string_lossy();
            name.eq_ignore_ascii_case("workers-bridge")
                || name.eq_ignore_ascii_case("workers-bridge.exe")
        }) {
            return true;
        }
    }
    if let Some(args) = obj.get("args").and_then(Value::as_array) {
        if args.iter().filter_map(Value::as_str).any(|a| {
            Path::new(a)
                .file_name()
                .is_some_and(|f| f.to_string_lossy().eq_ignore_ascii_case("server.mjs"))
        }) {
            return true;
        }
    }
    false
}

enum UninstallOutcome {
    Missing,
    Unchanged,
    SkippedOther,
    Removed,
    Error(String),
}

fn uninstall_file(file: &Path, stamp: &str) -> UninstallOutcome {
    if !file.exists() {
        return UninstallOutcome::Missing;
    }
    let text = match fs::read_to_string(file) {
        Ok(s) => s,
        Err(e) => return UninstallOutcome::Error(e.to_string()),
    };
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut doc: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(e) => return UninstallOutcome::Error(e.to_string()),
    };
    let Some(servers) = doc
        .as_object_mut()
        .and_then(|root| root.get_mut("mcpServers"))
        .and_then(Value::as_object_mut)
    else {
        return UninstallOutcome::Unchanged;
    };
    let Some(entry) = servers.get(SERVER_NAME) else {
        return UninstallOutcome::Unchanged;
    };
    if !is_workers_bridge_entry(entry) {
        return UninstallOutcome::SkippedOther;
    }
    servers.shift_remove(SERVER_NAME);

    let mut rendered = match serde_json::to_string_pretty(&doc) {
        Ok(s) => s,
        Err(e) => return UninstallOutcome::Error(e.to_string()),
    };
    if text.ends_with('\n') {
        rendered.push('\n');
    }
    if let Err(e) = backup_and_replace(file, &rendered, stamp, true) {
        return UninstallOutcome::Error(e);
    }
    UninstallOutcome::Removed
}

fn find_claude_cli(ctx: &InstallEnv) -> Option<PathBuf> {
    if let Some(ref explicit) = ctx.claude_exe {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }
    let names: &[&str] = if cfg!(windows) {
        &["claude.exe", "claude.cmd", "claude.bat"]
    } else {
        &["claude"]
    };
    let mut dirs: Vec<PathBuf> = env::split_paths(&ctx.path_var).collect();
    dirs.push(ctx.home.join(".local").join("bin"));
    dirs.push(ctx.home.join(".claude").join("local"));
    for dir in dirs {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn run_claude_mcp_add(
    ctx: &InstallEnv,
    exe_str: &str,
    server_env: &BTreeMap<String, String>,
) -> Result<(), String> {
    let claude = find_claude_cli(ctx).ok_or_else(|| "Claude Code CLI not found".to_string())?;
    let mut args = vec![
        "mcp".to_string(),
        "add".to_string(),
        "--scope".to_string(),
        "user".to_string(),
    ];
    for (k, v) in server_env {
        args.push("-e".to_string());
        args.push(format!("{k}={v}"));
    }
    args.push(SERVER_NAME.to_string());
    args.push("--".to_string());
    args.push(exe_str.to_string());

    let status = Command::new(&claude)
        .args(&args)
        .status()
        .map_err(|e| format!("Failed to run {}: {e}", claude.display()))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "Claude Code CLI exited with status {}",
            status.code().unwrap_or(1)
        ))
    }
}

fn configure_claude_settings(ctx: &InstallEnv) -> Result<bool, String> {
    let settings = ctx.standard_claude_dir().join("settings.json");
    let existed = settings.exists();
    if !existed {
        if let Some(parent) = settings.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
        }
        fs::write(&settings, "{}\n")
            .map_err(|e| format!("Could not create {}: {e}", settings.display()))?;
    }
    let text = fs::read_to_string(&settings)
        .map_err(|e| format!("Could not read {}: {e}", settings.display()))?;
    let mut doc = decode_jsonc(&text)?;
    let before = serde_json::to_string(&doc).unwrap_or_default();
    if !doc.get("env").is_some_and(Value::is_object) {
        doc.as_object_mut()
            .expect("settings object")
            .insert("env".into(), Value::Object(Map::new()));
    }
    let env_obj = doc
        .get_mut("env")
        .and_then(Value::as_object_mut)
        .expect("env object");
    if !env_obj.contains_key("MCP_TOOL_TIMEOUT") {
        env_obj.insert("MCP_TOOL_TIMEOUT".into(), Value::String("1800000".into()));
    }
    let after = serde_json::to_string(&doc).unwrap_or_default();
    if before == after {
        return Ok(false);
    }
    let next = patch_jsonc(&text, &doc).unwrap_or_else(|_| {
        let mut s = serde_json::to_string_pretty(&doc).unwrap_or_default();
        s.push('\n');
        s
    });
    backup_and_replace(&settings, &next, &ctx.stamp, existed)?;
    Ok(true)
}

fn configure_opencode_agent(ctx: &InstallEnv) -> Result<bool, String> {
    let oc_config = opencode_config_path(&ctx.home, ctx.opencode_gui_config.clone());
    let existed = oc_config.exists();
    if !existed {
        if let Some(parent) = oc_config.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
        }
        fs::write(
            &oc_config,
            "{ \"$schema\": \"https://opencode.ai/config.json\" }\n",
        )
        .map_err(|e| format!("Could not create {}: {e}", oc_config.display()))?;
    }
    let text = fs::read_to_string(&oc_config)
        .map_err(|e| format!("Could not read {}: {e}", oc_config.display()))?;
    let mut doc = decode_jsonc(&text)?;
    let before = serde_json::to_string(&doc).unwrap_or_default();

    let root = doc.as_object_mut().expect("opencode config object");
    if !root.get("agents").is_some_and(Value::is_object) {
        root.insert("agents".into(), Value::Object(Map::new()));
    }
    let agents = root
        .get_mut("agents")
        .and_then(Value::as_object_mut)
        .expect("agents object");

    let mut agent = agents
        .get("deepseek-flash")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    agent.shift_remove("permissions");
    let mode = agent
        .get("mode")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("subagent")
        .to_string();
    let model = agent
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_AGENT_MODEL)
        .to_string();
    agent.insert(
        "description".into(),
        Value::String(
            "Delegates work to DeepSeek Flash with high reasoning effort. Asks before edits and shell commands."
                .into(),
        ),
    );
    agent.insert("mode".into(), Value::String(mode));
    agent.insert("model".into(), Value::String(model));
    agent.insert(
        "permissions".into(),
        json!([
            { "action": "subagent", "resource": "*", "effect": "deny" },
            { "action": "edit", "resource": "*", "effect": "ask" },
            { "action": "shell", "resource": "*", "effect": "ask" },
            { "action": "shell", "resource": "git status*", "effect": "allow" },
            { "action": "shell", "resource": "git diff*", "effect": "allow" },
            { "action": "shell", "resource": "git log*", "effect": "allow" },
            { "action": "shell", "resource": "git show*", "effect": "allow" },
            { "action": "shell", "resource": "cargo check*", "effect": "allow" },
            { "action": "shell", "resource": "cargo test*", "effect": "allow" },
            { "action": "shell", "resource": "git push*", "effect": "deny" }
        ]),
    );
    agents.insert("deepseek-flash".into(), Value::Object(agent));

    let after = serde_json::to_string(&doc).unwrap_or_default();
    if before == after {
        return Ok(false);
    }
    let next = patch_jsonc(&text, &doc).unwrap_or_else(|_| {
        let mut s = serde_json::to_string_pretty(&doc).unwrap_or_default();
        s.push('\n');
        s
    });
    backup_and_replace(&oc_config, &next, &ctx.stamp, existed)?;
    Ok(true)
}

fn collect_workers_files(ctx: &InstallEnv) -> Vec<PathBuf> {
    let mut files = vec![ctx.workers_file()];
    let standard = ctx.standard_claude_dir();
    let mut candidates = vec![claude_json_of(&standard, &standard)];
    if let Some(desktop) = ctx.desktop_config() {
        candidates.push(desktop);
    }
    for cfg_file in candidates {
        let Some(doc) = read_json_object(&cfg_file) else {
            continue;
        };
        if let Some(wf) = doc
            .get("mcpServers")
            .and_then(|m| m.get(SERVER_NAME))
            .and_then(|s| s.get("env"))
            .and_then(|e| e.get("WORKERS_FILE"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let p = PathBuf::from(wf);
            if !files.iter().any(|existing| same_path(existing, &p)) {
                files.push(p);
            }
        }
    }
    files
}

fn execute_install(ctx: &InstallEnv, opts: &InstallOptions) -> Result<(), String> {
    let exe = match &opts.exe_override {
        Some(path) => {
            if !path.is_absolute() || !path.is_file() {
                return Err(format!(
                    "--exe must name an existing absolute path: {}",
                    path.display()
                ));
            }
            clean_path(path)
        }
        None => {
            let current = env::current_exe()
                .map_err(|e| format!("Could not locate the workers-bridge executable: {e}"))?;
            clean_path(&current)
        }
    };
    let exe_str = exe.to_string_lossy().into_owned();

    let (opencode, server_env) = opencode_env(ctx);
    match opencode {
        Some(ref p) => println!("ok    OpenCode: {}", p.display()),
        None => println!(
            "WARN  OpenCode executable not found; set OPENCODE_EXE=<full path> if you use OpenCode workers"
        ),
    }

    let standard = ctx.standard_claude_dir();
    let standard_json = claude_json_of(&standard, &standard);
    let workers_files = collect_workers_files(ctx);
    let accounts = account_folders(&standard, &workers_files);

    let mut targets: Vec<(PathBuf, bool)> = accounts
        .iter()
        .map(|dir| (claude_json_of(dir, &standard), false))
        .collect();
    if let Some(desktop) = ctx.desktop_config() {
        targets.push((desktop, true));
    }

    let mut standard_registered = false;
    let mut had_error = false;
    for (file, is_desktop) in &targets {
        match register_file(file, &exe_str, &server_env, &ctx.stamp, *is_desktop) {
            RegisterOutcome::Missing => {}
            RegisterOutcome::Unchanged => {
                if same_path(file, &standard_json) {
                    standard_registered = true;
                }
                println!(
                    "ok    \"{SERVER_NAME}\" is already registered in {}",
                    file.display()
                );
            }
            RegisterOutcome::Updated { backed_up } => {
                if same_path(file, &standard_json) {
                    standard_registered = true;
                }
                if backed_up {
                    println!(
                        "ok    \"{SERVER_NAME}\" registered in {} (backup .bak-{})",
                        file.display(),
                        ctx.stamp
                    );
                } else {
                    println!("ok    \"{SERVER_NAME}\" registered in {}", file.display());
                }
            }
            RegisterOutcome::Error(err) => {
                eprintln!(
                    "WARN  {} could not be updated ({err}); register \"{SERVER_NAME}\" there by hand",
                    file.display()
                );
                if same_path(file, &standard_json) {
                    had_error = true;
                }
            }
        }
    }

    if !standard_registered {
        match run_claude_mcp_add(ctx, &exe_str, &server_env) {
            Ok(()) => {
                println!("ok    Claude Code: {SERVER_NAME} registered (user scope)");
            }
            Err(err) => {
                eprintln!(
                    "WARN  {err}; run: claude mcp add --scope user {SERVER_NAME} -- \"{exe_str}\""
                );
                had_error = true;
            }
        }
    }

    if !opts.register_only {
        match configure_opencode_agent(ctx) {
            Ok(true) => println!("ok    OpenCode agent deepseek-flash updated"),
            Ok(false) => println!("ok    OpenCode agent deepseek-flash is as it should be"),
            Err(err) => eprintln!("WARN  OpenCode configuration skipped ({err})"),
        }
        match configure_claude_settings(ctx) {
            Ok(true) => println!("ok    Claude Code settings updated (MCP_TOOL_TIMEOUT)"),
            Ok(false) => println!("ok    Claude Code settings are as it should be"),
            Err(err) => eprintln!("WARN  Claude Code settings skipped ({err})"),
        }
    }

    if had_error {
        return Err("Bridge registration did not complete for Claude Code.".into());
    }
    println!(
        "\nDone. Start a new Claude Code session (or run /mcp -> workers -> Reconnect), and reopen Claude Desktop if used."
    );
    Ok(())
}

fn execute_uninstall(ctx: &InstallEnv) {
    let standard = ctx.standard_claude_dir();
    let workers_files = collect_workers_files(ctx);
    let accounts = account_folders(&standard, &workers_files);

    let mut targets: Vec<PathBuf> = accounts
        .iter()
        .map(|dir| claude_json_of(dir, &standard))
        .collect();
    if let Some(desktop) = ctx.desktop_config() {
        targets.push(desktop);
    }

    for file in targets {
        match uninstall_file(&file, &ctx.stamp) {
            UninstallOutcome::Missing | UninstallOutcome::Unchanged => {}
            UninstallOutcome::SkippedOther => {
                println!(
                    "WARN  Left \"{SERVER_NAME}\" in {} because it does not point to workers-bridge",
                    file.display()
                );
            }
            UninstallOutcome::Removed => {
                println!(
                    "ok    Removed \"{SERVER_NAME}\" from {} (backup .bak-{})",
                    file.display(),
                    ctx.stamp
                );
            }
            UninstallOutcome::Error(err) => {
                eprintln!("WARN  Could not update {}: {err}", file.display());
            }
        }
    }
}

pub fn run_install(args: &[String]) -> i32 {
    let opts = match parse_install_args(args) {
        Ok(o) => o,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };
    if opts.show_help {
        println!("{INSTALL_HELP}");
        return 0;
    }
    let ctx = InstallEnv::from_process();
    match execute_install(&ctx, &opts) {
        Ok(()) => 0,
        Err(msg) => {
            eprintln!("{msg}");
            1
        }
    }
}

pub fn run_uninstall(args: &[String]) -> i32 {
    match parse_uninstall_args(args) {
        Ok(true) => {
            println!("{UNINSTALL_HELP}");
            return 0;
        }
        Ok(false) => {}
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    }
    let ctx = InstallEnv::from_process();
    execute_uninstall(&ctx);
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_env(root: &Path) -> InstallEnv {
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        InstallEnv {
            appdata: root.join("appdata"),
            local_appdata: root.join("localappdata"),
            program_files: root.join("programfiles"),
            home,
            path_var: OsString::new(),
            persistent_path: None,
            opencode_exe: None,
            claude_exe: None,
            workers_home: None,
            workers_file: None,
            opencode_gui_config: None,
            stamp: "test-stamp".into(),
        }
    }

    fn fake_bridge_exe(root: &Path) -> PathBuf {
        let bin = root.join(if cfg!(windows) {
            "workers-bridge.exe"
        } else {
            "workers-bridge"
        });
        fs::write(&bin, b"stub").unwrap();
        bin
    }

    #[test]
    fn upgrade_from_node_registration_replaces_command_preserves_env_and_updates_all_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_env(dir.path());
        let bridge = fake_bridge_exe(dir.path());

        let work_account = ctx.home.join(".claude-accounts").join("work");
        fs::create_dir_all(&work_account).unwrap();
        let settings_dir = ctx.home.join(".config").join("claude-workers");
        fs::create_dir_all(&settings_dir).unwrap();
        let workers_json = settings_dir.join("workers.json");
        let workers_doc = json!({
            "default": "reviewer",
            "claudeAccounts": [
                ctx.home.join(".claude").to_string_lossy(),
                work_account.to_string_lossy()
            ],
            "workers": {
                "reviewer": { "runs": "claude", "model": "sonnet" }
            }
        });
        fs::write(
            &workers_json,
            serde_json::to_string_pretty(&workers_doc).unwrap(),
        )
        .unwrap();

        let claude_json = ctx.home.join(".claude.json");
        fs::write(
            &claude_json,
            json!({
                "mcpServers": {
                    "other": { "type": "stdio", "command": "other-mcp", "args": [] },
                    "workers": {
                        "type": "stdio",
                        "command": "C:/Program Files/nodejs/node.exe",
                        "args": ["C:/Users/test/.claude/mcp-servers/workers/server.mjs"],
                        "env": { "WORKERS_TASKS": "1", "WORKERS_WAIT_SECONDS": "120" }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let work_claude_json = work_account.join(".claude.json");
        fs::write(
            &work_claude_json,
            json!({
                "mcpServers": {
                    "workers": {
                        "type": "stdio",
                        "command": "node",
                        "args": ["/old/server.mjs"],
                        "env": { "WORKERS_CLAUDE": "0" }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        // Create Claude Desktop folder without config file yet (fresh creation)
        let desktop_file = ctx.desktop_config().unwrap();
        fs::create_dir_all(desktop_file.parent().unwrap()).unwrap();

        let opts = InstallOptions {
            register_only: true,
            exe_override: Some(bridge.clone()),
            show_help: false,
        };
        execute_install(&ctx, &opts).unwrap();

        let expected_exe = clean_path(&bridge).to_string_lossy().into_owned();

        let main_doc: Value =
            serde_json::from_str(&fs::read_to_string(&claude_json).unwrap()).unwrap();
        assert_eq!(main_doc["mcpServers"]["workers"]["type"], "stdio");
        assert_eq!(main_doc["mcpServers"]["workers"]["command"], expected_exe);
        assert_eq!(main_doc["mcpServers"]["workers"]["args"], json!([]));
        assert_eq!(
            main_doc["mcpServers"]["workers"]["env"]["WORKERS_TASKS"],
            "1"
        );
        assert_eq!(
            main_doc["mcpServers"]["workers"]["env"]["WORKERS_WAIT_SECONDS"],
            "120"
        );
        assert_eq!(main_doc["mcpServers"]["other"]["command"], "other-mcp");
        assert!(ctx.home.join(".claude.json.bak-test-stamp").is_file());

        let work_doc: Value =
            serde_json::from_str(&fs::read_to_string(&work_claude_json).unwrap()).unwrap();
        assert_eq!(work_doc["mcpServers"]["workers"]["command"], expected_exe);
        assert_eq!(work_doc["mcpServers"]["workers"]["args"], json!([]));
        assert_eq!(
            work_doc["mcpServers"]["workers"]["env"]["WORKERS_CLAUDE"],
            "0"
        );

        let desktop_doc: Value =
            serde_json::from_str(&fs::read_to_string(&desktop_file).unwrap()).unwrap();
        assert!(desktop_doc["mcpServers"]["workers"].get("type").is_none());
        assert_eq!(
            desktop_doc["mcpServers"]["workers"]["command"],
            expected_exe
        );
        assert_eq!(desktop_doc["mcpServers"]["workers"]["args"], json!([]));

        // workers.json stays intact
        assert_eq!(
            serde_json::from_str::<Value>(&fs::read_to_string(&workers_json).unwrap()).unwrap(),
            workers_doc
        );
        // --register-only does not create opencode.json or settings.json
        assert!(!ctx.home.join(".claude").join("settings.json").exists());
        assert!(!ctx
            .home
            .join(".config")
            .join("opencode")
            .join("opencode.json")
            .exists());
    }

    #[test]
    fn uninstall_removes_bridge_registrations_and_keeps_other_servers_and_data() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_env(dir.path());
        let bridge = fake_bridge_exe(dir.path());

        let claude_json = ctx.home.join(".claude.json");
        fs::write(
            &claude_json,
            json!({
                "mcpServers": {
                    "keep": { "type": "stdio", "command": "keep-mcp", "args": [] },
                    "workers": {
                        "type": "stdio",
                        "command": clean_path(&bridge).to_string_lossy(),
                        "args": [],
                        "env": {}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let desktop_file = ctx.desktop_config().unwrap();
        fs::create_dir_all(desktop_file.parent().unwrap()).unwrap();
        fs::write(
            &desktop_file,
            json!({
                "mcpServers": {
                    "workers": {
                        "command": clean_path(&bridge).to_string_lossy(),
                        "args": []
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        execute_uninstall(&ctx);

        let main_doc: Value =
            serde_json::from_str(&fs::read_to_string(&claude_json).unwrap()).unwrap();
        assert!(main_doc["mcpServers"].get("workers").is_none());
        assert_eq!(main_doc["mcpServers"]["keep"]["command"], "keep-mcp");

        let desktop_doc: Value =
            serde_json::from_str(&fs::read_to_string(&desktop_file).unwrap()).unwrap();
        assert!(desktop_doc["mcpServers"].get("workers").is_none());
    }

    #[test]
    fn uninstall_does_not_remove_unrelated_workers_server() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_env(dir.path());
        let claude_json = ctx.home.join(".claude.json");
        let original = json!({
            "mcpServers": {
                "workers": { "type": "stdio", "command": "/usr/local/bin/other-tool", "args": [] }
            }
        });
        fs::write(
            &claude_json,
            serde_json::to_string_pretty(&original).unwrap(),
        )
        .unwrap();

        execute_uninstall(&ctx);

        let after: Value =
            serde_json::from_str(&fs::read_to_string(&claude_json).unwrap()).unwrap();
        assert_eq!(after, original);
    }

    #[test]
    fn pins_opencode_exe_only_when_missing_from_persistent_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = test_env(dir.path());
        let bridge = fake_bridge_exe(dir.path());
        let temp_bin = dir.path().join("temp-bin");
        fs::create_dir_all(&temp_bin).unwrap();
        let oc = temp_bin.join(if cfg!(windows) {
            "opencode.exe"
        } else {
            "opencode"
        });
        fs::write(&oc, b"stub").unwrap();
        ctx.path_var = env::join_paths([&temp_bin]).unwrap();
        ctx.persistent_path = Some(OsString::new());

        let claude_json = ctx.home.join(".claude.json");
        fs::write(&claude_json, "{\"mcpServers\":{}}\n").unwrap();

        let opts = InstallOptions {
            register_only: true,
            exe_override: Some(bridge.clone()),
            show_help: false,
        };
        execute_install(&ctx, &opts).unwrap();
        let doc: Value = serde_json::from_str(&fs::read_to_string(&claude_json).unwrap()).unwrap();
        assert_eq!(
            doc["mcpServers"]["workers"]["env"]["OPENCODE_EXE"],
            clean_path(&oc).to_string_lossy().as_ref()
        );

        // When persistent PATH already contains temp_bin, OPENCODE_EXE is not added to a fresh entry
        fs::write(&claude_json, "{\"mcpServers\":{}}\n").unwrap();
        ctx.persistent_path = Some(env::join_paths([&temp_bin]).unwrap());
        execute_install(&ctx, &opts).unwrap();
        let doc2: Value = serde_json::from_str(&fs::read_to_string(&claude_json).unwrap()).unwrap();
        assert!(doc2["mcpServers"]["workers"]["env"]
            .get("OPENCODE_EXE")
            .is_none());
    }

    #[test]
    fn full_install_configures_opencode_agent_preserving_comments_and_sets_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_env(dir.path());
        let bridge = fake_bridge_exe(dir.path());
        fs::write(ctx.home.join(".claude.json"), "{\"mcpServers\":{}}\n").unwrap();
        let oc_dir = ctx.home.join(".config").join("opencode");
        fs::create_dir_all(&oc_dir).unwrap();
        let oc_file = oc_dir.join("opencode.jsonc");
        fs::write(
            &oc_file,
            "{\n  // Keep owner comment\n  \"agents\": {\n    \"custom\": { \"model\": \"a/b\" }\n  }\n}\n",
        )
        .unwrap();

        let opts = InstallOptions {
            register_only: false,
            exe_override: Some(bridge),
            show_help: false,
        };
        execute_install(&ctx, &opts).unwrap();

        let oc_text = fs::read_to_string(&oc_file).unwrap();
        assert!(oc_text.contains("// Keep owner comment"));
        let oc_val = decode_jsonc(&oc_text).unwrap();
        assert_eq!(oc_val["agents"]["custom"]["model"], "a/b");
        assert_eq!(
            oc_val["agents"]["deepseek-flash"]["model"],
            DEFAULT_AGENT_MODEL
        );

        let settings: Value = serde_json::from_str(
            &fs::read_to_string(ctx.home.join(".claude").join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["env"]["MCP_TOOL_TIMEOUT"], "1800000");
    }

    #[test]
    fn fresh_install_invokes_claude_mcp_add_when_claude_json_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = test_env(dir.path());
        let bridge = fake_bridge_exe(dir.path());
        let log = dir.path().join("claude-args.txt");

        #[cfg(windows)]
        let fake_claude = {
            let p = dir.path().join("fake-claude.cmd");
            fs::write(
                &p,
                format!(
                    "@echo off\r\necho %*>\"{}\"\r\nexit /b 0\r\n",
                    log.display()
                ),
            )
            .unwrap();
            p
        };
        #[cfg(not(windows))]
        let fake_claude = {
            use std::os::unix::fs::PermissionsExt;
            let p = dir.path().join("fake-claude.sh");
            fs::write(
                &p,
                format!("#!/bin/sh\necho \"$@\" > \"{}\"\n", log.display()),
            )
            .unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        ctx.claude_exe = Some(fake_claude.to_string_lossy().into_owned());

        let opts = InstallOptions {
            register_only: true,
            exe_override: Some(bridge.clone()),
            show_help: false,
        };
        execute_install(&ctx, &opts).unwrap();

        let recorded = fs::read_to_string(&log).unwrap();
        let expected_exe = clean_path(&bridge).to_string_lossy().into_owned();
        assert!(
            recorded.contains("mcp add --scope user workers --"),
            "got: {recorded}"
        );
        assert!(recorded.contains(&expected_exe), "got: {recorded}");
    }
}
