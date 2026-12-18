use serde_json::{json, Map, Value};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};
use workers_core::{
    jsonc::{decode_jsonc, patch_jsonc},
    paths::{home_path, opencode_config_path},
    registration::{object, same_path, source, strip_verbatim, targets},
};

const SERVER_NAME: &str = "workers";
const DEFAULT_AGENT_MODEL: &str = "deepseek/deepseek-flash#high";

const INSTALL_HELP: &str = "\
Usage: workers-bridge install [--register-only] [--exe <path>]

Registers the Claude Workers MCP bridge in Claude Code (every configured account)
and Claude Desktop, migrating recognized Node registrations while preserving
existing environment variables.

Options:
  --register-only  Update MCP registrations only (leave OpenCode and Claude settings untouched)
  --exe <path>     Register a specific workers-bridge binary instead of the running executable";

const UNINSTALL_HELP: &str = "\
Usage: workers-bridge uninstall [--removing-exe]

Removes only unchanged registrations recorded by this installation. Leaves workers.json and user settings intact.
Use --removing-exe before deleting this executable to stop if a modified registration still needs it.";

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

#[derive(Clone, Debug)]
struct InstallEnv {
    home: PathBuf,
    appdata: PathBuf,
    local_appdata: PathBuf,
    program_files: PathBuf,
    path_var: OsString,
    persistent_path: Option<OsString>,
    opencode_exe: Option<String>,
    workers_home: Option<PathBuf>,
    workers_file: Option<PathBuf>,
    opencode_gui_config: Option<PathBuf>,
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
            workers_home: var_path("WORKERS_HOME"),
            workers_file: var_path("WORKERS_FILE"),
            opencode_gui_config: var_path("OPENCODE_GUI_CONFIG"),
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

fn clean_path(path: &Path) -> PathBuf {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    strip_verbatim(&resolved)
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

use workers_core::lock::{StagedFile, WorkerFileLock};

struct Edit {
    file: PathBuf,
    before: Option<String>,
    after: String,
    staged: Option<StagedFile>,
}

impl Edit {
    fn prepare(file: &Path, before: Option<String>, after: String) -> Result<Self, String> {
        let staged = if before.as_deref() == Some(&after) {
            None
        } else {
            Some(
                StagedFile::new(file, "install", after.as_bytes())
                    .map_err(|e| format!("Cannot stage {}: {e}", file.display()))?,
            )
        };
        Ok(Self {
            file: file.into(),
            before,
            after,
            staged,
        })
    }

    fn matches(&self) -> Result<bool, String> {
        Ok(source(&self.file)? == self.before)
    }

    fn publish(&mut self, backup: bool) -> Result<bool, String> {
        let Some(staged) = self.staged.take() else {
            return self.matches();
        };
        // Save the very bytes used to derive this edit. Never overwrite an existing backup.
        let bak = if let (true, Some(text)) = (backup, &self.before) {
            Some(
                StagedFile::new(&self.file, "bak", text.as_bytes())
                    .map_err(|e| format!("Cannot back up {}: {e}", self.file.display()))?,
            )
        } else {
            None
        };
        if !self.matches()? {
            return Ok(false);
        }
        staged
            .replace(&self.file, self.before.is_some())
            .map_err(|e| format!("Cannot replace {}: {e}", self.file.display()))?;
        if let Some(bak) = bak {
            println!("ok    Backup {}", bak.keep().display())
        }
        Ok(true)
    }

    fn restore(&self) -> Result<(), String> {
        if self.before.as_ref() == Some(&self.after) {
            return Ok(());
        }
        if source(&self.file)?.as_ref() != Some(&self.after) {
            return Err(format!(
                "{} changed again; inspect the backup before retrying",
                self.file.display()
            ));
        }
        match &self.before {
            Some(text) => StagedFile::new(&self.file, "restore", text.as_bytes())
                .and_then(|s| s.replace(&self.file, true)),
            None => fs::remove_file(&self.file),
        }
        .map_err(|e| format!("Cannot restore {}: {e}", self.file.display()))
    }
}

fn backup_and_replace(file: &Path, before: &str, after: &str, backup: bool) -> Result<(), String> {
    if Edit::prepare(file, backup.then(|| before.into()), after.into())?.publish(backup)? {
        Ok(())
    } else {
        Err(format!("{} changed during setup", file.display()))
    }
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Receipt {
    entries: BTreeMap<PathBuf, Value>,
}

fn legacy(entry: &Value, exe: &Path) -> bool {
    let Some(command) = entry.get("command").and_then(Value::as_str) else {
        return false;
    };
    let Some([arg]) = entry
        .get("args")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    else {
        return false;
    };
    let Some(script) = arg.as_str().map(Path::new) else {
        return false;
    };
    let node = Path::new(command);
    if !node
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("node") || s.eq_ignore_ascii_case("node.exe"))
        || (!node.is_absolute() && node.components().count() != 1)
        || !script.is_absolute()
        || script
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        || entry.get("type").is_some_and(|t| t != "stdio")
        || entry.get("url").is_some()
    {
        return false;
    }
    let dev = script
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .is_some_and(|p| same_path(script, &p.join("mcp-servers/workers/server.mjs")));
    dev || exe.parent().is_some_and(|dir| {
        dir.file_name()
            .is_some_and(|s| s.eq_ignore_ascii_case("bridge"))
            && same_path(script, &dir.join("server.mjs"))
    })
}

enum Registration<'a> {
    Install {
        exe: &'a Path,
        vars: &'a BTreeMap<String, String>,
    },
    Uninstall {
        removing: Option<&'a Path>,
    },
}

fn plan(ctx: &InstallEnv, receipt_file: &Path, action: &Registration) -> Result<Vec<Edit>, String> {
    let original = source(receipt_file)?;
    let mut receipt: Receipt = match original.as_deref() {
        Some(text) => serde_json::from_str(text)
            .map_err(|e| format!("Invalid receipt {}: {e}", receipt_file.display()))?,
        None if matches!(action, Registration::Uninstall { .. }) => return Ok(vec![]),
        None => Receipt::default(),
    };
    let targets = if matches!(action, Registration::Install { .. }) {
        targets(&ctx.home, ctx.workers_file(), ctx.desktop_config())?
    } else {
        receipt.entries.keys().cloned().collect()
    };
    let mut edits = vec![];
    for file in targets {
        if !file.is_absolute() || same_path(&file, receipt_file) {
            return Err(format!("Invalid registration target {}", file.display()));
        }
        let before = source(&file)?;
        let mut doc = object(&file, before.as_deref())?;
        let servers = doc
            .as_object_mut()
            .unwrap()
            .entry("mcpServers")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| format!("Invalid mcpServers in {}", file.display()))?;
        let current = servers.get(SERVER_NAME);
        let previous = receipt
            .entries
            .keys()
            .find(|p| same_path(p, &file))
            .cloned()
            .and_then(|key| receipt.entries.remove(&key));
        let owned = current.is_some() && current == previous.as_ref();
        if let Registration::Install { exe, vars } = *action {
            if current.is_some_and(|v| !owned && !legacy(v, exe)) {
                return Err(format!(
                    "Conflicting or modified workers registration in {}. Left unchanged.",
                    file.display()
                ));
            }
            let mut entry = current.cloned().unwrap_or_else(|| json!({}));
            if !ctx.desktop_config().is_some_and(|d| same_path(&d, &file)) {
                entry["type"] = json!("stdio");
            }
            entry["command"] = json!(exe);
            entry["args"] = json!([]);
            let env = entry
                .as_object_mut()
                .unwrap()
                .entry("env")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or_else(|| format!("Invalid workers env in {}", file.display()))?;
            for (k, v) in vars {
                env.entry(k).or_insert_with(|| json!(v));
            }
            receipt.entries.insert(file.clone(), entry.clone());
            if current == Some(&entry) {
                edits.push(Edit::prepare(&file, before.clone(), before.unwrap())?);
                continue;
            }
            servers.insert(SERVER_NAME.into(), entry);
        } else if owned {
            if let Registration::Uninstall {
                removing: Some(exe),
            } = action
            {
                if !current
                    .and_then(|entry| entry["command"].as_str())
                    .is_some_and(|cmd| {
                        same_path(Path::new(cmd), exe)
                            || fs::canonicalize(cmd)
                                .ok()
                                .zip(fs::canonicalize(exe).ok())
                                .is_some_and(|(a, b)| same_path(&a, &b))
                    })
                {
                    eprintln!(
                        "skip  {} still uses another bridge installation",
                        file.display()
                    );
                    receipt.entries.insert(file, previous.expect("owned entry"));
                    continue;
                }
            }
            servers.shift_remove(SERVER_NAME);
        } else {
            if let Registration::Uninstall {
                removing: Some(exe),
            } = action
            {
                if current
                    .and_then(|v| v.get("command"))
                    .and_then(Value::as_str)
                    .is_some_and(|cmd| same_path(Path::new(cmd), exe))
                {
                    return Err(format!(
                        "Modified workers registration in {} still uses {}. Back it up and remove or redirect it before uninstalling.",
                        file.display(), exe.display()
                    ));
                }
            }
            println!("skip  {} no longer has the recorded entry", file.display());
            continue;
        }
        let mut text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
        if before.as_ref().is_none_or(|s| s.ends_with('\n')) {
            text.push('\n');
        }
        edits.push(Edit::prepare(&file, before, text)?);
    }
    edits.push(Edit::prepare(
        receipt_file,
        original,
        serde_json::to_string_pretty(&receipt).map_err(|e| e.to_string())?,
    )?);
    Ok(edits)
}

// All documents, including the private ownership receipt, are staged before the first
// replacement. Undo only our own unchanged writes on failure, then re-plan on conflict.
fn commit_edits(edits: &mut [Edit]) -> Result<bool, String> {
    let mut published = 0;
    let result = (|| {
        let count = edits.len();
        for edit in edits.iter_mut() {
            if !edit.publish(
                published + 1 < count
                    || edit
                        .file
                        .file_name()
                        .is_some_and(|s| s == "opencode.json" || s == "opencode.jsonc"),
            )? {
                return Ok(false);
            }
            published += 1;
        }
        for edit in edits.iter() {
            if source(&edit.file)?.as_ref() != Some(&edit.after) {
                return Ok(false);
            }
        }
        Ok(true)
    })();
    if result != Ok(true) {
        let errors: Vec<_> = edits[..published]
            .iter()
            .rev()
            .filter_map(|e| e.restore().err())
            .collect();
        if !errors.is_empty() {
            return Err(errors.join("\n"));
        }
    }
    result
}

fn plan_opencode_removal(home: &Path, exe: &Path) -> Result<Vec<Edit>, String> {
    let dedicated = exe
        .with_file_name("opencode-v1")
        .join(workers_core::paths::BRIDGE_BIN);
    let config = home.join(".config");
    let dir = config.join("opencode");
    let mut edits = vec![];
    for name in ["opencode.json", "opencode.jsonc"] {
        let file = dir.join(name);
        let Some(text) = source(&file)? else { continue };
        if !text.contains("cliworkers") && !text.contains("opencode-v1") {
            continue;
        }
        let mut doc = decode_jsonc(&text)?;
        let entry = &doc["mcp"]["servers"]["cliworkers"];
        let args = &entry["command"];
        let Some(path) = args[0].as_str() else {
            continue;
        };
        if !same_path(Path::new(path), &dedicated) && !same_path(Path::new(path), exe) {
            continue;
        }
        let env = &entry["environment"];
        let paths_match = |key: &str, expected: PathBuf| {
            env[key].as_str().is_some_and(|s| Path::new(s) == expected)
        };
        let mut managed =
            json!({"type":"local","protocol":"legacy","command":args,"environment":env});
        for flag in ["enabled", "disabled"] {
            if entry[flag].is_boolean() {
                managed[flag] = entry[flag].clone();
            }
        }
        let legacy = env.as_object().is_some_and(|obj| obj.len() == 1);
        if args[1] != "--opencode-mcp"
            || !args
                .as_array()
                .is_some_and(|a| (2..=3).contains(&a.len()) && a.iter().all(Value::is_string))
            || entry != &managed
            || !paths_match("WORKERS_STATE_DIR", dir.join("worker-bridge/state"))
            || (!legacy
                && (!env.as_object().is_some_and(|obj| obj.len() == 4)
                    || !paths_match("WORKERS_HOME", config.join("claude-workers"))
                    || !paths_match("WORKERS_FILE", config.join("claude-workers/workers.json"))
                    || !paths_match("OPENCODE_CONFIG_DIR", dir.clone())))
        {
            return Err(format!("Custom cliworkers registration in {} still uses this installation. Back it up and redirect or remove it before uninstalling.", file.display()));
        }
        doc["mcp"]["servers"]
            .as_object_mut()
            .ok_or("Invalid server map")?
            .shift_remove("cliworkers");
        let next = patch_jsonc(&text, &doc)?;
        if decode_jsonc(&next)? != doc {
            return Err("Could not verify the OpenCode registration edit".into());
        }
        edits.push(Edit::prepare(&file, Some(text), next)?);
    }
    Ok(edits)
}

fn registrations(ctx: &InstallEnv, action: Registration) -> Result<(), String> {
    let receipt = ctx
        .home
        .join(".config/claude-workers/bridge-registration.json");
    if let Registration::Uninstall { removing } = action {
        if !receipt.try_exists().map_err(|e| e.to_string())? {
            if let Some(exe) = removing {
                let mut edits = plan_opencode_removal(&ctx.home, exe)?;
                if !commit_edits(&mut edits)? {
                    return Err("OpenCode configuration changed; retry uninstall.".into());
                }
            }
            return Ok(());
        }
    }
    fs::create_dir_all(receipt.parent().unwrap()).map_err(|e| e.to_string())?;
    let _lock = WorkerFileLock::acquire(&receipt).map_err(|e| e.to_string())?;
    for _ in 0..3 {
        let mut edits = plan(ctx, &receipt, &action)?;
        if let Registration::Uninstall {
            removing: Some(exe),
        } = action
        {
            let mut oc = plan_opencode_removal(&ctx.home, exe)?;
            oc.append(&mut edits);
            edits = oc;
        }
        if commit_edits(&mut edits)? {
            for edit in edits.iter().filter(|e| e.file != receipt) {
                println!("ok    Verified {}", edit.file.display())
            }
            return Ok(());
        }
    }
    Err("Claude configuration changed repeatedly. Close Claude Code and Desktop and retry.".into())
}

fn configure_claude_settings(ctx: &InstallEnv) -> Result<bool, String> {
    let settings = ctx.standard_claude_dir().join("settings.json");
    let existed = settings.exists();
    if !existed {
        if let Some(parent) = settings.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
        }
    }
    let text = source(&settings)?.unwrap_or_else(|| "{}".into());
    let mut doc = decode_jsonc(&text)?;
    let before = serde_json::to_string(&doc).unwrap_or_default();
    if !doc.is_object() || doc.get("env").is_some_and(|v| !v.is_object()) {
        return Err("Invalid Claude settings or env".into());
    }
    if doc.get("env").is_none() {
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
    backup_and_replace(&settings, &text, &next, existed)?;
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
    }
    let text = source(&oc_config)?
        .unwrap_or_else(|| r#"{"$schema":"https://opencode.ai/config.json"}"#.into());
    let mut doc = decode_jsonc(&text)?;
    let before = serde_json::to_string(&doc).unwrap_or_default();

    if doc
        .get("agent")
        .and_then(|a| a.get("deepseek-flash"))
        .is_some()
    {
        return Ok(false);
    }
    let root = doc.as_object_mut().ok_or("Invalid OpenCode config")?;
    if root.get("agents").is_some_and(|a| !a.is_object()) {
        return Err("Invalid OpenCode agents".into());
    }
    if !root.get("agents").is_some_and(Value::is_object) {
        root.insert("agents".into(), Value::Object(Map::new()));
    }
    let agents = root
        .get_mut("agents")
        .and_then(Value::as_object_mut)
        .expect("agents object");

    if agents.contains_key("deepseek-flash") {
        return Ok(false);
    }
    let mut agent = Map::new();
    let mode = "subagent".to_owned();
    let model = DEFAULT_AGENT_MODEL.to_owned();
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
    backup_and_replace(&oc_config, &text, &next, existed)?;
    Ok(true)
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

    // Creating the receipt directory must not mask an unmigrated settings folder.
    if ctx.workers_home.is_none()
        && ctx.workers_file.is_none()
        && !ctx.settings_dir().exists()
        && ctx.home.join(".config/opencode-bridge").is_dir()
    {
        return Err("Pre-4.0 settings found. Back up and migrate them manually before registration (docs/bridge.md, Renamed in 4.0.0).".into());
    }
    let (opencode, server_env) = opencode_env(ctx);
    match opencode {
        Some(ref p) => println!("ok    OpenCode: {}", p.display()),
        None => println!(
            "WARN  OpenCode executable not found; set OPENCODE_EXE=<full path> if you use OpenCode workers"
        ),
    }

    registrations(
        ctx,
        Registration::Install {
            exe: &exe,
            vars: &server_env,
        },
    )?;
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

    println!(
        "\nDone. Start a new Claude Code session (or run /mcp -> workers -> Reconnect), and reopen Claude Desktop if used."
    );
    Ok(())
}

fn execute_uninstall(ctx: &InstallEnv, removing: Option<&Path>) -> Result<(), String> {
    registrations(ctx, Registration::Uninstall { removing })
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
    let removing = match args {
        [] => None,
        [arg] if matches!(arg.as_str(), "-h" | "--help" | "help") => {
            println!("{UNINSTALL_HELP}");
            return 0;
        }
        [arg] if arg == "--removing-exe" => match env::current_exe() {
            Ok(path) => Some(clean_path(&path)),
            Err(e) => {
                eprintln!("Cannot identify the executable being removed: {e}");
                return 1;
            }
        },
        _ => {
            eprintln!("Unknown uninstall options.\n\n{UNINSTALL_HELP}");
            return 1;
        }
    };
    let ctx = InstallEnv::from_process();
    match execute_uninstall(&ctx, removing.as_deref()) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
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
            workers_home: None,
            workers_file: None,
            opencode_gui_config: None,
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
                        "command": "node.exe",
                        "args": [ctx.home.join(".claude/mcp-servers/workers/server.mjs")],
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
                        "args": [ctx.home.join(".claude/mcp-servers/workers/server.mjs")],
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
        assert!(fs::read_dir(&ctx.home).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".claude.json.bak-")));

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
    fn uninstall_removes_only_the_dedicated_opencode_server_and_preserves_comments() {
        let root = tempfile::tempdir().unwrap();
        let ctx = test_env(root.path());
        let bridge = fake_bridge_exe(root.path());
        let config = ctx.home.join(".config");
        let dir = config.join("opencode");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("opencode.jsonc");
        let exe = bridge
            .with_file_name("opencode-v1")
            .join(workers_core::paths::BRIDGE_BIN);
        let entry = json!({"type":"local","protocol":"legacy","command":[exe,"--opencode-mcp","cc-review"],
            "environment":{"WORKERS_STATE_DIR":dir.join("worker-bridge/state"),"WORKERS_HOME":config.join("claude-workers"),
            "WORKERS_FILE":config.join("claude-workers/workers.json"),"OPENCODE_CONFIG_DIR":dir}});
        let mut doc = json!({"mcp":{"servers":{"keep":{},"cliworkers":entry}}});
        doc["mcp"]["servers"]["cliworkers"]["enabled"] = json!(false);
        fs::write(&file, doc.to_string()).unwrap();
        execute_uninstall(&ctx, Some(&bridge)).unwrap();
        assert!(!config.join("claude-workers").exists());
        assert!(
            decode_jsonc(&fs::read_to_string(&file).unwrap()).unwrap()["mcp"]["servers"]
                ["cliworkers"]
                .is_null()
        );
        doc["mcp"]["servers"]["cliworkers"]["custom"] = json!(true);
        fs::write(&file, doc.to_string()).unwrap();
        assert!(execute_uninstall(&ctx, Some(&bridge)).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), doc.to_string());
        doc["mcp"]["servers"]["cliworkers"] = entry;
        fs::write(&file, format!("// keep me\n{doc}")).unwrap();
        execute_uninstall(&ctx, Some(&bridge)).unwrap();
        let after = fs::read_to_string(file).unwrap();
        assert!(after.contains("// keep me"));
        assert_eq!(
            decode_jsonc(&after).unwrap(),
            json!({"mcp":{"servers":{"keep":{}}}})
        );
    }

    #[test]
    fn uninstall_removes_bridge_registrations_and_keeps_other_servers_and_data() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_env(dir.path());
        let bridge = fake_bridge_exe(dir.path());

        let claude_json = ctx.home.join(".claude.json");
        fs::write(
            &claude_json,
            json!({"mcpServers":{"keep":{"command":"keep-mcp"}}}).to_string(),
        )
        .unwrap();
        let desktop_file = ctx.desktop_config().unwrap();
        fs::create_dir_all(desktop_file.parent().unwrap()).unwrap();
        execute_install(
            &ctx,
            &InstallOptions {
                register_only: true,
                exe_override: Some(bridge),
                show_help: false,
            },
        )
        .unwrap();
        execute_uninstall(&ctx, None).unwrap();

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

        execute_uninstall(&ctx, None).unwrap();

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
    fn concurrent_write_rolls_back_only_the_unchanged_targets() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_env(dir.path());
        let bridge = fake_bridge_exe(dir.path());
        let file = ctx.home.join(".claude.json");
        fs::write(&file, "{}").unwrap();
        let desktop = ctx.desktop_config().unwrap();
        fs::create_dir_all(desktop.parent().unwrap()).unwrap();
        let reg = Registration::Install {
            exe: &bridge,
            vars: &BTreeMap::new(),
        };
        let receipt = ctx.home.join("receipt.json");
        let mut edits = plan(&ctx, &receipt, &reg).unwrap();
        fs::write(&desktop, r#"{"revision":1}"#).unwrap();
        assert!(!commit_edits(&mut edits).unwrap());
        assert_eq!(source(&file).unwrap().unwrap(), "{}");
        assert!(!receipt.exists());
        registrations(&ctx, reg).unwrap();
        assert_eq!(
            object(&desktop, source(&desktop).unwrap().as_deref()).unwrap()["revision"],
            1
        );
    }
}
