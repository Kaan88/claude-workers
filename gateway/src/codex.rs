//! The second CLI: OpenAI's Codex CLI (`codex exec --json`), started as safely as it allows.
//!
//! What `cli` does for the Claude CLI is done here for Codex: its arguments, its scrubbed
//! environment, and its output lines turned into the [`CliEvent`]s the run actor already
//! handles. Codex has no single switch that takes every built-in tool away (Claude's
//! `--tools ""`), so the lock-down is a list of switches, each of which was seen to do its part
//! with codex-cli 0.170.0 (see the README's safety model): a read-only sandbox that never asks,
//! no web search, and every feature off that reaches the host or the network. The user's
//! `config.toml` and rules are not read. Images and opt-in tool usage runs keep a rollout in their private
//! temporary home for the lifetime of the run. Authenticated text sessions can
//! retain that private home between user turns, until eviction or expiry.
//!
//! Nothing of a request reaches the command line: the conversation goes to standard input, the
//! system prompt and the images into files of the run's private directory (only their paths
//! are arguments), and the run's MCP secret into the child's environment.
//!
//! Two things differ from Claude's stream, and the actor knows them. Codex writes whole
//! messages, never pieces of one. And its output does not say which tool the model called in a
//! way that could be matched to the MCP request (the two share no id), so for a Codex run the
//! MCP request itself is the model's tool call: its name and its arguments (see `run`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::config::valid_model_name;
use crate::effort::LEVELS as EFFORTS;
use crate::image::Image;
use crate::openai::{Content, Part};
use crate::stream::{CliEvent, InputState, Refused, Usage, MAX_ARGUMENTS};

/// The variable the run's MCP secret travels in. Codex is told its name
/// (`bearer_token_env_var`), never its value.
pub const SECRET_ENV: &str = "MODEL_GATEWAY_MCP_SECRET";

/// The features switched off, each by `--disable`. Together with the read-only sandbox they
/// leave the model no shell, no file access, no network and no helpers of Codex's own.
/// `code_mode_host` is not in the list and must not be: every current model reaches its tools,
/// the gateway's MCP tools included, only through it.
pub const DISABLED: [&str; 16] = [
    "shell_tool",
    "unified_exec",
    "plugins",
    "apps",
    "goals",
    "multi_agent",
    "sleep_tool",
    "view_image",
    "hooks",
    "skill_search",
    "tool_suggest",
    "browser_use",
    "browser_use_external",
    "computer_use",
    "in_app_browser",
    "workspace_dependencies",
];

/// The arguments that make Codex print its model catalog, as JSON on standard output.
pub const CATALOG_ARGS: [&str; 2] = ["debug", "models"];

/// The longest wait for the catalog. It takes about 50 ms with codex-cli 0.173.0.
pub const CATALOG_WAIT: Duration = Duration::from_secs(20);

/// The most bytes of catalog taken (0.173.0's is about 840 KB).
pub const CATALOG_MAX: usize = 16 * 1024 * 1024;

/// Codex's model catalog as a run gets it: the catalog Codex itself printed (`codex debug
/// models`), with what the switches no longer take away taken out of every model.
///
/// - `multi_agent_version`: from codex-cli 0.173.0 a model whose catalog entry has `v2` gets the
///   `collaboration` tools (`spawn_agent`, `followup_task`, `wait_agent`, ...) and a developer
///   message that makes it "the primary agent in a team of agents", whatever `--disable
///   multi_agent` says. A model then started sub-agents inside Codex, on the gateway's machine,
///   instead of calling the client's own sub-agent tool; their tool calls reached the client as
///   the model's own. Without the field a model gets none of it (a `v1` model's tools are those
///   `multi_agent` switches off).
/// - `apply_patch_tool_type`: null takes Codex's own `apply_patch` away. The read-only sandbox
///   refused every call of it, but a model that had it tried to edit files on the gateway's
///   machine instead of with the client's tools.
///
/// None: what Codex printed is not a catalog (no object with a non-empty list of model objects).
pub fn locked_catalog(raw: &[u8]) -> Option<Vec<u8>> {
    let mut catalog: Value = serde_json::from_slice(raw).ok()?;
    let models = catalog.get_mut("models")?.as_array_mut().filter(|m| !m.is_empty())?;
    for model in models {
        let model = model.as_object_mut()?;
        model.remove("multi_agent_version");
        model.insert("apply_patch_tool_type".into(), Value::Null);
    }
    serde_json::to_vec(&catalog).ok()
}

/// The faster tiers a model can be offered in: the ending of its name and Codex's tier id
/// (`service_tiers` in the catalog; seen with codex-cli 0.179.0).
pub const TIERS: [(&str, &str); 2] = [("fast", "priority"), ("ultrafast", "ultrafast")];

/// Offers the faster versions of a Codex model beside it, under names of their own: they use more
/// of the plan, so a key limited to certain models gets them only when it names them.
pub(crate) fn offer_tiers(cfg: &mut crate::config::Config, model: &str, reserved: impl Fn(&str) -> bool) {
    if !cfg.is_codex(model) || cfg.codex_tiers.contains_key(model) {
        return;
    }
    let Some(limits) = cfg.model_limits.get(model).copied() else { return };
    let upstream = cfg.upstream_models.get(model).map_or(model, String::as_str).to_owned();
    let mut before = model.to_owned();
    for (i, (ending, tier)) in TIERS.iter().enumerate() {
        let name = format!("{model}-{ending}");
        if limits.tiers & (1 << i) == 0 || !valid_model_name(&name) || cfg.models.contains(&name) || reserved(&name) {
            continue;
        }
        let limits = crate::openai::ModelLimits { tiers: 0, ..limits };
        crate::discovery::insert(cfg, "Codex", &name, limits);
        // Model lists show them right after the model they belong to.
        for list in [&mut cfg.models, &mut cfg.codex_models] {
            list.retain(|m| *m != name);
            let at = list.iter().position(|m| *m == before).map_or(list.len(), |i| i + 1);
            list.insert(at, name.clone());
        }
        before.clone_from(&name);
        cfg.upstream_models.insert(name.clone(), upstream.clone());
        cfg.codex_tiers.insert(name, tier);
    }
}

pub(crate) async fn load_limits(cfg: &mut crate::config::Config, env: &[(OsString, OsString)]) {
    let Some(path) = &cfg.codex else { return };
    let Ok(id) = crate::secret::random_hex(16) else { return };
    let Ok(dir) = crate::cli::RunDir::create(&id) else { return };
    let Ok(raw) = crate::run::codex_catalog(path, env, &dir.work).await else { return };
    let Ok(v) = serde_json::from_slice::<Value>(&raw) else { return };
    let Some(entries) = v["models"].as_array() else { return };
    let slugs: std::collections::HashSet<_> = entries
        .iter()
        .filter(|entry| entry["visibility"] != "hide")
        .filter_map(|entry| entry["slug"].as_str())
        .collect();
    for entry in entries {
        let Some(model) = entry["slug"].as_str().filter(|m| cfg.is_codex(m)) else { continue };
        cfg.model_limits.insert(model.to_owned(), catalog_limits(entry));
    }
    for model in cfg.codex_models.clone() {
        offer_tiers(cfg, &model, |name| slugs.contains(name));
    }
}

pub(crate) fn catalog_limits(entry: &Value) -> crate::openai::ModelLimits {
    use crate::openai::ModelLimits;
    let context = ModelLimits::reported(entry, &["context_window"]).and_then(|n| {
        match entry.get("effective_context_window_percent") {
            None | Some(Value::Null) => Some(n),
            Some(percent) => percent.as_u64().filter(|p| (1..=100).contains(p)).map(|p| n * p / 100).filter(|n| *n > 0),
        }
    });
    let offered = |id: &str| entry["service_tiers"].as_array().is_some_and(|all| all.iter().any(|t| t["id"] == id));
    let tiers = TIERS.iter().enumerate().filter(|(_, (_, id))| offered(id)).fold(0, |bits, (i, _)| bits | 1 << i);
    ModelLimits {
        tiers,
        context,
        output: ModelLimits::reported(entry, &["max_output_tokens"]),
        effort: crate::effort::Profile::codex(entry),
    }
}

/// Codex's setting for how long the model's script (`exec`, from which it calls the client's
/// tools) runs before Codex hands the turn back to the model while the script goes on. Its
/// default is 30 s (seen with codex-cli 0.179.0): for a client tool that took longer Codex asked
/// the model again, with the whole conversation, only to be told to `wait`, and again each time
/// that wait ran out. The setting does not switch the `code_mode` feature on (`codex features
/// list` with it says so).
pub const EXEC_YIELD: &str = "features.code_mode.default_exec_yield_time_ms";

/// [`EXEC_YIELD`] as the value of a `-c`: 30 s later than Codex's own limit for a tool call, so a
/// script that waits for one of the client's tools ends with the tool's result, or through that
/// limit, and not by handing the turn back.
pub fn exec_yield(tool_timeout: Duration) -> String {
    format!("{EXEC_YIELD}={}", (tool_timeout + Duration::from_secs(30)).as_millis())
}

/// The gateway's MCP endpoint for one run, as Codex is told of it.
#[derive(Debug, Clone, Copy)]
pub struct Endpoint<'a> {
    pub port: u16,
    pub run_id: &'a str,
    /// How long Codex waits for a tool's result: later than the gateway gives up on the client's
    /// results (see `cli::mcp_tool_timeout`). Its own default is 60 s.
    pub tool_timeout: Duration,
    /// Whether the run gets [`EXEC_YIELD`]: only when this Codex took it with the catalog (see
    /// `run::codex_catalog_with`). Codex ends at once over a setting it does not know.
    pub late_yield: bool,
}

pub struct Session<'a> {
    pub work: &'a Path,
    pub private_home: Option<&'a Path>,
    /// `codex app-server` in the place of `codex exec`: it takes the user's words in the middle
    /// of a turn.
    pub app_server: bool,
    /// The service tier to ask for. None: Codex's default.
    pub tier: Option<&'a str>,
}

/// A string as a TOML basic string: the value of a `-c key=value` is read as TOML, and a
/// Windows path's backslashes would otherwise be read as escapes.
fn toml_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Codex's arguments. `session.work` is the run's empty working directory, `catalog` the file that holds
/// the [`locked_catalog`], `system` the file that holds the system prompt, `images` the files
/// of the prompt's images. The model reaches the command line only when it looks like a model
/// name and the effort only when it is one of [`EFFORTS`]. None: a path cannot be written as
/// text (it could not be named in a `-c` value).
pub fn arguments(
    session: Session<'_>,
    model: &str,
    effort: Option<&str>,
    catalog: &Path,
    system: Option<&Path>,
    endpoint: Option<Endpoint<'_>>,
    images: &[PathBuf],
) -> Option<Vec<OsString>> {
    // The app-server has no switch to leave the user's config and rules unread. It only ever runs
    // in a private home, which holds neither (see `prepare_private_home`).
    let app_server = session.app_server;
    if app_server && session.private_home.is_none() {
        return None;
    }
    let mut args: Vec<OsString> = if app_server {
        vec!["app-server".into()]
    } else {
        ["exec", "-", "--json", "--skip-git-repo-check", "--ignore-user-config", "--ignore-rules"]
            .into_iter()
            .map(OsString::from)
            .collect()
    };
    if session.private_home.is_none() {
        args.push("--ephemeral".into());
    }
    if !app_server {
        args.extend(["-C".into(), session.work.as_os_str().to_owned()]);
    }
    let set = |args: &mut Vec<OsString>, key: &str, value: &str| {
        args.push("-c".into());
        args.push(format!("{key}={value}").into());
    };
    set(&mut args, "sandbox_mode", "\"read-only\"");
    set(&mut args, "approval_policy", "\"never\"");
    set(&mut args, "web_search", "\"disabled\"");
    // The sandbox and approval settings above stay in force, but the model is not told of them, nor of the
    // run's empty working directory: it would take them for the client's, and refuse to write a file or run a
    // command that the client's own tools would do on the client's machine (seen with 0.173.0).
    set(&mut args, "include_permissions_instructions", "false");
    set(&mut args, "include_environment_context", "false");
    for feature in DISABLED {
        args.push("--disable".into());
        args.push(feature.into());
    }
    // In the place of Codex's own catalog: what no switch takes away is not in it.
    set(&mut args, "model_catalog_json", &toml_string(catalog.to_str()?));
    if !app_server && valid_model_name(model) {
        args.push("-m".into());
        args.push(model.into());
    }
    if let Some(level) = effort.filter(|e| EFFORTS.contains(e)) {
        set(&mut args, "model_reasoning_effort", &toml_string(level));
    }
    if let Some(tier) = session.tier {
        set(&mut args, "service_tier", &toml_string(tier));
    }
    if let Some(path) = system {
        // It takes the place of Codex's own base instructions (seen with 0.170.0).
        set(&mut args, "model_instructions_file", &toml_string(path.to_str()?));
    }
    if let Some(endpoint) = endpoint {
        // The run id is in the address and is no secret; the secret is in the environment.
        let url = format!("http://127.0.0.1:{}/mcp/{}", endpoint.port, endpoint.run_id);
        set(&mut args, "mcp_servers.app.url", &toml_string(&url));
        set(&mut args, "mcp_servers.app.bearer_token_env_var", &toml_string(SECRET_ENV));
        set(&mut args, "mcp_servers.app.tool_timeout_sec", &endpoint.tool_timeout.as_secs().to_string());
        // Without it every call fails: "requires approval, but approval policy is never".
        set(&mut args, "mcp_servers.app.default_tools_approval_mode", "\"approve\"");
        if endpoint.late_yield {
            args.push("-c".into());
            args.push(exec_yield(endpoint.tool_timeout).into());
        }
    }
    // `-i` takes every argument that follows it, so the images come last. The app-server gets them
    // with the prompt (see `App`).
    for image in images.iter().filter(|_| !app_server) {
        args.push("-i".into());
        args.push(image.as_os_str().to_owned());
    }
    Some(args)
}

/// Keep all restrictions before the subcommand: `resume` itself does not take
/// the working directory or the ignore-user-config switches.
pub(crate) fn session_args(args: &mut Vec<OsString>, thread: Option<&str>) -> Option<()> {
    if args.iter().any(|arg| arg == "--ephemeral") {
        return None;
    }
    let before_images = args.iter().position(|arg| arg == "-i").unwrap_or(args.len());
    args.splice(before_images..before_images, ["-c".into(), "model_auto_compact_token_limit=10000000".into()]);
    if args.first().is_some_and(|a| a == "app-server") {
        // Its thread is named in a request (see `App`).
        return Some(());
    }
    if let Some(id) = thread {
        if !valid_thread_id(id) || id.starts_with('-') || args.get(1)? != "-" {
            return None;
        }
        args.remove(1);
        args.extend(["resume".into(), id.into(), "-".into()]);
    }
    Some(())
}

/// Codex's whole environment but for the run's secret: what the Claude CLI gets of the
/// gateway's own variables (the search path, the home and temporary directories, the locale),
/// with `CODEX_HOME`, where Codex keeps its login, in the place of Claude's directory. No
/// credential and none of the Claude CLI's own settings.
pub fn child_env(source: &dyn Fn(&str) -> Option<OsString>) -> Vec<(OsString, OsString)> {
    crate::cli::PASSED_ON
        .iter()
        .map(|name| if *name == "CLAUDE_CONFIG_DIR" { "CODEX_HOME" } else { name })
        .filter_map(|name| source(name).map(|v| (OsString::from(name), v)))
        .collect()
}

/// Set up a Codex home inside the run directory. Codex 0.173 resolves auth symlinks before
/// atomically refreshing the login. Its lock must also be shared with runs using the real home.
/// A platform that cannot share these files can keep using the original home in ephemeral mode.
pub(crate) fn prepare_private_home(path: &Path, env: &[(OsString, OsString)]) -> std::io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::symlink as link_file;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_file as link_file;

    let login = home(&|name| env.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone()))
        .ok_or_else(|| std::io::Error::other("Codex home is unavailable"))?;
    let login = std::path::absolute(login)?;
    std::fs::create_dir(path)?;
    let auth = login.join("auth.json");
    if auth.try_exists()? {
        link_file(login.join("auth.lock"), path.join("auth.lock"))?;
        link_file(auth, path.join("auth.json"))?;
    }
    Ok(())
}

/// Codex 0.179.0: protocol::user_input::MAX_USER_INPUT_TEXT_CHARS. Exec uses an
/// in-process app-server and sends it a turn/start too.
pub(crate) const MAX_INPUT_CHARS: usize = 1 << 20;
pub(crate) const INPUT_TOO_LONG: &str =
    "prompt is too long: Codex accepts at most 1048576 characters of input text; compact the conversation and try again";

pub(crate) fn text_fits(text: &str) -> bool {
    text.len() <= MAX_INPUT_CHARS || text.chars().take(MAX_INPUT_CHARS + 1).count() <= MAX_INPUT_CHARS
}

/// The text of the prompt and its images, in order. Codex takes images as files beside the
/// text, so each one's place in the text is marked by its number.
pub fn prompt(content: &Content) -> (String, Vec<Image>) {
    let mut text = String::new();
    let mut images = Vec::new();
    for part in &content.plain().0 {
        match part {
            Part::Text(t) | Part::Words(t) | Part::Relayed(t) | Part::Note(t) | Part::Unclear(t) => text.push_str(t),
            Part::Image(image) => {
                images.push(image.clone());
                text.push_str(&format!("[image {}]", images.len()));
            }
        }
    }
    (text, images)
}

/// One run's talk with `codex app-server`: JSON-RPC, a line each, over its standard streams (seen
/// with codex-cli 0.179.0). It starts or resumes one thread and runs one turn in it. While the
/// turn waits for a tool, `turn/steer` adds a user message that the model gets before its next
/// step. The process ends by itself when its standard input does.
#[derive(Debug)]
struct App {
    /// The `turn/start` request, until the thread it names is known.
    turn_start: Option<Value>,
    turn: Option<String>,
    /// The thread it was told to go on in.
    resume: Option<String>,
    /// All tokens of the thread so far, earlier turns included. None until Codex has told them.
    total: Option<Usage>,
    /// Why the turn is failing, when Codex said so before its end.
    refused: Option<Refused>,
    steers: u32,
}

const APP_INIT: &str = "init";
const APP_THREAD: &str = "thread";
const APP_TURN: &str = "turn";

fn app_text(text: &str) -> Value {
    serde_json::json!({"type": "text", "text": text, "text_elements": []})
}

/// The first lines for `codex app-server`, and the reader of what it answers. `images` are the
/// files of the prompt's images, `resume` the thread to go on in.
pub(crate) fn app_server(
    model: &str,
    work: &Path,
    text: &str,
    images: &[PathBuf],
    resume: Option<&str>,
) -> (String, Translator) {
    use serde_json::json;
    let mut thread = json!({"cwd": work, "sandbox": "read-only", "approvalPolicy": "never"});
    if valid_model_name(model) {
        thread["model"] = model.into();
    }
    let method = match resume {
        Some(id) => {
            thread["threadId"] = id.into();
            thread["excludeTurns"] = true.into();
            "thread/resume"
        }
        None => "thread/start",
    };
    let client = json!({"name": "model-gateway", "version": env!("CARGO_PKG_VERSION")});
    let first = [
        json!({"id": APP_INIT, "method": "initialize", "params": {"clientInfo": client}}),
        json!({"method": "initialized"}),
        json!({"id": APP_THREAD, "method": method, "params": thread}),
    ];
    let mut input = vec![app_text(text)];
    input.extend(images.iter().map(|path| json!({"type": "localImage", "path": path})));
    let turn_start = Some(json!({"id": APP_TURN, "method": "turn/start", "params": {"input": input}}));
    let resume = resume.map(str::to_owned);
    let app = App { turn_start, turn: None, resume, total: None, refused: None, steers: 0 };
    let lines = first.iter().map(|line| format!("{line}\n")).collect();
    (lines, Translator { app: Some(app), ..Translator::default() })
}

/// The app-server's counters, by their names there.
fn app_counts(value: &Value) -> Usage {
    let n = |k: &str| value[k].as_u64().unwrap_or(0);
    Usage {
        input: n("inputTokens").saturating_sub(n("cachedInputTokens")),
        cache_read: n("cachedInputTokens"),
        cache_creation: n("cacheWriteInputTokens"),
        output: n("outputTokens"),
        thinking: n("reasoningOutputTokens"),
        ..Usage::default()
    }
}

// codex-rs/protocol/src/error.rs (0.177.4). Only a terminal failure counts;
// retryable rate-limit notices and model text never come through here.
fn refusal(error: &Value) -> Option<Refused> {
    if let Some(max) = input_limit(error) {
        return Some(Refused::CodexInputTooLong(max));
    }
    let limit = || Refused::UsageLimit(error["resets_at"].as_u64().or_else(|| error["resetsAt"].as_u64()));
    match error["codexErrorInfo"].as_str() {
        Some("contextWindowExceeded") => return Some(Refused::TooLong),
        Some("usageLimitExceeded") => return Some(limit()),
        Some("serverOverloaded") => return Some(Refused::Capacity),
        _ => {}
    }
    match error["code"].as_str() {
        Some("context_length_exceeded") => return Some(Refused::TooLong),
        Some("usage_limit_reached" | "insufficient_quota") => return Some(limit()),
        Some("server_overloaded") => return Some(Refused::Capacity),
        _ => {}
    }
    let message = error["message"].as_str()?.trim();
    if message.starts_with("Codex ran out of room in the model's context window.") {
        return Some(Refused::TooLong);
    }
    if message == "Quota exceeded. Check your plan and billing details."
        || ["You’ve hit your usage limit", "You've hit your usage limit"]
            .iter()
            .any(|prefix| message.strip_prefix(prefix).is_some_and(|s| s.starts_with('.') || s.starts_with(" for ")))
    {
        return Some(limit());
    }
    None
}

// Prefer the structured error. A CLI that only exposes the message (as exec can)
// must match the entire sentence, with a numeric limit, not arbitrary error text.
fn input_limit(error: &Value) -> Option<u64> {
    let data = &error["data"];
    if data["input_error_code"] == "input_too_large" {
        return Some(data["max_chars"].as_u64().filter(|n| *n > 0).unwrap_or(MAX_INPUT_CHARS as u64));
    }
    if error["code"].as_i64().is_some_and(|code| code != -32602) {
        return None;
    }
    let chars = error["message"]
        .as_str()?
        .trim()
        .strip_prefix("Input exceeds the maximum length of ")?
        .strip_suffix(" characters.")?;
    chars.parse::<u64>().ok().filter(|n| *n > 0)
}

/// Emit one public summary block. The app-server's separate content field is private.
fn summary(text: String) -> Vec<CliEvent> {
    if text.is_empty() {
        return Vec::new();
    }
    vec![CliEvent::Thinking { index: 0, text }, CliEvent::BlockStop { index: 0 }]
}

pub(crate) fn counts(value: &Value) -> Usage {
    let n = |k: &str| value[k].as_u64().unwrap_or(0);
    Usage {
        input: n("input_tokens").saturating_sub(n("cached_input_tokens")),
        cache_read: n("cached_input_tokens"),
        cache_creation: n("cache_write_input_tokens"),
        output: n("output_tokens"),
        thinking: n("reasoning_output_tokens"),
        ..Usage::default()
    }
}

/// Reads Codex's output lines.
#[derive(Debug, Default)]
pub struct Translator {
    thread: Option<String>,
    image_tool: ImageTool,
    /// The run is one of `codex app-server`.
    app: Option<App>,
    /// Lines for the app-server's standard input.
    pub(crate) outgoing: Vec<String>,
}

impl Translator {
    /// The line that gives the turn a message of the user's, and its id: the CLI's answer to it
    /// comes as [`CliEvent::Input`]. None when no turn is going on that could take one.
    pub(crate) fn steer(&mut self, words: &Content) -> Option<(String, String)> {
        let app = self.app.as_mut()?;
        app.steers += 1;
        let id = format!("steer-{}", app.steers);
        let plain = words.plain();
        let input: Vec<Value> = plain
            .0
            .iter()
            .map(|part| match part {
                Part::Text(t) | Part::Words(t) | Part::Relayed(t) | Part::Note(t) | Part::Unclear(t) => app_text(t),
                Part::Image(i) => {
                    let url = format!("data:{};base64,{}", i.media_type, i.data());
                    serde_json::json!({"type": "image", "url": url})
                }
            })
            .collect();
        let params = serde_json::json!({"threadId": self.thread.as_ref()?, "expectedTurnId": app.turn.as_ref()?,
            "input": input});
        let line = serde_json::json!({"id": id, "method": "turn/steer", "params": params});
        Some((id, format!("{line}\n")))
    }

    /// One line of `codex app-server`, as [`Translator::line`] reads one of `codex exec --json`.
    fn app_line(&mut self, v: &Value) -> Vec<CliEvent> {
        let failed = || vec![CliEvent::Result { is_error: true, text: None }];
        let Some(app) = self.app.as_mut() else { return Vec::new() };
        let Some(method) = v["method"].as_str() else {
            if v.get("result").is_none() {
                return refusal(&v["error"]).map(CliEvent::Refused).into_iter().chain(failed()).collect();
            }
            match v["id"].as_str().unwrap_or_default() {
                APP_THREAD => {
                    let asked = |id: &&str| app.resume.as_deref().is_none_or(|resume| resume == *id);
                    let thread = v["result"]["thread"]["id"].as_str().filter(|id| valid_thread_id(id)).filter(asked);
                    let (Some(thread), Some(mut start)) = (thread, app.turn_start.take()) else { return failed() };
                    start["params"]["threadId"] = thread.into();
                    self.thread = Some(thread.to_owned());
                    self.outgoing.push(format!("{start}\n"));
                }
                APP_TURN => app.turn = v["result"]["turn"]["id"].as_str().map(str::to_owned),
                APP_INIT => {}
                // Taken into another turn than the one that waits, or into none.
                _ if app.turn.is_none() || v["result"]["turnId"].as_str() != app.turn.as_deref() => return failed(),
                steer => return vec![CliEvent::Input { id: steer.to_owned(), state: InputState::Started }],
            }
            return Vec::new();
        };
        if let Some(id) = v.get("id") {
            // It asks its client for something (an approval, an answer of the user's): there is
            // nobody to ask, and no answer would leave the turn waiting.
            let error = serde_json::json!({"code": -32601, "message": "not supported"});
            self.outgoing.push(format!("{}\n", serde_json::json!({"id": id, "error": error})));
            return Vec::new();
        }
        let params = &v["params"];
        if params["threadId"].as_str() != self.thread.as_deref() {
            return Vec::new();
        }
        // Of another turn of the thread.
        let turn = params["turnId"].as_str().or_else(|| params["turn"]["id"].as_str());
        if turn.is_some() && app.turn.is_some() && turn != app.turn.as_deref() {
            return Vec::new();
        }
        match method {
            "turn/started" => {
                app.turn = app.turn.take().or_else(|| turn.map(str::to_owned));
                vec![CliEvent::MessageStart { usage: Usage::default(), model: None }]
            }
            "thread/tokenUsage/updated" => {
                app.total = Some(app_counts(&params["tokenUsage"]["total"]));
                Vec::new()
            }
            "error" if params["willRetry"] != true => {
                if let Some(why) = refusal(&params["error"]) {
                    app.refused = Some(why.with_reset_from(app.refused));
                }
                Vec::new()
            }
            "item/completed" => {
                let item = &params["item"];
                match (item["type"].as_str(), item["text"].as_str()) {
                    (Some("agentMessage"), Some(text)) if !text.is_empty() => vec![CliEvent::Text(text.to_owned())],
                    (Some("reasoning"), _) => summary(
                        item["summary"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join("\n\n"),
                    ),
                    _ => Vec::new(),
                }
            }
            "turn/completed" => {
                app.turn = None;
                let turn = &params["turn"];
                // Without a total the thread is not kept: its next turn would pay for this one too.
                let usage = app.total.map(|usage| CliEvent::MessageEnd {
                    stop_reason: "end_turn".into(),
                    usage,
                    safety_category: None,
                });
                if turn["status"] == "completed" {
                    return usage.into_iter().chain([CliEvent::Result { is_error: false, text: None }]).collect();
                }
                let refused = refusal(&turn["error"])
                    .map(|why| why.with_reset_from(app.refused))
                    .or(app.refused)
                    .map(CliEvent::Refused);
                usage.into_iter().chain(refused).chain(failed()).collect()
            }
            _ => Vec::new(),
        }
    }

    /// One line of `codex exec --json` as the events the actor handles. A message comes whole
    /// (`Text`); the end of the turn is the end of the one model turn the gateway sees
    /// (`MessageEnd` with the turn's whole usage) and of the run (`Result`). The stream's own
    /// `mcp_tool_call` items are not tool calls here (the MCP request is), and neither a notice
    /// (an item of type `error`) nor a top-level `error` (a dropped stream that is tried again,
    /// or the last word before a failed exit) decides anything: `turn.failed` or the exit does.
    pub fn line(&mut self, line: &str) -> Vec<CliEvent> {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return Vec::new() };
        if self.app.is_some() {
            return self.app_line(&v);
        }
        match v.get("type").and_then(Value::as_str) {
            Some("thread.started") => {
                let id = v.get("thread_id").and_then(Value::as_str).filter(|id| valid_thread_id(id));
                if self.thread.is_none() {
                    self.thread = id.map(str::to_owned);
                }
                Vec::new()
            }
            Some("turn.started") => {
                self.image_tool = ImageTool::default();
                vec![CliEvent::MessageStart { usage: Usage::default(), model: None }]
            }
            Some("item.completed") => {
                let item = &v["item"];
                let field = |k: &str| item[k].as_str();
                if matches!(field("type"), Some("image_generation" | "image_generation_call"))
                    || field("type") == Some("mcp_tool_call") && field("tool") == Some("image_gen")
                {
                    match field("status") {
                        Some("completed") => self.image_tool.completed = true,
                        Some("failed") => {
                            if let Some(stage) = moderation_error(&item["error"]) {
                                self.image_tool.moderation = Some(stage.in_failed_tool());
                            }
                        }
                        _ => {}
                    }
                }
                match (field("type"), field("text")) {
                    (Some("agent_message"), Some(text)) if !text.is_empty() => vec![CliEvent::Text(text.to_owned())],
                    (Some("reasoning"), Some(text)) => summary(text.to_owned()),
                    _ => Vec::new(),
                }
            }
            Some("turn.completed") => {
                let usage = counts(&v["usage"]);
                vec![
                    CliEvent::MessageEnd { stop_reason: "end_turn".into(), usage, safety_category: None },
                    CliEvent::Result { is_error: false, text: None },
                ]
            }
            Some("turn.failed") => {
                let error = &v["error"];
                let mut events = Vec::new();
                if let Some(stage) = moderation_error(error) {
                    let stage = if error["message"]
                        .as_str()
                        .is_some_and(|text| text.to_ascii_lowercase().starts_with("image generation failed:"))
                    {
                        stage.in_failed_tool()
                    } else {
                        stage
                    };
                    if stage != ModerationStage::Unknown || self.image_tool.moderation.is_none() {
                        self.image_tool.moderation = Some(stage);
                    }
                    events.push(CliEvent::Refused(Refused::ImageContentPolicy));
                } else if let Some(reason) = refusal(error) {
                    events.push(CliEvent::Refused(reason));
                }
                events.push(CliEvent::Result { is_error: true, text: None });
                events
            }
            _ => Vec::new(),
        }
    }

    /// The id Codex gave the run's thread, once it said it.
    pub fn thread(&self) -> Option<&str> {
        self.thread.as_deref()
    }

    pub(crate) fn image_tool(&self) -> ImageTool {
        self.image_tool
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModerationStage {
    Input,
    Output,
    Unknown,
}

impl ModerationStage {
    fn in_failed_tool(self) -> Self {
        match self {
            Self::Unknown => Self::Output,
            stage => stage,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ImageTool {
    completed: bool,
    moderation: Option<ModerationStage>,
}

impl ImageTool {
    pub(crate) fn moderation(self, model_text: &str) -> Option<ModerationStage> {
        let stage = match self.moderation {
            Some(ModerationStage::Input | ModerationStage::Output) => self.moderation,
            _ => image_moderation(model_text).or(self.moderation),
        };
        if self.completed && stage == Some(ModerationStage::Input) {
            return Some(ModerationStage::Unknown);
        }
        stage
    }
}

fn moderation_error(error: &Value) -> Option<ModerationStage> {
    let text = error["message"].as_str().or_else(|| error.as_str()).and_then(image_moderation);
    let reported = match error["moderation_details"]["moderation_stage"].as_str() {
        Some("input") => Some(ModerationStage::Input),
        Some("output") => Some(ModerationStage::Output),
        _ => None,
    };
    reported.or(text).or_else(|| {
        matches!(error["code"].as_str(), Some("moderation_blocked" | "content_policy_violation"))
            .then_some(ModerationStage::Unknown)
    })
}

fn image_moderation(text: &str) -> Option<ModerationStage> {
    let text = text.to_ascii_lowercase().replace('’', "'");
    let mut blocked = false;
    let mut input = false;
    let mut output = false;
    let mut blocked_prompt = false;
    let mut blocked_output = false;
    for sentence in text.split(['.', '\n', '!', '?']) {
        if !image_policy_blocked(sentence) {
            continue;
        }
        blocked = true;
        for word in sentence.split(|c: char| !c.is_ascii_alphabetic()) {
            input |= matches!(word, "input" | "prompt" | "request");
            output |= word == "output";
        }
        output |= ["generated image", "generated picture", "picture it made", "result was blocked", "tool's result"]
            .iter()
            .any(|phrase| sentence.contains(phrase));
        blocked_prompt |= ["flagged the prompt", "rejected the prompt", "prompt was rejected", "prompt was blocked"]
            .iter()
            .any(|phrase| sentence.contains(phrase));
        // A refusal can name the blocked output and then suggest changing the prompt.
        blocked_output |= ["flagged the output", "filter blocked output", "filter blocked the output"]
            .iter()
            .any(|phrase| sentence.contains(phrase));
    }
    if blocked_prompt || blocked_output {
        (input, output) = (blocked_prompt, blocked_output);
    }
    blocked.then_some(match (input, output) {
        (true, false) => ModerationStage::Input,
        (false, true) => ModerationStage::Output,
        _ => ModerationStage::Unknown,
    })
}

/// Matches explicit refusals from the image tool or the model's answer, including the
/// `tools safety filter blocked output` reported by Codex.
fn image_policy_blocked(text: &str) -> bool {
    let flagged_for_policy = || {
        let Some((before, after)) = text.split_once("flagged ") else { return false };
        if matches!(before.split_whitespace().next_back(), Some("not" | "never")) {
            return false;
        }
        let Some(category) = after.strip_prefix("for ").or_else(|| after.split_once(" for ").map(|(_, c)| c)) else {
            return false;
        };
        let category = category.trim_start_matches(['\'', '"']);
        let first = category.split(|c: char| !c.is_ascii_alphanumeric() && c != '-').next();
        matches!(
            first,
            Some("violence" | "violent" | "sexual" | "nudity" | "self-harm" | "hate" | "harassment" | "safety")
        ) || category.starts_with("graphic violence")
            || category.starts_with("content policy")
    };
    if flagged_for_policy() {
        return true;
    }
    [
        "content_policy_violation",
        "moderation_blocked",
        "content policy violation",
        "safety policy violation",
        "safety filter blocked",
        "safety filter rejected",
        "content filter blocked",
        "moderation filter rejected",
        "moderation blocked",
        "moderation rejected",
        "blocked by the safety filter",
        "blocked by the content filter",
        "blocked by openai's content filter",
        "blocked by moderation",
        "blocked by the moderation",
        "rejected by the safety filter",
        "refused by the safety filter",
        "rejected by the content filter",
        "rejected by moderation",
        "rejected by the moderation",
        "flagged by the moderation",
        "violates the content policy",
        "violates our content policy",
        "violates openai's content policy",
        "violates the safety policy",
        "violates our safety policies",
        "rejected due to content policy",
        "blocked for safety reasons",
        "couldn't generate the image due to content policy",
        "could not generate the image for safety reasons",
        "rejected as a result of our safety system",
    ]
    .into_iter()
    .any(|phrase| {
        text.match_indices(phrase).any(|(at, _)| {
            let before = text[..at].trim_end();
            !matches!(before.split_whitespace().next_back(), Some("no" | "not" | "never")) && !before.ends_with("not a")
        })
    })
}

/// A thread id as Codex writes one (a UUID). It names a directory, so nothing else is taken:
/// letters, digits and dashes only.
fn valid_thread_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Most images of one answer that are passed on.
pub const MAX_GENERATED: usize = 4;

/// Where Codex saves the images its model generates, a directory per thread:
/// `$CODEX_HOME/generated_images`, or `.codex/generated_images` in the home directory.
/// `source` reads the environment Codex is started with.
pub fn generated_root(source: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    home(source).map(|dir| dir.join("generated_images"))
}

fn home(source: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let set = |name: &str| source(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let home = || set(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(|h| h.join(".codex"));
    set("CODEX_HOME").or_else(home)
}

/// The directory of one thread's generated images.
pub fn generated_dir(root: &Path, thread: &str) -> Option<PathBuf> {
    valid_thread_id(thread).then(|| root.join(thread))
}

/// The images in a thread's directory, by file name: plain files that begin with the signature
/// of PNG, JPEG, GIF or WebP, each at most `max_bytes`, at most [`MAX_GENERATED`] of them.
/// Anything else there is left out. Reads files: call it off the async threads.
pub fn read_generated(dir: &Path, max_bytes: usize) -> Vec<Image> {
    read_generated_at_most(dir, max_bytes, MAX_GENERATED)
}

pub(crate) fn read_generated_at_most(dir: &Path, max_bytes: usize, count: usize) -> Vec<Image> {
    use std::io::Read;

    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    files.sort();
    let mut images = Vec::new();
    for file in files {
        if images.len() == count {
            break;
        }
        // Not through a link: only what is in the directory itself.
        let small = std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_file() && m.len() <= max_bytes as u64);
        if !small {
            continue;
        }
        if let Ok(file) = std::fs::File::open(&file) {
            let mut bytes = Vec::new();
            if file.take(max_bytes as u64 + 1).read_to_end(&mut bytes).is_ok() && bytes.len() <= max_bytes {
                images.extend(Image::from_bytes(&bytes));
            }
        }
    }
    images
}

/// Removes a thread's directory of generated images (they are part of an answer and are not
/// kept on the gateway's machine).
pub fn remove_generated(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

/// The id Codex gives a tool call in its MCP request (`_meta.callId`), when it gives one.
pub fn call_id(params: &Value) -> Option<String> {
    let id = params.get("_meta").and_then(|m| m.get("callId")).and_then(Value::as_str);
    id.filter(|id| (1..=200).contains(&id.len())).map(str::to_owned)
}

/// The arguments of a tool call as Codex sends them in its MCP request, as one compact JSON
/// object text (`{}` when there are none). None: not a JSON object, or more than
/// [`MAX_ARGUMENTS`]; such a call is never handed to a client (as for Claude's, see
/// `stream::ToolUse`).
pub fn call_arguments(params: &Value) -> Option<String> {
    match params.get("arguments") {
        None | Some(Value::Null) => Some("{}".into()),
        Some(v @ Value::Object(_)) => Some(v.to_string()).filter(|text| text.len() <= MAX_ARGUMENTS),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The app-server is held by the switches that hold `codex exec`, and has no other input.
    #[test]
    fn the_app_server_keeps_every_safety_switch() {
        let run = |app_server, home: Option<&Path>| {
            let endpoint =
                Endpoint { port: 4242, run_id: "abc", tool_timeout: Duration::from_secs(1815), late_yield: true };
            arguments(
                Session { work: Path::new("w"), private_home: home, app_server, tier: None },
                "gpt-6.2-sol",
                Some("high"),
                Path::new("c.json"),
                Some(Path::new("s.txt")),
                Some(endpoint),
                &[PathBuf::from("image.png")],
            )
            .map(strings)
        };
        // It would read the user's own config and rules.
        assert_eq!(run(true, None), None);
        let home = Some(Path::new("home"));
        let (app, exec) = (run(true, home).unwrap(), run(false, home).unwrap());
        let switches = |args: &[String]| -> Vec<(String, String)> {
            let both = args.windows(2).filter(|w| w[0] == "-c" || w[0] == "--disable");
            both.map(|w| (w[0].clone(), w[1].clone())).collect()
        };
        assert_eq!(switches(&app), switches(&exec));
        assert_eq!(app[0], "app-server");
        assert_eq!(app.len(), 1 + 2 * switches(&app).len(), "nothing else: {app:?}");
    }

    #[test]
    fn the_app_server_is_steered_only_during_its_turn() {
        let id = "019a2b3c-4d5e-7f60-8123-456789abcdef";
        let read = |line: &str| serde_json::from_str::<Value>(line).unwrap();
        let (lines, mut codex) = app_server("gpt-6.2-sol", Path::new("w"), "hello", &[], None);
        let thread = read(lines.lines().last().unwrap());
        assert_eq!((&thread["method"], &thread["params"]["sandbox"]), (&"thread/start".into(), &"read-only".into()));
        assert_eq!(thread["params"]["approvalPolicy"], "never");
        let words = Content::from("use metres");
        assert!(codex.steer(&words).is_none());
        codex.line(&format!(r#"{{"id":"thread","result":{{"thread":{{"id":"{id}"}}}}}}"#));
        let start = read(&codex.outgoing.remove(0));
        assert_eq!((&start["method"], &start["params"]["threadId"]), (&"turn/start".into(), &id.into()));
        assert!(codex.steer(&words).is_none(), "no turn yet");
        codex.line(r#"{"id":"turn","result":{"turn":{"id":"t1"}}}"#);
        let (name, line) = codex.steer(&words).unwrap();
        let steer = read(&line);
        assert_eq!((&steer["id"], &steer["method"]), (&name.as_str().into(), &"turn/steer".into()));
        assert_eq!(steer["params"]["expectedTurnId"], "t1");
        assert_eq!(steer["params"]["input"][0]["text"], "use metres");
        // Nobody can approve anything.
        codex.line(r#"{"id":7,"method":"item/commandExecution/requestApproval","params":{}}"#);
        let refused = read(&codex.outgoing.remove(0));
        assert!(refused["id"] == 7 && refused["error"].is_object() && refused.get("result").is_none());
        // An answer that names another turn is no answer.
        let answer = |turn: &str| format!(r#"{{"id":"{name}","result":{{"turnId":"{turn}"}}}}"#);
        assert!(matches!(codex.line(&answer("t0"))[..], [CliEvent::Result { is_error: true, .. }]));
        assert!(matches!(codex.line(&answer("t1"))[..], [CliEvent::Input { state: InputState::Started, .. }]));
        let over = |turn: &str, status: &str| {
            format!(
                r#"{{"method":"turn/completed","params":{{"threadId":"{id}","turn":{{"id":"{turn}","status":"{status}"}}}}}}"#
            )
        };
        assert!(codex.line(&over("t0", "completed")).is_empty(), "the end of another turn");
        // Without a total of the thread there is none to go on from.
        let done = codex.line(&over("t1", "completed"));
        assert!(matches!(done[..], [CliEvent::Result { is_error: false, .. }]), "{done:?}");
        assert!(codex.steer(&words).is_none(), "the turn is over");
    }

    #[test]
    fn the_app_server_goes_on_in_its_own_thread_and_says_why_it_failed() {
        let (_, mut codex) = app_server("m", Path::new("w"), "hello", &[], Some("one"));
        let other = codex.line(r#"{"id":"thread","result":{"thread":{"id":"two"}}}"#);
        assert!(matches!(other[..], [CliEvent::Result { is_error: true, .. }]) && codex.outgoing.is_empty());
        for (lines, why) in [
            (vec![r#"{"id":"turn","error":{"codexErrorInfo":"contextWindowExceeded"}}"#], Refused::TooLong),
            (
                vec![
                    r#"{"method":"error","params":{"threadId":"one","willRetry":true,"error":{"codexErrorInfo":"contextWindowExceeded"}}}"#,
                    r#"{"method":"error","params":{"threadId":"one","willRetry":false,"error":{"codexErrorInfo":"usageLimitExceeded"}}}"#,
                    r#"{"method":"turn/completed","params":{"threadId":"one","turn":{"id":"t","status":"failed","error":null}}}"#,
                ],
                Refused::UsageLimit(None),
            ),
        ] {
            let (_, mut codex) = app_server("m", Path::new("w"), "hello", &[], Some("one"));
            codex.line(r#"{"id":"thread","result":{"thread":{"id":"one"}}}"#);
            let events: Vec<_> = lines.into_iter().flat_map(|line| codex.line(line)).collect();
            assert!(matches!(events[..], [CliEvent::Refused(w), CliEvent::Result { is_error: true, .. }] if w == why));
        }
    }

    fn strings(args: Vec<OsString>) -> Vec<String> {
        args.into_iter().map(|a| a.into_string().unwrap()).collect()
    }

    /// Every switch that keeps a Codex run from the host, the network, the user's config and
    /// the disk. Each was seen to matter with codex-cli 0.170.0; none may go missing.
    #[test]
    fn arguments_keep_every_safety_switch() {
        let endpoint =
            Endpoint { port: 4242, run_id: "abc", tool_timeout: Duration::from_secs(1815), late_yield: true };
        let images = [PathBuf::from("/tmp/x/cfg/image-1.png"), PathBuf::from("/tmp/x/cfg/image-2.jpeg")];
        let with = |endpoint| {
            strings(
                arguments(
                    Session { work: Path::new("/tmp/x/work"), private_home: None, app_server: false, tier: None },
                    "gpt-6.2-sol",
                    Some("high"),
                    Path::new("/tmp/x/cfg/models.json"),
                    Some(Path::new("/tmp/x/cfg/system-prompt.txt")),
                    Some(endpoint),
                    &images,
                )
                .unwrap(),
            )
        };
        let args = with(endpoint);
        // The script the tools are called from hands the turn back 30 s after the tool's own limit.
        // A Codex that did not take the setting with the catalog is not given it: only that differs.
        let late = ["-c", "features.code_mode.default_exec_yield_time_ms=1845000"];
        let without = with(Endpoint { late_yield: false, ..endpoint });
        assert_eq!(args.windows(2).filter(|w| *w == late).count(), 1);
        assert!(!without.iter().any(|a| a.contains("yield")) && without.len() + 2 == args.len());
        // `exec`, the prompt from standard input, JSON lines.
        assert_eq!(args[..3], ["exec", "-", "--json"]);
        for flag in ["--skip-git-repo-check", "--ephemeral", "--ignore-user-config", "--ignore-rules"] {
            assert_eq!(args.iter().filter(|a| *a == flag).count(), 1, "{flag}");
        }
        let after =
            |flag: &str| -> Vec<&str> { args.windows(2).filter(|w| w[0] == flag).map(|w| w[1].as_str()).collect() };
        assert_eq!(after("-C"), ["/tmp/x/work"]);
        let set = after("-c");
        for value in [
            "sandbox_mode=\"read-only\"",
            "approval_policy=\"never\"",
            "web_search=\"disabled\"",
            "include_permissions_instructions=false",
            "include_environment_context=false",
        ] {
            assert!(set.contains(&value), "{value}");
        }
        // Each feature by name, so that a changed list is a changed test.
        assert_eq!(
            after("--disable"),
            [
                "shell_tool",
                "unified_exec",
                "plugins",
                "apps",
                "goals",
                "multi_agent",
                "sleep_tool",
                "view_image",
                "hooks",
                "skill_search",
                "tool_suggest",
                "browser_use",
                "browser_use_external",
                "computer_use",
                "in_app_browser",
                "workspace_dependencies",
            ]
        );
        // The models' only way to any tool stays on, and nothing is ever switched on.
        assert!(!after("--disable").contains(&"code_mode_host") && !args.iter().any(|a| a == "--enable"));
        // Nothing that widens what the run may do.
        for never in [
            "--dangerously-bypass-approvals-and-sandbox",
            "--dangerously-bypass-hook-trust",
            "--approve-for-me",
            "--add-dir",
            "--worktree",
            "--oss",
            "-s",
            "--sandbox",
            "-p",
            "--profile",
            "resume",
        ] {
            assert!(!args.iter().any(|a| a == never), "{never}");
        }
        assert!(!set.iter().any(|v| v.contains("danger") || v.contains("workspace-write") || v.contains("on-request")));
        assert_eq!(after("-m"), ["gpt-6.2-sol"]);
        assert!(set.contains(&"model_reasoning_effort=\"high\""));
        assert!(set.contains(&"model_instructions_file=\"/tmp/x/cfg/system-prompt.txt\""));
        // Codex's own catalog is never used: the run's locked one is.
        assert_eq!(set.iter().filter(|v| v.starts_with("model_catalog_json=")).count(), 1);
        assert!(set.contains(&"model_catalog_json=\"/tmp/x/cfg/models.json\""));
        // The endpoint: the address with the run's id, the secret by the name of its variable.
        assert!(set.contains(&"mcp_servers.app.url=\"http://127.0.0.1:4242/mcp/abc\""));
        assert!(set.contains(&"mcp_servers.app.bearer_token_env_var=\"MODEL_GATEWAY_MCP_SECRET\""));
        assert!(set.contains(&"mcp_servers.app.tool_timeout_sec=1815"));
        assert!(set.contains(&"mcp_servers.app.default_tools_approval_mode=\"approve\""));
        assert!(!args.iter().any(|a| a.contains("Bearer") || a.contains("bearer_token=")));
        // The images last: `-i` takes all that follows it.
        assert_eq!(args[args.len() - 4..], ["-i", "/tmp/x/cfg/image-1.png", "-i", "/tmp/x/cfg/image-2.jpeg"]);

        // Without tools, system prompt or images there is no MCP server, no file and no `-i`;
        // an effort or a model that is not what it should be never reaches the command line.
        let plain = strings(
            arguments(
                Session { work: Path::new("w"), private_home: None, app_server: false, tier: None },
                "--oss",
                Some("--bogus"),
                Path::new("c.json"),
                None,
                None,
                &[],
            )
            .unwrap(),
        );
        assert!(!plain.iter().any(|a| a.contains("mcp_servers") || a.contains("model_instructions_file")));
        assert!(!plain.iter().any(|a| a == "-i" || a == "-m" || a == "--oss" || a.contains("bogus")));
        assert!(!plain.iter().any(|a| a.contains("model_reasoning_effort")));
        assert_eq!(plain.iter().filter(|a| *a == "--disable").count(), DISABLED.len());
        assert_eq!(plain.last().map(String::as_str), Some("model_catalog_json=\"c.json\""));
    }

    #[test]
    fn a_path_is_written_as_a_toml_string() {
        assert_eq!(toml_string("C:\\Users\\O\"Brien\\cfg\\s.txt"), "\"C:\\\\Users\\\\O\\\"Brien\\\\cfg\\\\s.txt\"");
        assert_eq!(toml_string("a\nb\u{7f}"), "\"a\\u000Ab\\u007F\"");
        let windows = Path::new("C:\\Temp\\model-gateway-0f\\cfg\\system-prompt.txt");
        let args = strings(
            arguments(
                Session { work: Path::new("w"), private_home: None, app_server: false, tier: None },
                "m",
                None,
                Path::new("c.json"),
                Some(windows),
                None,
                &[],
            )
            .unwrap(),
        );
        assert!(args.contains(
            &"model_instructions_file=\"C:\\\\Temp\\\\model-gateway-0f\\\\cfg\\\\system-prompt.txt\"".into()
        ));
    }

    /// The catalog as codex-cli 0.173.0 printed it (shortened): every model loses its
    /// `multi_agent_version` and its `apply_patch`, and keeps everything else.
    #[test]
    fn the_catalog_is_locked() {
        let raw = br#"{"models": [
            {"slug": "gpt-6.2-sol", "multi_agent_version": "v2", "apply_patch_tool_type": "freeform",
             "context_window": 500000, "multi_agent_reasoning_effort": "low"},
            {"slug": "gpt-reserve", "multi_agent_version": "v1", "apply_patch_tool_type": "freeform"},
            {"slug": "gpt-6-luna", "context_window": 272000}
        ], "etag": "x"}"#;
        let locked: Value = serde_json::from_slice(&locked_catalog(raw).unwrap()).unwrap();
        let models = locked["models"].as_array().unwrap();
        assert_eq!(models.len(), 3);
        for model in models {
            assert!(model.get("multi_agent_version").is_none(), "{model}");
            assert_eq!(model.get("apply_patch_tool_type"), Some(&Value::Null), "{model}");
        }
        assert_eq!(models[0]["slug"], "gpt-6.2-sol");
        assert_eq!(models[0]["context_window"], 500000);
        assert_eq!(models[0]["multi_agent_reasoning_effort"], "low");
        assert_eq!(locked["etag"], "x");
        // Anything that is not a catalog gives none, so that no run starts without one.
        for bad in [
            &b"not json"[..],
            b"[]",
            b"{}",
            br#"{"models": []}"#,
            br#"{"models": {}}"#,
            br#"{"models": [1]}"#,
            br#"{"models": [{"slug": "a"}, "b"]}"#,
        ] {
            assert_eq!(locked_catalog(bad), None, "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn environment_is_scrubbed() {
        let source = |name: &str| -> Option<OsString> {
            match name {
                "PATH"
                | "HOME"
                | "CODEX_HOME"
                | "CLAUDE_CONFIG_DIR"
                | "MODEL_GATEWAY_KEY"
                | "OPENAI_API_KEY"
                | "ANTHROPIC_API_KEY"
                | "CLAUDE_CODE_OAUTH_TOKEN"
                | "MODEL_GATEWAY_MCP_SECRET"
                | "AWS_SECRET_ACCESS_KEY" => Some(format!("value-of-{name}").into()),
                _ => None,
            }
        };
        let env = child_env(&source);
        let names: Vec<String> = env.iter().map(|(k, _)| k.clone().into_string().unwrap()).collect();
        assert_eq!(names, ["PATH", "HOME", "CODEX_HOME"]);
    }

    /// The lines codex-cli 0.170.0 wrote for a tool round and an answer (shortened).
    #[test]
    fn reads_the_lines_of_a_turn() {
        let lines = [
            r#"{"type":"thread.started","thread_id":"01a2376e-be0e-7fb0-92e7-bcaae2a5cd7c"}"#,
            r#"{"type":"item.completed","item":{"id":"item_0","type":"error","message":"a notice"}}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"Let me look."}}"#,
            r#"{"type":"item.started","item":{"id":"item_2","type":"mcp_tool_call","server":"app","tool":"get_weather","arguments":{"city":"Ankara"},"result":null,"error":null,"status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_2","type":"mcp_tool_call","server":"app","tool":"get_weather","arguments":{"city":"Ankara"},"result":{"content":[{"type":"text","text":"Sunny"}],"structured_content":null},"error":null,"status":"completed"}}"#,
            r#"{"type":"error","message":"stream dropped, retrying"}"#,
            r#"{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"Sunny."}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":47549,"cached_input_tokens":38656,"cache_write_input_tokens":7,"output_tokens":828,"reasoning_output_tokens":12}}"#,
        ];
        let mut codex = Translator::default();
        assert_eq!(codex.thread(), None);
        let events: Vec<CliEvent> = lines.iter().flat_map(|l| codex.line(l)).collect();
        let usage =
            Usage { input: 8893, cache_read: 38656, cache_creation: 7, output: 828, thinking: 12, ..Usage::default() };
        assert_eq!(
            events,
            [
                CliEvent::MessageStart { usage: Usage::default(), model: None },
                CliEvent::Text("Let me look.".into()),
                CliEvent::Text("Sunny.".into()),
                CliEvent::MessageEnd { stop_reason: "end_turn".into(), usage, safety_category: None },
                CliEvent::Result { is_error: false, text: None },
            ]
        );
        assert_eq!(codex.thread(), Some("01a2376e-be0e-7fb0-92e7-bcaae2a5cd7c"));
        assert_eq!(
            codex.line(r#"{"type":"turn.failed","error":{"message":"its own words"}}"#),
            [CliEvent::Result { is_error: true, text: None }]
        );
        // Noise, and a thread id that could not name a directory of its own.
        assert!(codex.line("not json").is_empty() && codex.line(r#"{"type":"item.completed"}"#).is_empty());
        for bad in ["..", "a/b", "a\\b", "", "C:x", &"a".repeat(65)] {
            let mut codex = Translator::default();
            codex.line(&serde_json::json!({"type": "thread.started", "thread_id": bad}).to_string());
            assert_eq!(codex.thread(), None, "{bad}");
            assert!(generated_dir(Path::new("root"), bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn the_prompt_marks_where_its_images_were() {
        let png = Image::test_png("AAAA".into());
        let mut content = Content::from("Compare ");
        content.push_image(png.clone());
        content.push_text(" with ");
        content.push_image(png.clone());
        let (text, images) = prompt(&content);
        assert_eq!(text, "Compare [image 1] with [image 2]");
        assert_eq!(images, [png.clone(), png]);
        assert_eq!(prompt(&Content::from("plain")), ("plain".to_string(), vec![]));
    }

    #[test]
    fn reads_a_tool_call_from_the_mcp_request() {
        let params = serde_json::json!({"_meta": {"callId": "exec-d61a59be", "threadId": "t", "progressToken": 1},
            "name": "get_weather", "arguments": {"city": "Ankara"}});
        assert_eq!(call_id(&params).as_deref(), Some("exec-d61a59be"));
        assert_eq!(call_arguments(&params).as_deref(), Some("{\"city\":\"Ankara\"}"));
        let bare = serde_json::json!({"name": "list"});
        assert_eq!((call_id(&bare), call_arguments(&bare).as_deref()), (None, Some("{}")));
        assert_eq!(call_id(&serde_json::json!({"_meta": {"callId": 7}})), None);
        assert_eq!(call_id(&serde_json::json!({"_meta": {"callId": "x".repeat(201)}})), None);
        assert_eq!(call_arguments(&serde_json::json!({"arguments": [1, 2]})), None);
        assert_eq!(call_arguments(&serde_json::json!({"arguments": "{}"})), None);
        assert_eq!(call_arguments(&serde_json::json!({"arguments": {"a": "x".repeat(MAX_ARGUMENTS)}})), None);
    }

    #[test]
    fn finds_reads_and_removes_generated_images() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| OsString::from(v))
        };
        let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        assert_eq!(
            generated_root(&env(&[("CODEX_HOME", "cx"), ("HOME", "h"), ("USERPROFILE", "h")])),
            Some(Path::new("cx").join("generated_images"))
        );
        let from_home = [(home, "h"), ("CODEX_HOME", "")];
        let found = generated_root(&move |name: &str| {
            from_home.iter().find(|(k, _)| *k == name).map(|(_, v)| OsString::from(v))
        });
        assert_eq!(found, Some(Path::new("h").join(".codex").join("generated_images")));
        assert_eq!(generated_root(&env(&[])), None);

        let root = std::env::temp_dir().join(format!("gateway-codex-{}", crate::secret::random_hex(6).unwrap()));
        let dir = generated_dir(&root, "01a2376e-be0e").unwrap();
        std::fs::create_dir_all(dir.join("sub.png")).unwrap();
        let png = b"\x89PNG\r\n\x1a\n-one";
        std::fs::write(dir.join("b.png"), png).unwrap();
        std::fs::write(dir.join("a.jpg"), b"\xff\xd8\xff-two").unwrap();
        std::fs::write(dir.join("c.png"), b"no image at all").unwrap();
        std::fs::write(dir.join("d.png"), [&png[..], &[0u8; 100]].concat()).unwrap();
        let images = read_generated(&dir, 64);
        // By name, by signature and not by name's ending, the large one and the directory left out.
        assert_eq!(images.iter().map(|i| i.media_type).collect::<Vec<_>>(), ["image/jpeg", "image/png"]);
        assert_eq!(images[1].bytes().as_deref(), Some(&png[..]));
        for n in 0..6 {
            std::fs::write(dir.join(format!("e{n}.png")), png).unwrap();
        }
        assert_eq!(read_generated(&dir, 64).len(), MAX_GENERATED);
        assert!(read_generated(&root.join("none"), 64).is_empty());
        remove_generated(&dir);
        assert!(!dir.exists() && root.exists());
        let _ = std::fs::remove_dir_all(root);
    }
}
