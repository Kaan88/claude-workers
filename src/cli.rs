//! Starting the Claude CLI safely: its arguments, its scrubbed environment and its directory.
//!
//! The safety design of `dev/claude_bridge.py` is kept: every built-in tool off (`--tools ""`),
//! MCP servers only from the bridge's own config (or none), no setting sources, no session
//! persistence, an empty temporary working directory, the conversation on standard input and
//! never on the command line. Added here: the environment starts empty, and the per-run MCP
//! secret travels in a file that only the bridge's user can read, never on the command line.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;

use crate::config::{Credential, EFFORTS};
use crate::secret::Secret;

/// How the system prompt reaches the CLI: never on the command line, always in a private file.
#[derive(Debug, Clone, Copy)]
pub enum SystemArg<'a> {
    None,
    File(&'a Path),
}

/// The CLI's arguments. `mcp_config` is the bridge's own MCP config file, when the run has tools.
/// `effort` reaches the command line only when it is one of [`EFFORTS`]. `stream_json`: the
/// prompt comes as one stream-json user message (it holds images), not as plain text.
pub fn arguments(
    model: &str,
    effort: Option<&str>,
    system: SystemArg<'_>,
    mcp_config: Option<&Path>,
    stream_json: bool,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--no-session-persistence",
        "--tools",
        "",
        "--strict-mcp-config",
        "--setting-sources",
        "",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    if stream_json {
        args.push("--input-format".into());
        args.push("stream-json".into());
    }
    if let Some(path) = mcp_config {
        args.push("--mcp-config".into());
        args.push(path.as_os_str().to_owned());
        args.push("--allowedTools".into());
        args.push("mcp__app".into());
    }
    match system {
        SystemArg::None => {}
        SystemArg::File(path) => {
            args.push("--system-prompt-file".into());
            args.push(path.as_os_str().to_owned());
        }
    }
    if model != "default" {
        args.push("--model".into());
        args.push(model.into());
    }
    if let Some(level) = effort.filter(|e| EFFORTS.contains(e)) {
        args.push("--effort".into());
        args.push(level.into());
    }
    args
}

/// Variables the CLI may see, when the bridge has them: the search path, the home and temporary
/// directories, the locale, and what the CLI needs to find its login on each system.
const PASSED_ON: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    "CLAUDE_CONFIG_DIR",
    // Windows
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "USERNAME",
];

/// The CLI's own limit for a tool call (`MCP_TOOL_TIMEOUT`): later than the bridge gives up on
/// the app's results, so that a run always ends through the bridge's own limit.
pub fn mcp_tool_timeout(followup_timeout: Duration) -> Duration {
    followup_timeout + Duration::from_secs(15)
}

/// The child's whole environment. `source` reads the bridge's own environment.
pub fn child_env(
    source: &dyn Fn(&str) -> Option<OsString>,
    credential: Option<&Credential>,
    mcp_timeout: Duration,
) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> =
        PASSED_ON.iter().filter_map(|name| source(name).map(|v| (OsString::from(name), v))).collect();
    match credential {
        Some(Credential::ApiKey(k)) => env.push(("ANTHROPIC_API_KEY".into(), k.expose().into())),
        Some(Credential::OauthToken(t)) => env.push(("CLAUDE_CODE_OAUTH_TOKEN".into(), t.expose().into())),
        None => {}
    }
    env.push(("MCP_TOOL_TIMEOUT".into(), mcp_timeout.as_millis().to_string().into()));
    // No auto-update, telemetry or error reports from a process that handles mail.
    env.push(("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(), "1".into()));
    env
}

/// The MCP config naming the bridge's endpoint for one run.
pub fn mcp_config_json(port: u16, run_id: &str, secret: &Secret) -> String {
    json!({
        "mcpServers": {
            "app": {
                "type": "http",
                "url": format!("http://127.0.0.1:{port}/mcp/{run_id}"),
                "headers": {"Authorization": format!("Bearer {}", secret.expose())},
            }
        }
    })
    .to_string()
}

/// A run's temporary directory: `work/` (the CLI's empty working directory) and `cfg/` (the MCP
/// config and a long system prompt), readable only by the bridge's user on Unix. Removed by
/// [`RunDir::remove`], or on drop as a fallback.
#[derive(Debug)]
pub struct RunDir {
    root: PathBuf,
    pub work: PathBuf,
    pub cfg: PathBuf,
    removed: bool,
}

impl RunDir {
    pub fn create(tag: &str) -> io::Result<Self> {
        let root = std::env::temp_dir().join(format!("kweb-bridge-{tag}"));
        make_private_dir(&root)?;
        let dir = RunDir { work: root.join("work"), cfg: root.join("cfg"), root, removed: false };
        make_private_dir(&dir.work)?;
        make_private_dir(&dir.cfg)?;
        Ok(dir)
    }

    /// Writes a file into `cfg/` that only the bridge's user can read.
    pub fn write_private(&self, name: &str, contents: &[u8]) -> io::Result<PathBuf> {
        use std::io::Write;
        let path = self.cfg.join(name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        file.write_all(contents)?;
        Ok(path)
    }

    /// Removes the directory, retrying briefly (on Windows a just-killed process may still hold
    /// its working directory for a moment).
    pub async fn remove(mut self) {
        for _ in 0..20 {
            match std::fs::remove_dir_all(&self.root) {
                Ok(()) => break,
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
        self.removed = true;
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        if !self.removed {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

/// Removes run directories that a bridge killed without warning (SIGKILL, power loss) left
/// behind, when they are older than `older_than`. Only names this bridge makes are touched
/// (`kweb-bridge-` and 32 hex digits). Returns how many were removed.
pub fn sweep_stale(older_than: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else { return 0 };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(tag) = name.to_str().and_then(|n| n.strip_prefix("kweb-bridge-")) else { continue };
        if tag.len() != 32 || !tag.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > older_than);
        if old && entry.file_type().is_ok_and(|t| t.is_dir()) && std::fs::remove_dir_all(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn make_private_dir(path: &Path) -> io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_keep_every_safety_flag() {
        let args = arguments(
            "haiku",
            Some("high"),
            SystemArg::File(Path::new("/tmp/x/cfg/system-prompt.txt")),
            Some(Path::new("/tmp/x/cfg/mcp.json")),
            true,
        );
        let args: Vec<String> = args.into_iter().map(|a| a.into_string().unwrap()).collect();
        let pos = |flag: &str| args.iter().position(|a| a == flag).unwrap();
        assert_eq!(args[pos("--tools") + 1], "");
        assert_eq!(args[pos("--setting-sources") + 1], "");
        assert!(args.contains(&"--strict-mcp-config".into()));
        assert!(args.contains(&"--no-session-persistence".into()));
        assert_eq!(args[pos("--allowedTools") + 1], "mcp__app");
        assert_eq!(args[pos("--model") + 1], "haiku");
        assert_eq!(args[pos("--system-prompt-file") + 1], "/tmp/x/cfg/system-prompt.txt");
        assert!(!args.contains(&"--system-prompt".into()));
        assert_eq!(args[pos("--effort") + 1], "high");
        assert_eq!(args[pos("--input-format") + 1], "stream-json");

        let plain = arguments("default", Some("--bogus"), SystemArg::File(Path::new("/s")), None, false);
        let plain: Vec<String> = plain.into_iter().map(|a| a.into_string().unwrap()).collect();
        assert!(!plain.contains(&"--mcp-config".into()));
        assert!(!plain.contains(&"--allowedTools".into()));
        assert!(!plain.contains(&"--model".into()));
        assert!(!plain.contains(&"--effort".into()) && !plain.contains(&"--bogus".into()));
        assert!(plain.contains(&"--system-prompt-file".into()));
        assert!(!plain.contains(&"--input-format".into()));
    }

    #[test]
    fn environment_is_scrubbed() {
        let source = |name: &str| -> Option<OsString> {
            match name {
                "PATH" | "HOME" | "KWEB_BRIDGE_KEY" | "AWS_SECRET_ACCESS_KEY" | "ANTHROPIC_API_KEY" => {
                    Some(format!("value-of-{name}").into())
                }
                _ => None,
            }
        };
        let cred = Credential::OauthToken(Secret::new("tok".into()));
        let env = child_env(&source, Some(&cred), Duration::from_secs(130));
        let names: Vec<String> = env.iter().map(|(k, _)| k.clone().into_string().unwrap()).collect();
        assert_eq!(
            names,
            ["PATH", "HOME", "CLAUDE_CODE_OAUTH_TOKEN", "MCP_TOOL_TIMEOUT", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"]
        );
        assert!(env.contains(&("MCP_TOOL_TIMEOUT".into(), "130000".into())));
    }

    #[test]
    fn mcp_config_names_the_loopback_endpoint() {
        let cfg = mcp_config_json(4242, "abc", &Secret::new("s3cret".into()));
        let v: serde_json::Value = serde_json::from_str(&cfg).unwrap();
        assert_eq!(v["mcpServers"]["app"]["url"], "http://127.0.0.1:4242/mcp/abc");
        assert_eq!(v["mcpServers"]["app"]["headers"]["Authorization"], "Bearer s3cret");
    }
}
