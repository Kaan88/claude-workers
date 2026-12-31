//! The third CLI: Google's Antigravity CLI (`agy --print= --output-format stream-json`),
//! started as safely as it allows.
//!
//! What `cli` does for the Claude CLI and `codex` for the Codex CLI is done here for Antigravity:
//! its arguments, its custom agent definition, its session settings, its scrubbed environment,
//! and its stream-json lines turned into the [`CliEvent`]s the run actor already handles.
//!
//! Safety lockdown (verified with `agy 1.5.30` on Windows with `gemini-4-neon`):
//! - A workspace custom agent (`.agents/agents/gateway.md`) with `excludeDefaultComponents: true`,
//!   `tools: []`, `mainAgent: true`, `subagent: false`, and `commandExecutionPolicy: off`, selected
//!   with `--agent gateway`. This strips every built-in file, shell, web, browser, subagent,
//!   workflow, schedule, and swarm tool (leaving only `manage_task`, which inspects background
//!   tasks of the current conversation) and puts the request's system prompt in the agent body.
//! - A private, temporary session settings file (`--settings <path>`) pinning
//!   `agentMode: ""`, `allowNonWorkspaceAccess: false`, `enableTerminalSandbox: true`,
//!   `disableSlashCommands: true`, and `permissions.deny` rules for every action namespace
//!   (`read_file(*)`, `write_file(*)`, `command(*)`, `unsandboxed(*)`, `read_url(*)`,
//!   `execute_url(*)`, `download_url(*)`, plus `mcp(*)` when no tools are offered). Without tools
//!   `toolPermission` is `"strict"`; with tools it is `"request-review"` with `permissions.allow`
//!   set to `["mcp(app/*)"]`.
//! - `--disable-slash-commands` on the command line, and never `--dangerously-skip-permissions`.
//! - When a request offers tools, `.agents/mcp_config.json` in the run's empty temporary working
//!   directory points `mcpServers.app` at the gateway's loopback MCP endpoint with the run's
//!   per-run bearer secret, `timeoutSeconds`, and `"eager": true` for every offered tool so tool
//!   schemas are registered upfront without needing `read_file`.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::config::valid_model_name;
use crate::image::Image;
use crate::openai::{self, AfterResults, Message, ToolDef};
use crate::secret::Secret;
use crate::stream::{CliEvent, Usage};

/// The name of the per-run workspace custom agent written into `<work>/.agents/agents/gateway.md`.
pub const AGENT_NAME: &str = "gateway";

/// The effort levels `agy --effort` accepts.
pub const EFFORTS: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];

/// The permission action namespaces always denied in `--settings`.
pub const ALWAYS_DENIED: [&str; 7] = [
    "read_file(*)",
    "write_file(*)",
    "command(*)",
    "unsandboxed(*)",
    "read_url(*)",
    "execute_url(*)",
    "download_url(*)",
];

/// Whether the `error` of an `agy` result says that the plan's usage limit is reached, and then how
/// long it says that lasts. Recorded on 17 December 2026: `5-hour third-party usage limit
/// reached. Switch to Gemini models or wait for your limit to reset. Resets in 4h29m17s.` The first
/// sentence decides; the two about a quota are the others `agy` itself takes for a used-up plan.
/// Its limits of a moment ("No capacity available") are worded differently and are none.
pub fn usage_limit(error: &str) -> Option<Option<Duration>> {
    let error = error.trim();
    let (limit, rest) = error.split_once('.').unwrap_or((error, ""));
    let limit = limit.to_ascii_lowercase();
    let reached = limit.len() <= 80 && limit.ends_with("usage limit reached")
        || ["individual quota reached", "third-party quota reached"].contains(&limit.as_str());
    reached.then(|| rest.split_once("Resets in ").and_then(|(_, time)| hours_minutes_seconds(time)))
}

/// A short upstream capacity shortage is not exhaustion of the login's plan.
pub fn capacity_shortage(error: &str) -> bool {
    error.trim().starts_with("No capacity available for model ")
}

/// The time at the start of `text`, as Go writes it: `4h29m17s`, `12m0s`, `9s`.
fn hours_minutes_seconds(text: &str) -> Option<Duration> {
    let end = text.find(|c: char| !c.is_ascii_digit() && !"hms".contains(c)).unwrap_or(text.len());
    let mut rest = &text[..end];
    let mut seconds = 0u64;
    for (unit, worth) in [('h', 3600), ('m', 60), ('s', 1)] {
        if let Some((number, after)) = rest.split_once(unit) {
            seconds = seconds.checked_add(number.parse::<u64>().ok()?.checked_mul(worth)?)?;
            rest = after;
        }
    }
    // A plan's longest limit is a week's: anything far beyond is no time to tell anyone.
    (rest.is_empty() && (1..=31 * 86_400).contains(&seconds)).then(|| Duration::from_secs(seconds))
}

/// Resolves `(model, effort)` for `agy --model` and `--effort`.
///
/// `agy` accepts a bare model family with `--effort` (e.g. `gemini-4-neon` + `medium`), and also
/// accepts effort-suffixed model ids (e.g. `gemini-4-neon-high`), but passing a suffixed id with
/// a different `--effort` is an error ("conflicts with --effort"). When `effort` is present and
/// valid:
/// - if `model` ends with `-<suffix>` matching one of [`EFFORTS`]:
///   - same level: keep `model` and omit `--effort`;
///   - different level: strip `-<suffix>` so `agy` receives `--model <family> --effort <level>`.
/// - otherwise: pass `model` and `effort` through.
pub fn resolve_model_effort<'a>(model: &'a str, effort: Option<&'a str>) -> (&'a str, Option<&'a str>) {
    let effort = effort.filter(|e| EFFORTS.contains(e));
    let Some(level) = effort else {
        return (model, None);
    };
    if let Some((base, suffix)) = model.rsplit_once('-') {
        if !base.is_empty() && EFFORTS.contains(&suffix) {
            return if suffix == level { (model, None) } else { (base, Some(level)) };
        }
    }
    (model, Some(level))
}

/// `agy`'s command-line arguments. `settings` is the private JSON file written into the run's
/// `cfg/` directory. Nothing of the request's conversation or system prompt reaches the command
/// line.
pub fn arguments(model: &str, effort: Option<&str>, settings: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "--print=",
        "--output-format",
        "stream-json",
        "--input-format",
        "stream-json",
        "--disable-slash-commands",
        "--agent",
        AGENT_NAME,
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    args.push("--settings".into());
    args.push(settings.as_os_str().to_owned());
    let (resolved_model, resolved_effort) = resolve_model_effort(model, effort);
    if valid_model_name(resolved_model) {
        args.push("--model".into());
        args.push(resolved_model.into());
    }
    if let Some(level) = resolved_effort {
        args.push("--effort".into());
        args.push(level.into());
    }
    args
}

/// The custom agent Markdown written to `<work>/.agents/agents/gateway.md`.
///
/// `excludeDefaultComponents: true` with `tools: []` removes Antigravity's built-in tool
/// declarations and default system prompt; the request's system prompt becomes the agent body.
pub fn agent_markdown(system: &str) -> String {
    let mut out = String::from(
        "---\n\
         name: gateway\n\
         description: Model gateway\n\
         excludeDefaultComponents: true\n\
         mainAgent: true\n\
         subagent: false\n\
         tools: []\n\
         commandExecutionPolicy: off\n\
         ---\n",
    );
    if !system.is_empty() {
        out.push_str(system);
        if !system.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// The session settings JSON passed via `--settings <file>`.
pub fn settings_json(has_tools: bool) -> String {
    let mut deny: Vec<&str> = ALWAYS_DENIED.to_vec();
    let (tool_permission, allow): (&str, Vec<&str>) = if has_tools {
        ("request-review", vec!["mcp(app/*)"])
    } else {
        deny.push("mcp(*)");
        ("strict", Vec::new())
    };
    json!({
        "agentMode": "",
        "toolPermission": tool_permission,
        "allowNonWorkspaceAccess": false,
        "enableTerminalSandbox": true,
        "disableSlashCommands": true,
        "permissions": {
            "allow": allow,
            "ask": [],
            "deny": deny,
        },
    })
    .to_string()
}

/// The workspace MCP config written to `<work>/.agents/mcp_config.json` when a request offers
/// tools. Every tool is marked `"eager": true` so `agy` declares its schema upfront instead of
/// relying on lazy file-based schema loading (since `read_file(*)` is denied).
pub fn mcp_config_json(
    port: u16,
    run_id: &str,
    secret: &Secret,
    tool_timeout: Duration,
    cli_tool_names: &[&str],
) -> String {
    let mut tools = Map::new();
    for name in cli_tool_names {
        tools.insert((*name).to_string(), json!({"eager": true}));
    }
    let timeout_secs = tool_timeout.as_secs().max(1);
    json!({
        "mcpServers": {
            "app": {
                "serverUrl": format!("http://127.0.0.1:{port}/mcp/{run_id}"),
                "headers": {
                    "Authorization": format!("Bearer {}", secret.expose()),
                },
                "timeoutSeconds": timeout_secs,
                "tools": tools,
            }
        }
    })
    .to_string()
}

/// Last intact UTF-8 byte count measured with AGY 1.6.1, fresh and resumed.
/// Each additional stream-json line would run another model turn.
pub const MAX_INPUT_BYTES: usize = 191_985;
pub const INPUT_TOO_LONG: &str =
    "prompt is too long: Antigravity accepts at most 191985 UTF-8 bytes per user message; compact the conversation and try again";

pub(crate) const REPLAY_TOO_LONG: &str =
    "prompt is too long: no matching Antigravity process or saved conversation can continue, and the history exceeds 191985 UTF-8 bytes; it cannot start again. Compact the conversation and try again";

/// Check the decoded text, including history fences, before JSON escaping.
pub fn user_message_line(text: &str) -> Option<String> {
    (text.len() <= MAX_INPUT_BYTES).then(|| format!("{}\n", json!({"event": "user", "message": {"content": text}})))
}

/// The gateway's own tool that shows the model a picture: AGY's stream-json input takes only text
/// (seen with AGY 1.6.4), its MCP results take small pictures.
pub const VIEWER: &str = "gateway_view_picture";

fn own_tool<'a>(base: &str, tools: impl Iterator<Item = &'a ToolDef> + Clone) -> String {
    let mut name = base.to_owned();
    let mut number = 1;
    while tools.clone().any(|tool| openai::cli_tool_name(&tool.name) == name) {
        number += 1;
        name = format!("{base}_{number}");
    }
    name
}

pub(crate) fn viewer_name<'a>(tools: impl Iterator<Item = &'a ToolDef> + Clone) -> String {
    own_tool(VIEWER, tools)
}

/// The longest text a picture's pieces go beside. AGY counts all text of a result together.
const MAX_BESIDE_PICTURE: usize = 8_000;

/// The longest tool result AGY gives the model whole, in UTF-8 bytes of all its text blocks
/// together (measured with AGY 1.6.3, which has no setting for it). Of a longer one the model
/// gets the two ends and the name of a file on this machine.
pub const MAX_RESULT_BYTES: usize = 10_240;

/// The same for a result marked as an error. AGY cuts one of 100,000 bytes after 49,115: 48 KiB
/// less its own words around it, for which this leaves room.
const MAX_ERROR_BYTES: usize = 48_000;

/// What a part leaves free for the line above its text.
const PART_NOTE: usize = 512;

/// Up to this many parts (about 480 KB) the model is told to read them all; of a longer result,
/// the parts it needs.
const READ_ALL_PARTS: usize = 50;

/// The reads a run has beside two for every part of its long results: for wrong and repeated ones.
const SPARE_READS: usize = 100;

/// Notes the client sent with a long result, up to this size, go with its first part as well: the
/// model may leave out the part they are in.
const MAX_NOTES: usize = 4_096;

pub const NO_PART: &str =
    "this tool result is not known here, or no longer available. Make the original tool call again \
     only if all it does is read: a call that changes something must not be repeated for this";

/// The long tool results of one run. The model gets the first part as the call's result and
/// asks for the others with a tool of the gateway's own, whose calls the client never sees.
pub(crate) struct LongResults {
    /// The tool's name toward the CLI, unlike any of the client's.
    pub tool: String,
    pub view: String,
    /// The most text kept, in bytes. The oldest result goes first.
    most: usize,
    kept: Mutex<Kept>,
    /// The pictures the model may look at.
    pictures: Mutex<Pictures>,
    /// The model has used up its reads: the run ends, whatever the model does next.
    spent: AtomicBool,
}

struct Pictures {
    entries: VecDeque<(String, Arc<Image>)>,
    bytes: usize,
    reads: usize,
}

struct Kept {
    results: VecDeque<Long>,
    reads: usize,
}

struct Long {
    id: String,
    text: String,
    /// Where each part begins.
    starts: Vec<usize>,
    /// Where the client's notes begin.
    notes: Option<usize>,
}

fn is_long(text: &str, is_error: bool) -> bool {
    text.len() > if is_error { MAX_ERROR_BYTES } else { MAX_RESULT_BYTES }
}

impl LongResults {
    pub fn new(tools: &[ToolDef], most: usize) -> Self {
        let tool = own_tool("read_result_part", tools.iter());
        let view = viewer_name(tools.iter());
        let kept = Mutex::new(Kept { results: VecDeque::new(), reads: SPARE_READS });
        let pictures = Mutex::new(Pictures { entries: VecDeque::new(), bytes: 0, reads: SPARE_READS });
        Self { tool, view, most, kept, pictures, spent: AtomicBool::new(false) }
    }

    pub fn is_spent(&self) -> bool {
        self.spent.load(Ordering::SeqCst)
    }

    /// Pictures the model is told of by their markers.
    pub fn add_pictures(&self, images: impl IntoIterator<Item = Image>) {
        for image in images {
            let bytes = image.data().len();
            if bytes > self.most {
                continue;
            }
            let id = image.id().to_owned();
            let mut pictures = self.pictures.lock().unwrap_or_else(PoisonError::into_inner);
            if pictures.entries.iter().any(|(old, _)| old == &id) {
                continue;
            }
            while pictures.bytes > self.most - bytes {
                let Some((_, old)) = pictures.entries.pop_front() else { break };
                pictures.bytes -= old.data().len();
            }
            pictures.bytes += bytes;
            pictures.reads += 1;
            pictures.entries.push_back((id, Arc::new(image)));
        }
    }

    /// Picture reads have their own allowance. Running out leaves the model able to answer.
    pub fn picture(&self, arguments: &Value) -> Result<Arc<Image>, &'static str> {
        let mut pictures = self.pictures.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(left) = pictures.reads.checked_sub(1) else {
            return Err("the picture read limit was reached. Tell the user if a picture could not be viewed");
        };
        pictures.reads = left;
        let id = arguments["picture"].as_str().unwrap_or_default().trim();
        pictures.entries.iter().find(|(known, _)| known == id).map(|(_, image)| image.clone()).ok_or(
            "this picture is unknown or no longer available. Check the exact ID in the marker and tell the user if it cannot be viewed",
        )
    }

    pub fn viewer(&self) -> Value {
        json!({
            "name": self.view,
            "description": "Shows you a picture of this conversation. Where the text says [picture ID: ...] there is \
                a picture you have not seen: call this with the ID before you say anything about it. It runs in \
                the gateway and changes nothing.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "picture": {"type": "string", "description": "The ID of the picture."},
                    "region": {
                        "type": "string",
                        "description": "Omit for overview. Zoom in to verify small text; full is expensive.",
                        "enum": (["overview", "full"].into_iter().chain(crate::image_output::REGIONS).collect::<Vec<_>>())
                    },
                    "subregion": {
                        "type": "string",
                        "description": "For finer detail, choose a position inside a named region, e.g. region=top and subregion=right. Not for overview or full.",
                        "enum": crate::image_output::REGIONS
                    }
                },
                "required": ["picture"],
            },
        })
    }

    /// Takes the pictures out of a result that goes to the model as text, and puts markers there.
    pub fn mark_pictures(&self, reply: &mut crate::run::ToolReply) {
        self.append_picture_markers(&mut reply.text, &reply.images);
        self.add_pictures(std::mem::take(&mut reply.images));
    }

    pub fn append_picture_markers(&self, text: &mut String, images: &[Image]) {
        for image in images {
            text.push('\n');
            text.push_str(&image.marker(&self.view));
        }
    }

    /// The same unless its one picture can go beside its text.
    pub fn mark_most_pictures(&self, reply: &mut crate::run::ToolReply) {
        if pictures_need_markers(&reply.text, &reply.images) {
            self.mark_pictures(reply);
        }
    }

    /// Whether there is a result the model may read parts of, or a picture it may look at.
    pub fn any(&self) -> bool {
        !self.pictures.lock().unwrap_or_else(PoisonError::into_inner).entries.is_empty()
            || !self.kept.lock().unwrap_or_else(PoisonError::into_inner).results.is_empty()
    }

    pub fn definition(&self) -> Value {
        json!({
            "name": self.tool,
            "description": "Reads one more part of a tool result that was too long to be handed over at once. \
                Only for a result that says it comes in parts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "result": {"type": "string", "description": "The id given with the first part."},
                    "part": {"type": "integer", "description": "The number of the part."},
                },
                "required": ["result", "part"],
            },
        })
    }

    /// What the system prompt says of the tool. `asked`: the client wants a tool called; `json`: it
    /// wants a JSON answer.
    pub fn note(&self, client_tools: bool, asked: bool, json: bool) -> String {
        let mut note = String::new();
        if client_tools {
            note = format!(
                "The tool {} is the gateway's own: it runs in the gateway, not on the client's machine, and only \
                 reads further parts of a long tool result.",
                self.tool
            );
            if asked {
                note.push_str(" Calling it is not the tool call you are asked for.");
            }
            if json {
                note.push_str(" Write no text before you call it.");
            }
            note.push(' ');
        }
        note.push_str(&format!(
            "The tool {} runs in the gateway. Use it to view pictures named in the conversation before answering.",
            self.view
        ));
        if asked {
            note.push_str(" Its calls do not satisfy a request to call a client tool.");
        }
        if json {
            note.push_str(" Write no text before viewing pictures.");
        }
        note
    }

    /// A result as AGY can take it: unchanged if it is short, else its first part.
    /// `notes`: where the client's notes begin in it.
    pub fn first(&self, text: String, is_error: bool, notes: Option<usize>) -> String {
        let (first, long) = self.cut(text, is_error, notes);
        if let Some(long) = long {
            let reads = 2 * long.starts.len();
            self.keep(long).reads += reads;
        }
        first
    }

    /// What `first` gives, and the long result it is the beginning of, which is not kept yet.
    fn cut(&self, text: String, is_error: bool, notes: Option<usize>) -> (String, Option<Long>) {
        if !is_long(&text, is_error) {
            return (text, None);
        }
        let long = Long::new(text, notes);
        let (count, bytes) = (long.starts.len(), long.text.len());
        if bytes > self.most {
            // Not to be expected: a result came in a request of at most `most` bytes.
            let beginning = format!(
                "[This tool result has {bytes} bytes, more than the gateway can keep. Only its beginning follows; \
                 the rest is not available.]\n{}",
                long.part(1).unwrap_or_default()
            );
            return (beginning, None);
        }
        let which = if count <= READ_ALL_PARTS {
            format!("Before you go on, read all the others, up to part {count},")
        } else {
            "Read the others you need".to_owned()
        };
        let (about, notes) = match long.notes {
            Some(at) if bytes - at <= MAX_NOTES => {
                (" What the client sent with the result is at the end here too.".to_owned(), &long.text[at..])
            }
            Some(at) => {
                let part = long.starts.partition_point(|start| *start <= at);
                (format!(" What the client sent with the result begins in part {part}: read that in any case."), "")
            }
            None => (String::new(), ""),
        };
        let first = format!(
            "[Part 1 of {count} of this tool result, which has {bytes} bytes. {which} with the tool {} \
             (result \"{}\", part 2 and so on), several in one step or in smaller batches. The parts follow on \
             each other with nothing left out.{about}]\n{}{notes}",
            self.tool,
            long.id,
            long.part(1).unwrap_or_default()
        );
        (first, Some(long))
    }

    /// What `first` gives, when it is only asked how long that is.
    pub(crate) fn preview(&self, text: String, is_error: bool, notes: Option<usize>) -> String {
        self.cut(text, is_error, notes).0
    }

    /// The long results of a conversation that goes on in a new process, from the client's
    /// history: the ids the model was given come from the text, so they are the same again. Each of
    /// their parts may be read once more.
    pub fn restore(&self, history: &[Message]) {
        let boundaries =
            history.iter().enumerate().filter_map(|(i, m)| matches!(m, Message::Assistant { .. }).then_some(i));
        let mut start = 0;
        for end in boundaries.chain([history.len()]) {
            // Keep the assistant at the start of each slice. Without it, follow-up detection
            // assumes a bare result and skips reminders before the first tool result.
            let turn = &history[start..end];
            start = end;
            // As `server::results_of` read them when they came.
            let (results, with_words) = match openai::after_results_of(turn) {
                Some(AfterResults::Reminders(with)) => (with, false),
                Some(AfterResults::Words(with, _)) => (with, true),
                Some(AfterResults::UserTurn(_)) => continue,
                None => (openai::trailing_results_of(turn), false),
            };
            for mut result in results {
                if with_words || pictures_need_markers(&result.text, &result.images) {
                    self.append_picture_markers(&mut result.text, &result.images);
                }
                if is_long(&result.text, result.is_error) && result.text.len() <= self.most {
                    drop(self.keep(Long::new(result.text, result.notes)));
                }
            }
        }
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.reads += kept.results.iter().map(|long| long.starts.len()).sum::<usize>();
    }

    fn keep(&self, long: Long) -> MutexGuard<'_, Kept> {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.results.retain(|old| old.id != long.id);
        kept.results.push_back(long);
        while kept.results.iter().map(|long| long.text.len()).sum::<usize>() > self.most {
            kept.results.pop_front();
        }
        kept
    }

    /// The part a call of the gateway's tool asks for, or what the model is told instead. Wrong and
    /// repeated reads count too; one too many ends the run.
    pub fn part(&self, arguments: &Value) -> Result<String, String> {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(left) = kept.reads.checked_sub(1) else {
            self.spent.store(true, Ordering::SeqCst);
            return Err(crate::run::TOO_MANY_READS.to_owned());
        };
        kept.reads = left;
        let long = kept.results.iter().find(|long| arguments["result"] == long.id).ok_or(NO_PART)?;
        let count = long.starts.len();
        let (number, part) =
            part_number(&arguments["part"]).and_then(|number| Some((number, long.part(number)?))).ok_or_else(|| {
                format!("tool result \"{}\" has the parts 1 to {count}: give one of these numbers", long.id)
            })?;
        Ok(format!("[Part {number} of {count} of tool result \"{}\".]\n{part}", long.id))
    }
}

fn pictures_need_markers(text: &str, images: &[Image]) -> bool {
    images.len() > 1 || text.len() > MAX_BESIDE_PICTURE
}

/// Models also write a whole number as `2.0` or `"2"`.
fn part_number(value: &Value) -> Option<usize> {
    let number = value.as_f64().or_else(|| value.as_str()?.trim().parse().ok())?;
    (number.fract() == 0.0 && (1.0..1e9).contains(&number)).then_some(number as usize)
}

impl Long {
    fn new(text: String, notes: Option<usize>) -> Self {
        // The first part leaves room for the notes that go with it.
        let mut room = MAX_RESULT_BYTES - PART_NOTE;
        room -= notes.map(|at| text.len() - at).filter(|bytes| *bytes <= MAX_NOTES).unwrap_or_default();
        let mut starts = vec![0];
        let mut at = 0;
        while text.len() - at > room {
            at = text.floor_char_boundary(at + room);
            starts.push(at);
            room = MAX_RESULT_BYTES - PART_NOTE;
        }
        let id = Sha256::digest(&text)[..8].iter().map(|byte| format!("{byte:02x}")).collect();
        Self { id, text, starts, notes }
    }

    fn part(&self, number: usize) -> Option<&str> {
        let start = *self.starts.get(number.checked_sub(1)?)?;
        Some(&self.text[start..self.starts.get(number).copied().unwrap_or(self.text.len())])
    }
}

/// `agy`'s scrubbed environment: the search path, home/profile and temp directories, and locale
/// from [`crate::cli::PASSED_ON`], without `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, or any API keys.
pub fn child_env(source: &dyn Fn(&str) -> Option<OsString>) -> Vec<(OsString, OsString)> {
    crate::cli::PASSED_ON
        .iter()
        .filter(|name| **name != "CLAUDE_CONFIG_DIR")
        .filter_map(|name| source(name).map(|v| (OsString::from(name), v)))
        .collect()
}

fn counts(value: &Value) -> Option<Usage> {
    Some(Usage {
        input: value["input_tokens"].as_u64()?,
        cache_read: value["cache_read_tokens"].as_u64().unwrap_or_default(),
        output: value["output_tokens"].as_u64()?,
        thinking: value["thinking_tokens"].as_u64().unwrap_or_default(),
        ..Usage::default()
    })
}

/// `init` comes from the CLI, never from a caller's session header or an MCP argument.
#[derive(Debug)]
pub(crate) struct Init {
    pub id: String,
    pub cwd: String,
    pub first_step: Option<u64>,
}

/// Reads `agy --output-format stream-json` output lines.
#[derive(Debug, Default)]
pub struct Translator {
    started: bool,
    saw_step: bool,
    pub(crate) init: Option<Init>,
    pub(crate) total: Option<Usage>,
    last_step: Option<u64>,
    steps: Usage,
    reported: Usage,
    missing: u32,
    /// The last line ended a step and gave its usage: the text so far is counted.
    pub(crate) counted: bool,
    /// The last line ended a step: text after it is another step's.
    pub(crate) step_over: bool,
    /// Text came since the last tool step.
    pub(crate) told: bool,
    /// All text given in this process, as a digest and the number of its characters without
    /// whitespace.
    said: Sha256,
    said_chars: usize,
}

impl Translator {
    pub(crate) fn resumed(previous: Usage) -> Self {
        Self { reported: previous, ..Self::default() }
    }

    /// For the process that goes on with the conversation of this one, which was ended in the
    /// middle of its turn: the conversation's total still covers what this one used.
    pub(crate) fn continued(&self) -> Self {
        Self { reported: self.reported, steps: self.steps, missing: self.missing, ..Self::default() }
    }

    /// 1.6.1 writes a DONE agent_response (sometimes with no text) before tools/call.
    pub(crate) fn tool_usage(&mut self) -> Usage {
        let mut usage = std::mem::take(&mut self.steps);
        if usage == Usage::default() {
            self.missing += 1;
            usage.provisional = true;
        } else {
            self.reported.add(&usage);
        }
        usage
    }

    pub(crate) fn checkpoint_usage(&self, unheard: &Usage) -> Usage {
        let mut total = self.reported;
        total.add(unheard);
        total
    }

    pub(crate) fn unreported(&mut self) -> Usage {
        std::mem::take(&mut self.steps)
    }

    fn say(&mut self, text: &str) {
        let solid: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        self.said_chars += solid.chars().count();
        self.said.update(solid);
        self.told = true;
    }

    /// What of the final `response` was not given as text before. AGY 1.6.3 gives every text as
    /// deltas and in `response` the texts of all steps of this process, those before a client's
    /// tool call too. So what was given is taken off its start, however the steps are joined. One
    /// that does not start with it can only be the last step's text, and is given if that was not.
    fn untold(&self, response: &str) -> Option<String> {
        let mut solid = response.char_indices().filter(|(_, c)| !c.is_whitespace());
        let end = match self.said_chars {
            0 => Some(0),
            count => solid.nth(count - 1).map(|(at, c)| at + c.len_utf8()),
        };
        let given = end.filter(|end| {
            let start: String = response[..*end].chars().filter(|c| !c.is_whitespace()).collect();
            Sha256::digest(start) == self.said.clone().finalize()
        });
        let rest = match given {
            Some(0) => response,
            Some(end) if self.told => &response[end..],
            Some(end) => response[end..].trim_start(),
            None if self.told => return None,
            None => response,
        };
        (!rest.trim().is_empty()).then(|| rest.to_owned())
    }

    /// A missing thread is the only failure we can retry without replaying accepted input.
    pub(crate) fn missing_thread(&self, line: &str, id: &str) -> bool {
        if self.started || self.saw_step || !line.contains("not found") {
            return false;
        }
        let Ok(event) = serde_json::from_str::<Value>(line) else { return false };
        let result = &event["result"];
        event["event"] == "result"
            && result["status"] == "ERROR"
            && result["conversation_id"] == id
            && result["num_turns"] == 0
            && result["error"] == format!("conversation \"{id}\" not found")
            && counts(&result["usage"]) == Some(Usage::default())
    }

    /// Turns one output line of `agy --output-format stream-json` into [`CliEvent`]s.
    ///
    /// Non-JSON lines (such as PowerShell startup warnings on Windows) are ignored.
    /// `agy` reports `input_tokens` excluding `cache_read_tokens`, and `output_tokens` including
    /// `thinking_tokens`, which matches [`Usage`].
    pub fn line(&mut self, line: &str) -> Vec<CliEvent> {
        self.counted = false;
        self.step_over = false;
        let Ok(v) = serde_json::from_str::<Value>(line) else { return Vec::new() };
        match v.get("event").and_then(Value::as_str) {
            Some("init") => {
                if self.started {
                    return Vec::new();
                }
                if let (Some(id), Some(cwd)) = (v["conversation_id"].as_str(), v["init"]["cwd"].as_str()) {
                    if v["init"]["agent"] == AGENT_NAME {
                        self.init = Some(Init { id: id.to_owned(), cwd: cwd.to_owned(), first_step: None });
                    }
                }
                self.started = true;
                vec![CliEvent::MessageStart { usage: Usage::default(), model: None }]
            }
            Some("step_update") => {
                self.saw_step = true;
                let step = &v["step_update"];
                if let Some(init) = self.init.as_mut() {
                    if step["conversation_id"] != init.id {
                        self.init = None;
                    } else if step["step_type"] == "user_input" && init.first_step.is_none() {
                        init.first_step = step["step_index"].as_u64();
                    }
                }
                if step["step_type"] == "tool" {
                    self.told = false;
                    self.step_over = true;
                }
                if step.get("step_type").and_then(Value::as_str) != Some("agent_response") {
                    return Vec::new();
                }
                if step["state"] == "DONE" {
                    self.step_over = true;
                    if let (Some(index), Some(usage)) = (step["step_index"].as_u64(), counts(&step["usage"])) {
                        if self.last_step.is_none_or(|last| index > last) {
                            self.steps.add(&usage);
                            self.last_step = Some(index);
                            self.counted = true;
                        }
                    }
                }
                let Some(delta) = step.get("text_delta").and_then(Value::as_str).filter(|t| !t.is_empty()) else {
                    return Vec::new();
                };
                self.say(delta);
                let mut events = Vec::new();
                if !self.started {
                    self.started = true;
                    events.push(CliEvent::MessageStart { usage: Usage::default(), model: None });
                }
                events.push(CliEvent::Text(delta.to_owned()));
                events
            }
            Some("result") => {
                let res = &v["result"];
                if self.init.as_ref().is_some_and(|i| res["conversation_id"] != i.id) {
                    self.init = None;
                }
                let status = res.get("status").and_then(Value::as_str).unwrap_or("");
                if status != "SUCCESS" {
                    let error = res.get("error").and_then(Value::as_str).map(str::to_owned);
                    return vec![CliEvent::Result { is_error: true, text: error }];
                }
                // result.usage includes earlier user turns and every tool step. Only
                // the remainder belongs to this response. Never add a DONE step twice.
                let steps = self.unreported();
                let mut usage = match counts(&res["usage"]) {
                    Some(total) => {
                        self.total = Some(total);
                        Usage {
                            input: total.input.saturating_sub(self.reported.input),
                            cache_read: total.cache_read.saturating_sub(self.reported.cache_read),
                            output: total.output.saturating_sub(self.reported.output),
                            thinking: total.thinking.saturating_sub(self.reported.thinking),
                            ..Usage::default()
                        }
                    }
                    None => steps,
                };
                if self.missing != 0 {
                    usage.rounds = self.missing + 1;
                }
                let response = res.get("response").and_then(Value::as_str).and_then(|text| self.untold(text));
                let mut events = Vec::new();
                if !self.started {
                    self.started = true;
                    events.push(CliEvent::MessageStart { usage: Usage::default(), model: None });
                }
                events.push(CliEvent::MessageEnd { stop_reason: "end_turn".into(), usage, safety_category: None });
                events.push(CliEvent::Result { is_error: false, text: response });
                events
            }
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: Vec<OsString>) -> Vec<String> {
        args.into_iter().map(|a| a.into_string().unwrap()).collect()
    }

    #[test]
    fn resolves_model_and_effort_without_suffix_conflict() {
        assert_eq!(resolve_model_effort("gemini-4-neon", None), ("gemini-4-neon", None));
        assert_eq!(resolve_model_effort("gemini-4-neon", Some("medium")), ("gemini-4-neon", Some("medium")));
        assert_eq!(resolve_model_effort("gemini-4-neon", Some("bogus")), ("gemini-4-neon", None));
        // Suffixed id with no effort: kept as given.
        assert_eq!(resolve_model_effort("gemini-4-neon-high", None), ("gemini-4-neon-high", None));
        // Suffixed id with same effort: omit redundant --effort.
        assert_eq!(resolve_model_effort("gemini-4-neon-high", Some("high")), ("gemini-4-neon-high", None));
        // Suffixed id with different effort: strip suffix so agy does not reject with conflict.
        assert_eq!(resolve_model_effort("gemini-4-neon-high", Some("low")), ("gemini-4-neon", Some("low")));
        assert_eq!(
            resolve_model_effort("claude-sonnet-5-5-medium", Some("xhigh")),
            ("claude-sonnet-5-5", Some("xhigh"))
        );
    }

    #[test]
    fn arguments_keep_every_safety_switch() {
        let args = strings(arguments("gemini-4-neon", Some("medium"), Path::new("/tmp/x/cfg/agy-settings.json")));
        assert_eq!(
            args,
            [
                "--print=",
                "--output-format",
                "stream-json",
                "--input-format",
                "stream-json",
                "--disable-slash-commands",
                "--agent",
                "gateway",
                "--settings",
                "/tmp/x/cfg/agy-settings.json",
                "--model",
                "gemini-4-neon",
                "--effort",
                "medium",
            ]
        );
        for never in ["--dangerously-skip-permissions", "--mode", "--add-dir", "--continue", "--conversation"] {
            assert!(!args.iter().any(|a| a == never), "{never}");
        }

        // Bad model/effort never reach the command line.
        let plain = strings(arguments("--dangerously-skip-permissions", Some("--bogus"), Path::new("s.json")));
        assert!(!plain
            .iter()
            .any(|a| a == "--model" || a == "--effort" || a.contains("danger") || a.contains("bogus")));
    }

    #[test]
    fn settings_deny_every_builtin_action() {
        let without_tools: Value = serde_json::from_str(&settings_json(false)).unwrap();
        assert_eq!(without_tools["agentMode"], "");
        assert_eq!(without_tools["toolPermission"], "strict");
        assert_eq!(without_tools["allowNonWorkspaceAccess"], false);
        assert_eq!(without_tools["enableTerminalSandbox"], true);
        assert_eq!(without_tools["disableSlashCommands"], true);
        assert_eq!(without_tools["permissions"]["allow"], json!([]));
        let deny: Vec<&str> =
            without_tools["permissions"]["deny"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        for rule in ALWAYS_DENIED {
            assert!(deny.contains(&rule), "{rule}");
        }
        assert!(deny.contains(&"mcp(*)"));

        let with_tools: Value = serde_json::from_str(&settings_json(true)).unwrap();
        assert_eq!(with_tools["toolPermission"], "request-review");
        assert_eq!(with_tools["permissions"]["allow"], json!(["mcp(app/*)"]));
        let deny: Vec<&str> =
            with_tools["permissions"]["deny"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        for rule in ALWAYS_DENIED {
            assert!(deny.contains(&rule), "{rule}");
        }
        assert!(!deny.contains(&"mcp(*)"));
    }

    #[test]
    fn agent_and_mcp_configs_are_well_formed() {
        let md = agent_markdown("Be concise.");
        assert!(md.contains("excludeDefaultComponents: true"));
        assert!(md.contains("tools: []"));
        assert!(md.contains("commandExecutionPolicy: off"));
        assert!(md.ends_with("Be concise.\n"));

        let cfg: Value = serde_json::from_str(&mcp_config_json(
            4242,
            "run1",
            &Secret::new("s3cret".into()),
            Duration::from_secs(1815),
            &["get_weather", "search_mail"],
        ))
        .unwrap();
        let app = &cfg["mcpServers"]["app"];
        assert_eq!(app["serverUrl"], "http://127.0.0.1:4242/mcp/run1");
        assert_eq!(app["headers"]["Authorization"], "Bearer s3cret");
        assert_eq!(app["timeoutSeconds"], 1815);
        assert_eq!(app["tools"]["get_weather"]["eager"], true);
        assert_eq!(app["tools"]["search_mail"]["eager"], true);
    }

    fn tool(name: &str) -> ToolDef {
        ToolDef { name: name.into(), description: String::new(), parameters: json!({}) }
    }

    #[test]
    fn a_long_result_is_cut_between_characters_and_joins_again() {
        let long = LongResults::new(&[tool("read_result_part")], 100_000);
        let exact = "x".repeat(MAX_RESULT_BYTES);
        assert_eq!(long.first(exact.clone(), false, None), exact);
        let error = "x".repeat(MAX_ERROR_BYTES);
        assert_eq!(long.first(error.clone(), true, None), error);
        assert!(long.first(error + "x", true, None).len() <= MAX_RESULT_BYTES);

        let text = format!("a{}", "ü漢😀".repeat(3_500));
        let first = long.first(text.clone(), false, None);
        assert_eq!(long.kept.lock().unwrap().reads, SPARE_READS + 2 * Long::new(text.clone(), None).starts.len() + 10);
        let id = first.split('"').nth(1).unwrap().to_owned();
        let count = Long::new(text.clone(), None).starts.len();
        assert!(first.contains(&format!("Part 1 of {count} ")) && first.contains("all the others"));
        let mut joined = first.split_once('\n').unwrap().1.to_owned();
        for part in 2..=count {
            let part = long.part(&json!({"result": id, "part": part})).unwrap();
            assert!(part.len() <= MAX_RESULT_BYTES);
            joined.push_str(part.split_once('\n').unwrap().1);
        }
        assert!(first.len() <= MAX_RESULT_BYTES && joined == text);
        for wrong in [json!(0), json!(count + 1), json!(1.5), json!(-1), json!("two"), Value::Null] {
            let why = long.part(&json!({"result": id, "part": wrong})).unwrap_err();
            assert_eq!(why, format!("tool result \"{id}\" has the parts 1 to {count}: give one of these numbers"));
        }
        for number in [json!(2), json!(2.0), json!("2"), json!(" 2.0 ")] {
            assert!(long.part(&json!({"result": id, "part": number})).unwrap().starts_with("[Part 2 of "));
        }
        // Another run does not know the id.
        assert_eq!(LongResults::new(&[], 100_000).part(&json!({"result": id, "part": 2})), Err(NO_PART.to_owned()));
    }

    #[test]
    fn the_first_part_has_the_clients_notes_or_says_where_they_are() {
        for (size, whole) in [(100, true), (MAX_NOTES - openai::SENT_WITH_RESULTS.len(), true), (12_000, false)] {
            let long = LongResults::new(&[], 100_000);
            let notes = format!("{}{}", openai::SENT_WITH_RESULTS, "n".repeat(size));
            let text = format!("{}{notes}", "x".repeat(30_000));
            let first = long.first(text.clone(), false, Some(30_000));
            assert!(first.len() <= MAX_RESULT_BYTES, "{}", first.len());
            assert_eq!(first.ends_with(&notes), whole);
            assert_eq!(first.contains("begins in part 4: read that in any case."), !whole);
            let long = Long::new(text.clone(), Some(30_000));
            let joined: String = (1..=long.starts.len()).map(|n| long.part(n).unwrap()).collect();
            assert!(joined == text);
        }
    }

    /// A file that has the gateway's own words in it, as the source of this gateway does.
    #[test]
    fn only_what_the_client_sent_after_a_result_is_taken_for_its_notes() {
        let marker = openai::SENT_WITH_RESULTS;
        let file = format!("{}{marker}{}", "x".repeat(20_000), "y".repeat(9_000));
        let notes = "<system-reminder>be brief</system-reminder>";
        let result =
            |text: &str| Message::Tool { call_id: "c".into(), text: text.into(), is_error: false, images: vec![] };
        let one = result(&file);
        let with = vec![one.clone(), Message::User(notes.into())];
        let Some(AfterResults::Reminders(sent)) = openai::after_results_of(&with) else { panic!() };
        let alone = openai::trailing_results_of(std::slice::from_ref(&one));
        for (out, history, ends) in [(&alone[0], vec![one], None), (&sent[0], with, Some(format!("{marker}{notes}")))] {
            let long = LongResults::new(&[], 100_000);
            let first = long.first(out.text.clone(), out.is_error, out.notes);
            assert_eq!(first.contains("What the client sent"), ends.is_some());
            assert!(!first.contains("begins in part"));
            if let Some(ends) = ends {
                assert!(first.ends_with(&ends));
            }
            // The same parts for a process that goes on in it.
            let again = LongResults::new(&[], 100_000);
            again.restore(&[history, vec![Message::Assistant { text: String::new(), calls: vec![] }]].concat());
            let starts = |long: &LongResults| long.kept.lock().unwrap().results[0].starts.clone();
            assert_eq!(starts(&long), starts(&again));
        }
    }

    #[test]
    fn review_restore_keeps_the_id_with_a_reminder_before_the_first_result() {
        let history = [
            Message::User("Read the file".into()),
            Message::Assistant {
                text: String::new(),
                calls: ["first", "last"]
                    .map(|id| openai::CallIn { id: id.into(), name: "read".into(), arguments: "{}".into() })
                    .to_vec(),
            },
            Message::User("<system-reminder>Keep the exact result.</system-reminder>".into()),
            Message::Tool { call_id: "first".into(), text: "short".into(), is_error: false, images: vec![] },
            Message::Tool { call_id: "last".into(), text: "data\n".repeat(10_000), is_error: false, images: vec![] },
        ];
        let Some(AfterResults::Reminders(sent)) = openai::after_results_of(&history) else { panic!() };
        let result = sent.last().unwrap();
        let live = LongResults::new(&[], 100_000);
        let first = live.first(result.text.clone(), result.is_error, result.notes);
        assert!(first.contains("Keep the exact result."));
        let args = json!({"result": first.split('"').nth(1).unwrap(), "part": 2});
        let part = live.part(&args).unwrap();

        let restored = LongResults::new(&[], 100_000);
        let mut history = history.to_vec();
        history.push(Message::Assistant { text: "Read it.".into(), calls: vec![] });
        restored.restore(&history);
        assert_eq!(restored.part(&args), Ok(part));
    }

    #[test]
    fn parts_of_an_earlier_turn_may_be_read_once_more_each() {
        let long = LongResults::new(&[], 1_000_000);
        let result = |byte: &str| Message::Tool {
            call_id: "c".into(),
            text: byte.repeat(29_184),
            is_error: false,
            images: vec![],
        };
        let said = Message::Assistant { text: String::new(), calls: vec![] };
        long.restore(&[result("a"), said.clone(), result("b"), said.clone(), result("a"), said]);
        assert_eq!(long.kept.lock().unwrap().reads, SPARE_READS + 3 + 3);
    }

    #[test]
    fn restored_long_results_keep_their_original_picture_markers() {
        let tool = tool(VIEWER);
        let original = LongResults::new(std::slice::from_ref(&tool), 100_000);
        let restored = LongResults::new(&[tool], 100_000);
        let picture = Image::from_bytes(b"GIF89a picture").unwrap();
        let text = "a".repeat(MAX_RESULT_BYTES);
        let mut reply =
            crate::run::ToolReply { text: text.clone(), is_error: false, images: vec![picture.clone()], notes: None };
        original.mark_most_pictures(&mut reply);
        assert!(original.first(reply.text, false, None).contains("Part 1 of 2"));
        restored.restore(&[Message::Tool { call_id: "c".into(), text, is_error: false, images: vec![picture] }]);
        let id = original.kept.lock().unwrap().results[0].id.clone();
        let args = json!({"result": id, "part": 2});
        assert_eq!(original.part(&args), restored.part(&args));
        assert!(restored.part(&args).unwrap().contains("with the tool gateway_view_picture_2]"));
    }

    #[test]
    fn picture_retention_is_bounded_and_picture_reads_cannot_spend_text_reads() {
        let a = Image::from_bytes(b"GIF89a first").unwrap();
        let b = Image::from_bytes(b"GIF89a newer").unwrap();
        let long = LongResults::new(&[], b.data().len());
        let args = |image: &Image| json!({"picture": image.id()});
        long.add_pictures([a.clone(), a.clone(), b.clone()]);
        assert!(long.picture(&args(&a)).unwrap_err().contains("no longer available"));
        for _ in 0..SPARE_READS + 1 {
            assert_eq!(*long.picture(&args(&b)).unwrap(), b);
        }
        assert!(long.picture(&args(&b)).unwrap_err().contains("read limit"));
        assert!(!long.is_spent());
        assert_eq!(long.part(&json!({})), Err(NO_PART.to_owned()));
        assert_eq!(long.pictures.lock().unwrap().bytes, b.data().len());
    }

    /// The shapes recorded with AGY 1.6.3, and others the final `response` could have.
    #[test]
    fn the_final_response_gives_only_what_was_not_given() {
        let step = |kind: &str, text: &str| {
            json!({"event":"step_update","step_update":{"state":"DONE","step_type":kind,"text_delta":text}}).to_string()
        };
        // Texts given as deltas, with a tool step after each, and after the last when `silent`.
        for (texts, silent, response, rest) in [
            (
                vec!["Starting now.\n", "Reading the rest.\n", "MARK\n"],
                false,
                "Starting now.\nReading the rest.\nMARK\n",
                None,
            ),
            (vec!["Looking."], true, "Looking.", None),
            (vec!["Looking.", "Reading."], true, "Looking.\n\nReading.\n\nAll good.", Some("All good.")),
            (vec!["Pending.\n"], true, "Pending.\nPending.\n", Some("Pending.\n")),
            (vec!["Status: "], true, "Status: Status: complete", Some("Status: complete")),
            (vec!["Looking."], true, "All good.", Some("All good.")),
            (vec!["Looking.", "All good."], false, "All good.", None),
            (vec!["Hel"], false, "Hello  world", Some("lo  world")),
            (vec![], true, "\n indented", Some("\n indented")),
        ] {
            let mut t = Translator::default();
            for (n, text) in texts.iter().enumerate() {
                t.line(&step("agent_response", text));
                if silent || n + 1 < texts.len() {
                    t.line(&step("tool", ""));
                }
            }
            assert_eq!(t.untold(response).as_deref(), rest, "{texts:?} {response:?}");
        }
    }

    #[test]
    fn the_store_of_long_results_never_holds_more_than_its_bound() {
        let long = LongResults::new(&[], 100_000);
        let held = || long.kept.lock().unwrap().results.iter().map(|l| l.text.len()).collect::<Vec<_>>();
        for (byte, size, left) in [
            ("a", 60_000, vec![60_000]),
            ("b", 40_000, vec![60_000, 40_000]),
            ("b", 40_000, vec![60_000, 40_000]),
            ("c", 20_000, vec![40_000, 20_000]),
        ] {
            long.first(byte.repeat(size), false, None);
            assert_eq!(held(), left, "{byte}");
        }
        let over = long.first("d".repeat(100_001), false, None);
        assert!(over.contains("more than the gateway can keep") && over.len() <= MAX_RESULT_BYTES);
        long.restore(&[Message::Tool {
            call_id: "c".into(),
            text: "e".repeat(100_001),
            is_error: false,
            images: vec![],
        }]);
        assert_eq!(held(), [40_000, 20_000]);
    }

    #[test]
    fn the_readers_name_is_its_own_and_short_enough_among_many_like_it() {
        let mut tools = vec![tool("read_result_part")];
        tools.extend((1..200).map(|n| tool(&format!("read_result_part_{n}"))));
        tools.extend((1..48).map(|n| tool(&format!("read_result_part{}", "_".repeat(n)))));
        let name = LongResults::new(&tools, 1).tool;
        assert_eq!(name, "read_result_part_200");
        assert!(name.len() <= openai::CLI_TOOL_NAME_MAX);
    }

    #[test]
    fn environment_is_scrubbed() {
        let source = |name: &str| -> Option<OsString> {
            match name {
                "PATH"
                | "HOME"
                | "CLAUDE_CONFIG_DIR"
                | "CODEX_HOME"
                | "MODEL_GATEWAY_KEY"
                | "ANTHROPIC_API_KEY"
                | "OPENAI_API_KEY"
                | "GEMINI_API_KEY"
                | "CLAUDE_CODE_OAUTH_TOKEN"
                | "AWS_SECRET_ACCESS_KEY" => Some(format!("val-{name}").into()),
                _ => None,
            }
        };
        let env = child_env(&source);
        let names: Vec<String> = env.iter().map(|(k, _)| k.clone().into_string().unwrap()).collect();
        assert_eq!(names, ["PATH", "HOME"]);
    }

    #[test]
    fn translates_stream_json_and_ignores_powershell_warning() {
        let lines = [
            "Attempting to perform the InitializeDefaultDrives operation on the 'FileSystem' provider failed.",
            r#"{"event":"init","conversation_id":"abc","init":{"model":"gemini-4-neon","permission_mode":"strict"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":0,"state":"DONE","step_type":"user_input"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"Hel"}}"#,
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"lo!"}}"#,
            r#"{"event":"result","result":{"status":"SUCCESS","response":"Hello!","usage":{"input_tokens":423,"output_tokens":110,"thinking_tokens":72,"cache_read_tokens":50,"total_tokens":533}}}"#,
        ];
        let mut t = Translator::default();
        let events: Vec<CliEvent> = lines.iter().flat_map(|l| t.line(l)).collect();
        let usage = Usage { input: 423, cache_read: 50, output: 110, thinking: 72, ..Usage::default() };
        assert_eq!(
            events,
            [
                CliEvent::MessageStart { usage: Usage::default(), model: None },
                CliEvent::Text("Hel".into()),
                CliEvent::Text("lo!".into()),
                CliEvent::MessageEnd { stop_reason: "end_turn".into(), usage, safety_category: None },
                // All of it was given as text already.
                CliEvent::Result { is_error: false, text: None },
            ]
        );
    }

    #[test]
    fn accepts_only_a_zero_usage_missing_conversation_before_any_progress() {
        let mut t = Translator::default();
        let mut event = json!({"event":"result","result":{
            "status":"ERROR","conversation_id":"a","num_turns":0,
            "error":"conversation \"a\" not found","usage":{"input_tokens":0,"output_tokens":0}
        }});
        let missing = event.to_string();
        assert!(t.missing_thread(&missing, "a"));
        assert!(!t.missing_thread(&missing, "b"));
        event["result"]["usage"]["input_tokens"] = json!(13);
        assert!(!t.missing_thread(&event.to_string(), "a"));
        t.line(r#"{"event":"step_update","step_update":{"step_type":"user_input"}}"#);
        assert!(!t.missing_thread(&missing, "a"));
        let mut initialized = Translator::default();
        initialized.line(r#"{"event":"init"}"#);
        assert!(!initialized.missing_thread(&missing, "a"));
    }

    #[test]
    fn translates_error_result() {
        let mut t = Translator::default();
        let events = t.line(r#"{"event":"result","result":{"status":"ERROR","response":"","error":"bad model"}}"#);
        assert_eq!(events, [CliEvent::Result { is_error: true, text: Some("bad model".into()) }]);
    }

    #[test]
    fn a_used_up_plan_is_told_from_other_errors() {
        let hms = |h: u64, m: u64, s: u64| Some(Some(Duration::from_secs(h * 3600 + m * 60 + s)));
        let recorded = "5-hour third-party usage limit reached. Switch to Gemini models or wait for your limit to \
                        reset. Resets in 4h29m17s.";
        assert_eq!(usage_limit(recorded), hms(4, 29, 17));
        assert_eq!(usage_limit("5-hour usage limit reached. Resets in 12m0s."), hms(0, 12, 0));
        assert_eq!(usage_limit("Individual quota reached. Resets in 100h0m9s."), hms(100, 0, 9));
        assert_eq!(usage_limit("third-party quota reached"), Some(None));
        for no_time in ["soon.", "3d4h.", "4h29.", "h.", "9999999h.", "0s.", "99999999999999999999h."] {
            assert_eq!(usage_limit(&format!("Individual quota reached. Resets in {no_time}")), Some(None), "{no_time}");
        }
        for other in [
            "",
            "bad model",
            "No capacity available for model claude-opus-5-5-medium on the server",
            "the tool said: Usage limit reached for today",
            "disk quota reached",
            "Could not read notes.md. 5-hour usage limit reached.",
        ] {
            assert_eq!(usage_limit(other), None, "{other}");
        }
    }
}
