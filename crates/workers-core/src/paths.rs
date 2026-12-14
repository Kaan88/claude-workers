use crate::workers::DEFAULT_WORKER_AGENT;
use std::{
    env, fs,
    path::{Path, PathBuf},
};

pub const BRIDGE_BIN: &str = if cfg!(windows) {
    "workers-bridge.exe"
} else {
    "workers-bridge"
};

/// Resolved Studio paths. A snapshot keeps a draft bound to the files it opened.
#[derive(Debug, Clone)]
pub struct LocalPaths {
    pub opencode: PathBuf,
    pub workers: PathBuf,
    pub legacy_workers: PathBuf,
    pub settings_dir: PathBuf,
    pub bridge_server: PathBuf,
    pub claude_code_config: PathBuf,
    pub claude_desktop_config: PathBuf,
    home: PathBuf,
    appdata: PathBuf,
    local_appdata: PathBuf,
    workers_overridden: bool,
    default_worker_agent: String,
}

impl LocalPaths {
    /// Resolves Studio's paths and registrations using the launching environment.
    pub fn resolve() -> Self {
        Self::from_env(home_path(), env::var_os)
    }

    pub fn from_env(
        home: PathBuf,
        lookup: impl Fn(&'static str) -> Option<std::ffi::OsString>,
    ) -> Self {
        let path = |key| lookup(key).map(PathBuf::from);
        let appdata = path("APPDATA").unwrap_or_default();
        let local_appdata = path("LOCALAPPDATA").unwrap_or_default();
        let config = home.join(".config");
        let opencode = opencode_config_path(&home, path("OPENCODE_GUI_CONFIG"));
        let workers_overridden = path("WORKERS_HOME").is_some() || path("WORKERS_FILE").is_some();
        let settings_dir = path("WORKERS_HOME").unwrap_or_else(|| config.join("claude-workers"));
        let workers = path("WORKERS_FILE").unwrap_or_else(|| settings_dir.join("workers.json"));
        let legacy_workers =
            path("WORKERS_CLAUDE_FILE").unwrap_or_else(|| home.join(".claude/claude-workers.json"));
        let default_worker_agent = lookup("WORKERS_OPENCODE_AGENT")
            .filter(|name| !name.is_empty())
            .map_or_else(
                || DEFAULT_WORKER_AGENT.into(),
                |name| name.to_string_lossy().into_owned(),
            );
        let claude_code_config = home.join(".claude.json");
        let desktop_root = if cfg!(windows) {
            appdata.clone()
        } else if cfg!(target_os = "macos") {
            home.join("Library/Application Support")
        } else {
            config
        };
        let claude_desktop_config = desktop_root.join("Claude/claude_desktop_config.json");
        let bridge_server = registered_server(&claude_code_config)
            .or_else(|| registered_server(&claude_desktop_config))
            .unwrap_or_else(|| home.join(".claude/mcp-servers/workers").join(BRIDGE_BIN));
        Self {
            home,
            appdata,
            local_appdata,
            opencode,
            workers,
            legacy_workers,
            settings_dir,
            bridge_server,
            claude_code_config,
            claude_desktop_config,
            workers_overridden,
            default_worker_agent,
        }
    }

    /// Resolves default paths beneath an explicit home without reading launch overrides.
    pub fn for_home(home: impl Into<PathBuf>, appdata: impl Into<PathBuf>) -> Self {
        let appdata = appdata.into();
        Self::from_env(home.into(), |key| {
            (key == "APPDATA").then(|| appdata.as_os_str().to_owned())
        })
    }

    /// Directory of the registered installation, or the default installation location.
    pub fn bridge_dir(&self) -> &Path {
        self.bridge_server.parent().unwrap_or_else(|| Path::new(""))
    }

    pub fn display_path(&self, path: &Path) -> String {
        for (root, label) in [(&self.home, "~"), (&self.local_appdata, "%LOCALAPPDATA%")] {
            if !root.as_os_str().is_empty() {
                if let Ok(relative) = path.strip_prefix(root) {
                    return format!("{label}/{}", relative.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        path.display().to_string()
    }

    /// Earlier settings that bridge setup must migrate before workers can be saved.
    pub fn unmigrated(&self) -> Option<PathBuf> {
        let old = self.home.join(".config/opencode-bridge");
        (!self.workers_overridden
            && !self.home.join(".config/claude-workers").exists()
            && old.is_dir())
        .then_some(old)
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn appdata(&self) -> &Path {
        &self.appdata
    }

    pub fn local_appdata(&self) -> &Path {
        &self.local_appdata
    }

    pub fn default_worker_agent(&self) -> &str {
        &self.default_worker_agent
    }

    pub fn default_bridge_exe(&self) -> PathBuf {
        self.home
            .join(".claude/mcp-servers/workers")
            .join(BRIDGE_BIN)
    }

    pub fn current_bridge_server(&self) -> PathBuf {
        registered_server(&self.claude_code_config)
            .or_else(|| registered_server(&self.claude_desktop_config))
            .unwrap_or_else(|| self.default_bridge_exe())
    }
}

pub fn home_path() -> PathBuf {
    env::var_os("USERPROFILE")
        .or_else(|| env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn opencode_config_path(home: &Path, path: Option<PathBuf>) -> PathBuf {
    path.unwrap_or_else(|| {
        let dir = home.join(".config/opencode");
        let json = dir.join("opencode.json");
        let jsonc = dir.join("opencode.jsonc");
        if !json.exists() && jsonc.exists() {
            jsonc
        } else {
            json
        }
    })
}

fn is_rust_bridge_binary(path: &str) -> bool {
    Path::new(path).file_name().is_some_and(|f| {
        let s = f.to_string_lossy();
        s.eq_ignore_ascii_case("workers-bridge") || s.eq_ignore_ascii_case("workers-bridge.exe")
    })
}

pub fn registered_server(file: &Path) -> Option<PathBuf> {
    let value: serde_json::Value = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
    let server = &value["mcpServers"]["workers"];
    let command = server["command"].as_str()?;
    let no_args = match server.get("args") {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::Array(arr)) => arr.is_empty(),
        Some(_) => false,
    };
    if no_args && is_rust_bridge_binary(command) {
        return Some(PathBuf::from(command));
    }
    None
}

pub fn registered_mcp_command(paths: &LocalPaths) -> Result<std::process::Command, String> {
    for path in [&paths.claude_code_config, &paths.claude_desktop_config] {
        let Ok(bytes) = fs::read(path) else { continue };
        let Ok(config) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let server = &config["mcpServers"]["workers"];
        let Some(program) = server["command"].as_str() else {
            continue;
        };
        let args = match server.get("args") {
            None | Some(serde_json::Value::Null) => Vec::new(),
            Some(v) => {
                let Some(arr) = v.as_array() else {
                    continue;
                };
                arr.iter()
                    .map(serde_json::Value::as_str)
                    .collect::<Option<Vec<_>>>()
                    .ok_or("The bridge registration has invalid arguments.")?
            }
        };
        let is_rust_bridge =
            args.is_empty() && Path::new(program).is_absolute() && is_rust_bridge_binary(program);
        if !is_rust_bridge {
            continue;
        }
        let mut command = std::process::Command::new(program);
        for (name, value) in server["env"].as_object().into_iter().flatten() {
            if let Some(value) = value.as_str() {
                command.env(name, value);
            }
        }
        return Ok(command);
    }
    Err("The Claude Workers bridge is not registered on this PC.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_current_bridge_registration_is_found_and_code_has_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude.json");
        let desktop_dir = dir.path().join("Claude");
        fs::create_dir_all(&desktop_dir).unwrap();
        let desktop_file = desktop_dir.join("claude_desktop_config.json");
        fs::write(
            &file,
            r#"{"mcpServers":{"opencode":{"args":["C:/old/server.mjs"]},"workers":{"command":"node","args":["C:/new/server.mjs"]}}}"#,
        )
        .unwrap();
        // Legacy Node server.mjs registrations are ignored.
        assert_eq!(registered_server(&file), None);
        let paths = LocalPaths::for_home(dir.path(), dir.path());
        assert!(paths.bridge_server.ends_with(BRIDGE_BIN));
        assert!(registered_mcp_command(&paths).is_err());

        let desktop_bin = dir.path().join("desktop").join(BRIDGE_BIN);
        let code_bin = dir.path().join("code").join(BRIDGE_BIN);
        let desktop_str = desktop_bin.to_string_lossy().replace('\\', "/");
        let code_str = code_bin.to_string_lossy().replace('\\', "/");
        fs::write(
            &desktop_file,
            format!(r#"{{"mcpServers":{{"workers":{{"command":"{desktop_str}","args":[]}}}}}}"#),
        )
        .unwrap();
        assert_eq!(
            LocalPaths::for_home(dir.path(), dir.path()).bridge_server,
            PathBuf::from(&desktop_str)
        );
        fs::write(
            &file,
            format!(r#"{{"mcpServers":{{"workers":{{"type":"stdio","command":"{code_str}","args":[]}}}}}}"#),
        )
        .unwrap();
        assert_eq!(
            LocalPaths::for_home(dir.path(), dir.path()).bridge_server,
            PathBuf::from(&code_str)
        );
    }

    #[test]
    fn rust_bridge_registration_is_recognized_by_server_and_command() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude.json");
        let bin = if cfg!(windows) {
            dir.path().join("workers-bridge.exe")
        } else {
            dir.path().join("workers-bridge")
        };
        let bin_str = bin.to_string_lossy().replace('\\', "/");

        // Standard registration with empty args array and env
        fs::write(
            &file,
            format!(
                r#"{{"mcpServers":{{"workers":{{"type":"stdio","command":"{bin_str}","args":[],"env":{{"WORKERS_TASKS":"1"}}}}}}}}"#
            ),
        )
        .unwrap();
        assert_eq!(registered_server(&file), Some(PathBuf::from(&bin_str)));
        let paths = LocalPaths::for_home(dir.path(), dir.path());
        assert_eq!(paths.bridge_server, PathBuf::from(&bin_str));
        let cmd = registered_mcp_command(&paths).unwrap();
        assert_eq!(cmd.get_program(), std::ffi::OsStr::new(&bin_str));
        assert_eq!(cmd.get_args().count(), 0);
        assert!(cmd
            .get_envs()
            .any(|(k, v)| k == "WORKERS_TASKS" && v == Some(std::ffi::OsStr::new("1"))));

        // Registration with omitted args field
        fs::write(
            &file,
            format!(r#"{{"mcpServers":{{"workers":{{"command":"{bin_str}"}}}}}}"#),
        )
        .unwrap();
        assert_eq!(registered_server(&file), Some(PathBuf::from(&bin_str)));
        assert!(registered_mcp_command(&paths).is_ok());

        // Non-empty args on workers-bridge is not a bare MCP bridge registration
        fs::write(
            &file,
            format!(r#"{{"mcpServers":{{"workers":{{"command":"{bin_str}","args":["cli"]}}}}}}"#),
        )
        .unwrap();
        assert_eq!(registered_server(&file), None);
        assert!(registered_mcp_command(&paths).is_err());

        // Relative command is rejected by registered_mcp_command
        fs::write(
            &file,
            r#"{"mcpServers":{"workers":{"command":"workers-bridge.exe","args":[]}}}"#,
        )
        .unwrap();
        assert_eq!(
            registered_server(&file),
            Some(PathBuf::from("workers-bridge.exe"))
        );
        assert!(registered_mcp_command(&paths).is_err());
    }

    #[test]
    fn old_settings_guard_and_path_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let config = home.join(".config");
        let old = config.join("opencode-bridge");
        let defaults = || LocalPaths::for_home(home, home);
        assert_eq!(defaults().unmigrated(), None);
        fs::create_dir_all(&old).unwrap();
        assert_eq!(defaults().unmigrated(), Some(old));
        let custom = |key: &str| home.join(key);
        for variable in ["WORKERS_HOME", "WORKERS_FILE"] {
            let paths = LocalPaths::from_env(home.into(), |key| {
                [variable, "OPENCODE_GUI_CONFIG", "WORKERS_CLAUDE_FILE"]
                    .contains(&key)
                    .then(|| custom(key).into_os_string())
            });
            assert_eq!(paths.unmigrated(), None);
            assert_eq!(paths.opencode, custom("OPENCODE_GUI_CONFIG"));
            assert_eq!(paths.legacy_workers, custom("WORKERS_CLAUDE_FILE"));
            let workers = if variable == "WORKERS_HOME" {
                custom(variable).join("workers.json")
            } else {
                custom(variable)
            };
            assert_eq!(paths.workers, workers);
        }
        fs::create_dir_all(config.join("claude-workers")).unwrap();
        assert_eq!(defaults().unmigrated(), None);
        let dir = config.join("opencode");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("opencode.jsonc"), "{}").unwrap();
        assert_eq!(defaults().opencode, dir.join("opencode.jsonc"));
        fs::write(dir.join("opencode.json"), "{}").unwrap();
        assert_eq!(defaults().opencode, dir.join("opencode.json"));
    }
}
