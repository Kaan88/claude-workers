//! The default print transport, scrubbed environment and per-run directory.
//!
//! The safety design of `dev/claude_bridge.py` is kept: every built-in tool off (`--tools ""`),
//! MCP servers only from the gateway's own config (or none), no setting sources, no session
//! persistence, an empty temporary working directory, the conversation on standard input and
//! never on the command line. Added here: the environment starts empty, and the per-run MCP
//! secret travels in a file that only the gateway's user can read, never on the command line.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;

use crate::config::{Credential, ThinkingMode, EFFORTS};
use crate::openai::Thinking;
use crate::secret::Secret;

/// How the system prompt reaches the CLI: never on the command line, always in a private file.
#[derive(Debug, Clone, Copy)]
pub enum SystemArg<'a> {
    None,
    File(&'a Path),
}

/// Whether the CLI gives this model a message sent in the middle of a turn as a user message of
/// its own. For Haiku 4.5, Sonnet 4.6, Opus 4.7 and every older model it writes the words into
/// the tool's result instead, where a model takes them for data (seen with CLI 2.1.355).
/// `model` is the full name the CLI says at its start; one that cannot be read is not trusted.
pub(crate) fn takes_mid_turn_words(model: &str) -> bool {
    let name = model.split('[').next().unwrap_or_default();
    let Some((family, version)) = name.strip_prefix("claude-").and_then(|rest| rest.split_once('-')) else {
        return false;
    };
    // The oldest names have the version first (`claude-3-5-haiku-20241022`).
    if !family.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    let mut parts = version.split('-').map_while(|part| part.parse::<u32>().ok());
    let Some(major) = parts.next() else { return false };
    // A date follows a model without a minor version.
    let minor = parts.next().filter(|n| *n < 1000).unwrap_or(0);
    (major, minor) > (4, 7)
}

/// The CLI's arguments. `mcp_config` is the gateway's own MCP config file, when the run has tools.
/// `effort` reaches the command line only when it is one of [`EFFORTS`]. `stream_json`: the
/// prompt comes as one stream-json user message (it holds images), not as plain text.
/// `show_thinking`: the CLI takes the option for it (see `thinking_display`).
pub fn arguments(
    model: &str,
    effort: Option<&str>,
    system: SystemArg<'_>,
    mcp_config: Option<&Path>,
    stream_json: bool,
    show_thinking: bool,
) -> Vec<OsString> {
    let mut args: Vec<OsString> =
        ["-p", "--output-format", "stream-json", "--verbose", "--include-partial-messages", "--no-session-persistence"]
            .iter()
            .map(OsString::from)
            .collect();
    args.extend(common_arguments(model, effort, system, mcp_config, show_thinking));
    if stream_json {
        args.push("--input-format".into());
        args.push("stream-json".into());
    }
    args
}

pub(crate) fn common_arguments(
    model: &str,
    effort: Option<&str>,
    system: SystemArg<'_>,
    mcp_config: Option<&Path>,
    show_thinking: bool,
) -> Vec<OsString> {
    let mut args: Vec<OsString> =
        ["--tools", "", "--strict-mcp-config", "--setting-sources", ""].iter().map(OsString::from).collect();
    // Without `--thinking-display` the CLI asks the service for `"display": "updates"`, and the
    // thinking arrives with its text left out. The `showThinkingSummaries` setting does nothing with
    // `-p` on CLI 2.1.334, and it also asks for the text of a model that cannot stop thinking when
    // the client switched thinking off.
    if show_thinking {
        args.push(crate::thinking_display::OPTION.into());
        args.push("summarized".into());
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

/// Variables the CLI may see, when the gateway has them: the search path, the home and temporary
/// directories, the locale, and what the CLI needs to find its login on each system.
pub(crate) const PASSED_ON: &[&str] = &[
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

/// The CLI's own limit for a tool call (`MCP_TOOL_TIMEOUT`): later than the gateway gives up on
/// the client's results, so that a run always ends through the gateway's own limit.
pub fn mcp_tool_timeout(followup_timeout: Duration) -> Duration {
    followup_timeout + Duration::from_secs(15)
}

/// The CLI's limit for a tool result that holds an image (`MAX_MCP_OUTPUT_TOKENS`, 25,000 by
/// default). The client decides how much a tool may return; the CLI must not cut it again.
pub const MCP_OUTPUT_TOKENS: &str = "200000";

/// The child's whole environment. `source` reads the gateway's own environment.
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

/// The CLI's variable for the thinking of a run: `0` switches thinking off (on the models
/// where the CLI can; for the others it sends the service nothing about thinking), a number is
/// the thinking budget (on a model with adaptive thinking it only says that thinking is on),
/// and without it the CLI thinks as it does by itself. Read from CLI 2.1.333 and measured there.
pub const THINKING_ENV: &str = "MAX_THINKING_TOKENS";

/// Only explicit off disables thinking. Otherwise leave the model in control,
/// optionally honoring a Messages budget in request mode.
pub fn thinking_tokens(mode: ThinkingMode, asked: Option<Thinking>) -> Option<u32> {
    match asked {
        Some(Thinking::Off) => Some(0),
        Some(Thinking::On(budget)) if mode == ThinkingMode::Request => budget,
        _ => None,
    }
}

/// The MCP config naming the gateway's endpoint for one run.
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
/// config and a long system prompt), readable only by the gateway's user on Unix. Removed by
/// [`RunDir::remove`], or on drop as a fallback. While it lives the gateway holds a lock on the
/// file `lock` in it, which is how another gateway's sweep knows it from one left behind.
#[derive(Debug)]
pub struct RunDir {
    root: PathBuf,
    pub work: PathBuf,
    pub cfg: PathBuf,
    removed: bool,
    lock: Option<crate::keys::FileLock>,
}

/// What a run directory's name begins with; 32 hex digits follow.
const RUN_DIR_PREFIX: &str = "model-gateway-";
/// The same of the versions that were called kweb-bridge: the sweep clears what they left.
const OLD_RUN_DIR_PREFIX: &str = "kweb-bridge-";

/// The lock file in a run directory.
const LOCK: &str = "lock";

impl RunDir {
    pub fn create(tag: &str) -> io::Result<Self> {
        Self::create_in(&std::env::temp_dir(), tag)
    }

    fn create_in(temp: &Path, tag: &str) -> io::Result<Self> {
        let root = temp.join(format!("{RUN_DIR_PREFIX}{tag}"));
        make_private_dir(&root)?;
        let mut dir = RunDir { work: root.join("work"), cfg: root.join("cfg"), root, removed: false, lock: None };
        // Held for as long as the directory is in use; it goes with the process, however it ends.
        dir.lock = crate::keys::lock_file(&dir.root.join(LOCK), None).ok().flatten();
        if dir.lock.is_none() {
            return Err(io::Error::other("the run directory cannot be locked"));
        }
        make_private_dir(&dir.work)?;
        make_private_dir(&dir.cfg)?;
        Ok(dir)
    }

    /// Windows: gives the directory, and with it everything made in it afterwards (the run's
    /// MCP secret, the system prompt), to this user's account alone, as `admin.json` is (see
    /// `keys::restrict_to_me`): a directory has no mode there and would otherwise only have
    /// what it inherits from the temporary directory. Called before anything is written into
    /// it. Where it cannot be done the files rely on the temporary directory, and the log says
    /// so once. Elsewhere the directory was made with mode 700 and nothing is left to do.
    pub async fn restrict(&self) -> bool {
        #[cfg(windows)]
        {
            let root = self.root.clone();
            let done = tokio::task::spawn_blocking(move || crate::keys::restrict_to_me(&root, true));
            let restricted = matches!(tokio::time::timeout(Duration::from_secs(15), done).await, Ok(Ok(true)));
            static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !restricted && !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
                crate::log::line(format_args!(
                    "WARNING: a run's directory could not be restricted to your account (icacls); the run's secret \
                     and system prompt rely on the permissions of the temporary directory"
                ));
            }
            restricted
        }
        #[cfg(not(windows))]
        true
    }

    /// Writes a file into `cfg/` that only the gateway's user can read.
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
        // The lock file is in the directory: it is let go before it can be removed.
        self.lock = None;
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
            self.lock = None;
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

/// How old a run directory is before the sweep looks at it: one that is being made has its
/// lock a moment after it exists.
const SETTLE: Duration = Duration::from_secs(60);

/// Removes run directories that a gateway killed without warning (SIGKILL, power loss) left
/// behind. Only names a gateway makes are touched (`model-gateway-` and 32 hex digits, and
/// `kweb-bridge-` and 32 hex digits, which is what it made under its earlier name). Several
/// gateways of one user share the temporary directory, each with limits of its own, so a
/// directory's age says nothing about whether its run still lives: a live run's directory is
/// known by its lock, which the gateway that made it holds and which is free once that gateway
/// is gone. A directory without a lock file (made by an earlier version) is removed by age
/// alone, when it is older than `older_than`. Returns how many were removed.
pub fn sweep_stale(older_than: Duration) -> usize {
    sweep_in(&std::env::temp_dir(), older_than, SETTLE)
}

fn sweep_in(temp: &Path, older_than: Duration, settle: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(temp) else { return 0 };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let tag =
            name.to_str().and_then(|n| n.strip_prefix(RUN_DIR_PREFIX).or_else(|| n.strip_prefix(OLD_RUN_DIR_PREFIX)));
        let Some(tag) = tag else { continue };
        if tag.len() != 32 || !tag.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let age = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        let Some(age) = age.filter(|_| entry.file_type().is_ok_and(|t| t.is_dir())) else { continue };
        let lock = entry.path().join(LOCK);
        let left_behind = if lock.is_file() {
            // Taken and let go again at once: it could be taken, so no gateway holds it.
            age >= settle && matches!(crate::keys::lock_file(&lock, None), Ok(Some(_)))
        } else {
            age > older_than
        };
        if left_behind && std::fs::remove_dir_all(entry.path()).is_ok() {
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
    fn only_newer_models_take_words_in_the_middle_of_a_turn() {
        for model in ["claude-opus-4-8", "claude-opus-5-6", "claude-sonnet-5", "claude-haiku-5-5", "claude-opus-6[1m]"]
        {
            assert!(takes_mid_turn_words(model), "{model}");
        }
        for model in [
            "claude-opus-4-7",
            "claude-opus-4-7[1m]",
            "claude-sonnet-4-6",
            "claude-haiku-4-5-20251001",
            "claude-opus-4-20250514",
            "claude-3-5-haiku-20241022",
            "opus",
            "claude-opus",
            "",
        ] {
            assert!(!takes_mid_turn_words(model), "{model}");
        }
    }

    #[test]
    fn arguments_keep_every_safety_flag() {
        let args = arguments(
            "haiku",
            Some("high"),
            SystemArg::File(Path::new("/tmp/x/cfg/system-prompt.txt")),
            Some(Path::new("/tmp/x/cfg/mcp.json")),
            true,
            true,
        );
        let args: Vec<String> = args.into_iter().map(|a| a.into_string().unwrap()).collect();
        let pos = |flag: &str| args.iter().position(|a| a == flag).unwrap();
        assert_eq!(args[pos("--tools") + 1], "");
        assert_eq!(args[pos("--setting-sources") + 1], "");
        assert_eq!(args[pos("--thinking-display") + 1], "summarized");
        assert!(args.contains(&"--strict-mcp-config".into()));
        assert!(args.contains(&"--no-session-persistence".into()));
        assert_eq!(args[pos("--allowedTools") + 1], "mcp__app");
        assert_eq!(args[pos("--model") + 1], "haiku");
        assert_eq!(args[pos("--system-prompt-file") + 1], "/tmp/x/cfg/system-prompt.txt");
        assert!(!args.contains(&"--system-prompt".into()));
        assert_eq!(args[pos("--effort") + 1], "high");
        assert_eq!(args[pos("--input-format") + 1], "stream-json");

        let plain = arguments("default", Some("--bogus"), SystemArg::File(Path::new("/s")), None, false, false);
        let plain: Vec<String> = plain.into_iter().map(|a| a.into_string().unwrap()).collect();
        assert!(!plain.contains(&"--thinking-display".into()));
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
                "PATH" | "HOME" | "MODEL_GATEWAY_KEY" | "AWS_SECRET_ACCESS_KEY" | "ANTHROPIC_API_KEY" => {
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
    fn thinking_follows_the_request() {
        use ThinkingMode::{Always, Request};
        let on = |budget| Some(Thinking::On(budget));
        let off = Some(Thinking::Off);
        for mode in [Request, Always] {
            assert_eq!(thinking_tokens(mode, None), None);
            assert_eq!(thinking_tokens(mode, off), Some(0));
            assert_eq!(thinking_tokens(mode, on(None)), None);
        }
        assert_eq!(thinking_tokens(Request, on(Some(2048))), Some(2048));
        assert_eq!(thinking_tokens(Always, on(Some(2048))), None);
    }

    /// The sweep of one gateway and the run directories of another: a live run's directory
    /// stays however old the sweeping gateway thinks a directory may get, and one whose gateway is
    /// gone goes however young.
    #[test]
    fn the_sweep_leaves_a_live_runs_directory_and_takes_one_left_behind() {
        let temp = std::env::temp_dir().join(format!("gateway-sweep-{}", crate::secret::random_hex(6).unwrap()));
        std::fs::create_dir_all(&temp).unwrap();
        let tag = |n: u8| format!("{:032x}", u128::from(n) + 0xabc0);
        let (none, hour) = (Duration::ZERO, Duration::from_secs(3600));
        // A run of a gateway that is alive (this one), far older than the sweeper's own limit allows.
        let live = RunDir::create_in(&temp, &tag(1)).unwrap();
        live.write_private("mcp.json", b"{}").unwrap();
        // Left behind by a gateway that is gone: the lock file is there and nobody holds it.
        let dead = temp.join(format!("model-gateway-{}", tag(2)));
        std::fs::create_dir_all(dead.join("cfg")).unwrap();
        std::fs::write(dead.join(LOCK), b"").unwrap();
        std::fs::write(dead.join("cfg").join("mcp.json"), b"{}").unwrap();
        // Made by a version that left no lock, and things that are not a run directory.
        let old = temp.join(format!("model-gateway-{}", tag(3)));
        std::fs::create_dir_all(&old).unwrap();
        let other = temp.join("model-gateway-test-1-2-3");
        std::fs::create_dir_all(&other).unwrap();
        let file = temp.join(format!("model-gateway-{}", tag(4)));
        std::fs::write(&file, b"").unwrap();

        // Left by the versions that were called kweb-bridge, under the same rule: one with a lock
        // nobody holds, one with a lock that is held (an old version still running), one without.
        let old_name = |n: u8| temp.join(format!("kweb-bridge-{}", tag(n)));
        let (old_dead, old_live, old_plain) = (old_name(5), old_name(6), old_name(7));
        for dir in [&old_dead, &old_live, &old_plain] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(old_dead.join(LOCK), b"").unwrap();
        let held = crate::keys::lock_file(&old_live.join(LOCK), None).unwrap().unwrap();

        assert_eq!(sweep_in(&temp, hour, SETTLE), 0, "nothing is old enough to be looked at or removed");
        assert!(dead.exists() && old.exists() && old_dead.exists() && old_plain.exists());
        assert_eq!(sweep_in(&temp, hour, none), 2, "the ones whose gateway is gone, of either name");
        assert!(!dead.exists() && live.cfg.join("mcp.json").exists() && old.exists());
        assert!(!old_dead.exists() && old_live.exists() && old_plain.exists());
        assert_eq!(sweep_in(&temp, none, none), 2, "without a lock file: by age, as before");
        assert!(!old.exists() && live.work.exists() && other.exists() && file.exists());
        assert!(!old_plain.exists() && old_live.exists(), "a held lock keeps an old-named directory too");
        drop(held);
        // On Unix a process that another test is just starting has the lock too, until it runs its own
        // program.
        let since = std::time::Instant::now();
        while sweep_in(&temp, hour, none) == 0 {
            assert!(since.elapsed() < Duration::from_secs(10), "the lock is still held");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!old_live.exists());
        // Still locked after being looked at three times; gone with its run.
        assert!(matches!(crate::keys::lock_file(&live.root.join(LOCK), None), Ok(None)));
        let root = live.root.clone();
        drop(live);
        assert!(!root.exists());
        let _ = std::fs::remove_dir_all(temp);
    }

    /// On Windows a run's files are this account's alone: after `restrict`, what is written
    /// into the directory has one entry, inherited from the directory, and none from above it.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_runs_files_are_this_accounts_alone_on_windows() {
        use crate::keys::tests::acl_of;
        let temp = std::env::temp_dir().join(format!("gateway-acl-{}", crate::secret::random_hex(6).unwrap()));
        std::fs::create_dir_all(&temp).unwrap();
        let dir = RunDir::create_in(&temp, &"c".repeat(32)).unwrap();
        assert!(acl_of(&dir.cfg).len() > 1, "as made, it has what the temporary directory gives it");
        dir.restrict().await;
        let secret = dir.write_private("mcp.json", b"{}").unwrap();
        let top = acl_of(&dir.root);
        assert!(top.len() == 1 && top[0].ends_with(":(OI)(CI)(F)"), "{top:?}");
        for path in [&secret, &dir.cfg, &dir.work, &dir.root.join(LOCK)] {
            let entries = acl_of(path);
            assert_eq!(entries.len(), 1, "{path:?}: {entries:?}");
            assert!(entries[0].contains("(I)") && entries[0].ends_with("(F)"), "{entries:?}");
            assert_eq!(entries[0].split(':').next(), top[0].split(':').next(), "the same account");
        }
        // The gateway and what it starts still read and write there, and it can be removed.
        assert_eq!(std::fs::read(&secret).unwrap(), b"{}");
        let root = dir.root.clone();
        dir.remove().await;
        assert!(!root.exists());
        let _ = std::fs::remove_dir_all(temp);
    }

    #[test]
    fn mcp_config_names_the_loopback_endpoint() {
        let cfg = mcp_config_json(4242, "abc", &Secret::new("s3cret".into()));
        let v: serde_json::Value = serde_json::from_str(&cfg).unwrap();
        assert_eq!(v["mcpServers"]["app"]["url"], "http://127.0.0.1:4242/mcp/abc");
        assert_eq!(v["mcpServers"]["app"]["headers"]["Authorization"], "Bearer s3cret");
    }
}
