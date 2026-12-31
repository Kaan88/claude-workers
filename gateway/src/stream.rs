//! Reading the CLI's `--output-format stream-json --include-partial-messages` output.
//!
//! Only a few events matter: visible thinking and text deltas (never signatures or redacted
//! thinking), the tool_use blocks of an assistant message (start, argument fragments, stop), the
//! message's stop reason and token usage, and the final `result` line.

use std::collections::BTreeMap;

use serde_json::Value;

/// How the CLI names the tools of the gateway's MCP server (the server is called "app").
pub const TOOL_PREFIX: &str = "mcp__app__";

/// Tokens of one or more model turns, as the Messages API counts them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// At a tool boundary the CLI may not have provided this step's counts yet.
    pub provisional: bool,
    /// AGY result covering more than one round because intermediate counts were unavailable.
    pub rounds: u32,
    pub input: u64,
    pub cache_creation: u64,
    pub cache_read: u64,
    pub output: u64,
    /// Of `cache_creation`: the tokens written for five minutes and for an hour, as the service
    /// split them (the CLI chooses the time, not the client).
    pub cache_5m: u64,
    pub cache_1h: u64,
    /// Of `output`: the tokens of the model's thinking, whether or not the answer shows its text.
    pub thinking: u64,
    /// The service tier the service said it answered in.
    pub tier: Tier,
}

/// The service tier of a model turn, in the Messages API's words.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Tier {
    /// The CLI did not say.
    #[default]
    Unknown,
    Standard,
    Priority,
    Batch,
}

impl Tier {
    /// The Messages API's word (`usage.service_tier`).
    pub fn anthropic(self) -> Option<&'static str> {
        match self {
            Tier::Unknown => None,
            Tier::Standard => Some("standard"),
            Tier::Priority => Some("priority"),
            Tier::Batch => Some("batch"),
        }
    }

    /// OpenAI's word for the same tier (`service_tier`), where it has one.
    pub fn openai(self) -> Option<&'static str> {
        match self {
            Tier::Standard => Some("default"),
            Tier::Priority => Some("priority"),
            Tier::Unknown | Tier::Batch => None,
        }
    }
}

impl Usage {
    pub fn add(&mut self, other: &Usage) {
        self.rounds = self.rounds.saturating_add(other.rounds);
        self.input = self.input.saturating_add(other.input);
        self.cache_creation = self.cache_creation.saturating_add(other.cache_creation);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.output = self.output.saturating_add(other.output);
        self.cache_5m = self.cache_5m.saturating_add(other.cache_5m);
        self.cache_1h = self.cache_1h.saturating_add(other.cache_1h);
        self.thinking = self.thinking.saturating_add(other.thinking);
        if other.tier != Tier::Unknown {
            self.tier = other.tier;
        }
    }

    /// Every input token: uncached, written to the cache and read from it.
    pub fn prompt(&self) -> u64 {
        self.input.saturating_add(self.cache_creation).saturating_add(self.cache_read)
    }

    /// Whether the split of the cache writes is known: the two parts come to the whole.
    pub fn cache_split_known(&self) -> bool {
        self.cache_5m.saturating_add(self.cache_1h) == self.cache_creation
    }

    /// The usage of a turn's end, with what only the turn's start said: the service tier.
    pub fn after(mut self, start: Option<&Usage>) -> Usage {
        if let (Tier::Unknown, Some(start)) = (self.tier, start) {
            self.tier = start.tier;
        }
        self
    }

    pub(crate) fn of(v: Option<&Value>) -> Usage {
        let n = |k: &str| v.and_then(|u| u.get(k)).and_then(Value::as_u64).unwrap_or(0);
        let split = |from: &Value, k: &str| from.get("cache_creation").and_then(|c| c.get(k)).and_then(Value::as_u64);
        // A turn's start names the split itself; its end names it for each of its API calls.
        let calls = v.and_then(|u| u.get("iterations")).and_then(Value::as_array);
        let written = |k: &str| {
            v.and_then(|u| split(u, k))
                .or_else(|| calls.map(|list| list.iter().filter_map(|call| split(call, k)).sum()))
                .unwrap_or(0)
        };
        let tier = match v.and_then(|u| u.get("service_tier")).and_then(Value::as_str) {
            Some("standard") => Tier::Standard,
            Some("priority") => Tier::Priority,
            Some("batch") => Tier::Batch,
            _ => Tier::Unknown,
        };
        let details = v.and_then(|u| u.get("output_tokens_details"));
        Usage {
            provisional: false,
            rounds: 0,
            input: n("input_tokens"),
            cache_creation: n("cache_creation_input_tokens"),
            cache_read: n("cache_read_input_tokens"),
            output: n("output_tokens"),
            cache_5m: written("ephemeral_5m_input_tokens"),
            cache_1h: written("ephemeral_1h_input_tokens"),
            thinking: details.and_then(|d| d.get("thinking_tokens")).and_then(Value::as_u64).unwrap_or(0),
            tier,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum CliEvent {
    Thinking {
        index: u64,
        text: String,
    },
    Text(String),
    ToolStart {
        index: u64,
        id: String,
        name: String,
    },
    ToolInput {
        index: u64,
        partial: String,
    },
    BlockStop {
        index: u64,
    },
    /// The start of one model turn, with the input usage the service gave at once.
    MessageStart {
        usage: Usage,
        model: Option<String>,
    },
    /// The end of one model turn, with its usage (the `message_delta` of each API call).
    MessageEnd {
        stop_reason: String,
        usage: Usage,
        safety_category: Option<String>,
    },
    /// Request id on a top-level Claude assistant frame, for matching late refusal notices.
    ClaudeRequest(String),
    SafetyNotice(SafetyNotice),
    Result {
        is_error: bool,
        text: Option<String>,
    },
    /// The CLI says why the service gave no answer (see [`Refused`]); its `result` follows.
    Refused(Refused),
    /// Claude: the model the CLI runs, by its full name (an alias like `opus` says too little).
    Model(String),
    /// Claude: what became of the input line with this id (its `uuid`).
    Input {
        id: String,
        state: InputState,
    },
    Other,
}

/// Structured details from Claude Code's top-level refusal notice. No prose or transcript data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafetyNotice {
    pub(crate) continued: bool,
    pub(crate) category: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) fallback_model: Option<String>,
    pub(crate) request_id: Option<String>,
}

/// Only short ASCII identifiers may reach the wire or the log from classifier metadata.
pub(crate) fn safety_word(s: &str) -> Option<String> {
    (!s.is_empty()
        && s.len() <= 96
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')))
    .then(|| s.to_owned())
}

fn safety_notice(v: &Value, continued: bool) -> CliEvent {
    if v["scope"] == "local"
        || !v["parent_tool_use_id"].is_null()
        || (continued && !v["direction"].is_null() && v["direction"] != "retry")
    {
        return CliEvent::Other;
    }
    let word = |key: &str| v[key].as_str().and_then(safety_word);
    CliEvent::SafetyNotice(SafetyNotice {
        continued,
        category: word("api_refusal_category"),
        model: word("original_model"),
        fallback_model: continued.then(|| word("fallback_model")).flatten(),
        request_id: word("request_id"),
    })
}

/// What the Claude CLI says of a line of its input (`command_lifecycle`, CLI 2.1.355).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputState {
    /// It was read, and goes to the model before its next step.
    Queued,
    /// It is on its way to the model.
    Started,
}

/// Why the service gave the CLI no answer, where the gateway can tell the client something more
/// useful than that the CLI failed. Read from the CLI's own fixed words, never passed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The conversation is longer than the model's context window.
    TooLong,
    /// Codex refused its input text before calling the model.
    CodexInputTooLong(u64),
    /// The login's plan is exhausted; the raw Unix reset may be in seconds or milliseconds.
    UsageLimit(Option<u64>),
    /// The provider temporarily has no model capacity.
    Capacity,
    /// Codex reported an image content policy refusal in a failed turn.
    ImageContentPolicy,
}

impl Refused {
    pub(crate) fn with_reset_from(self, earlier: Option<Self>) -> Self {
        match (self, earlier) {
            (Self::UsageLimit(None), Some(Self::UsageLimit(Some(at)))) => Self::UsageLimit(Some(at)),
            _ => self,
        }
    }
}

/// What the CLI writes, as the answer's text, for a conversation that does not fit the model
/// (CLI 2.1.333, with and without a call to the service).
const PROMPT_TOO_LONG: &str = "Prompt is too long";

/// The message the CLI makes up in the model's place when the service gave no answer: it names
/// the kind of failure in `error` (the Agent SDK's `rate_limit`, `invalid_request`, ...).
fn refusal_of(v: &Value) -> CliEvent {
    let made_up = v.get("message").and_then(|m| m.get("model")).and_then(Value::as_str) == Some("<synthetic>");
    let text = v.get("message").and_then(|m| m.get("content")).and_then(|c| c.get(0)).and_then(|b| b.get("text"));
    match v.get("error").and_then(Value::as_str) {
        Some("rate_limit") if made_up => CliEvent::Refused(Refused::UsageLimit(None)),
        Some("overloaded" | "overloaded_error") if made_up => CliEvent::Refused(Refused::Capacity),
        Some("invalid_request") if made_up && text.and_then(Value::as_str).is_some_and(too_long) => {
            CliEvent::Refused(Refused::TooLong)
        }
        _ => CliEvent::Other,
    }
}

/// Whether a text of the CLI's own says that the conversation does not fit the model.
pub fn too_long(text: &str) -> bool {
    text.starts_with(PROMPT_TOO_LONG)
}

/// One line of the CLI's output.
pub fn parse_line(line: &str) -> CliEvent {
    let Ok(v) = serde_json::from_str::<Value>(line) else { return CliEvent::Other };
    match v.get("type").and_then(Value::as_str) {
        Some("result") => CliEvent::Result {
            is_error: v.get("is_error").and_then(Value::as_bool).unwrap_or(true),
            text: v.get("result").and_then(Value::as_str).map(str::to_owned),
        },
        Some("rate_limit_event") if v["rate_limit_info"]["status"] == "rejected" => {
            CliEvent::Refused(Refused::UsageLimit(v["rate_limit_info"]["resetsAt"].as_u64()))
        }
        Some("stream_event") => {
            // Events of a sub-agent carry the id of the tool call that started it; there are none
            // with every built-in tool off, and they are never the answer.
            if v.get("parent_tool_use_id").is_some_and(|p| !p.is_null()) {
                return CliEvent::Other;
            }
            v.get("event").map(stream_event).unwrap_or(CliEvent::Other)
        }
        Some("assistant") if v["parent_tool_use_id"].is_null() => match refusal_of(&v) {
            CliEvent::Other => {
                v["request_id"].as_str().and_then(safety_word).map_or(CliEvent::Other, CliEvent::ClaudeRequest)
            }
            failure => failure,
        },
        Some("system") if v["subtype"] == "model_refusal_fallback" => safety_notice(&v, true),
        Some("system") if v["subtype"] == "model_refusal_no_fallback" => safety_notice(&v, false),
        Some("system") if v["subtype"] == "init" => {
            v["model"].as_str().map_or(CliEvent::Other, |model| CliEvent::Model(model.to_owned()))
        }
        Some("command_lifecycle") => {
            let state = match v["state"].as_str() {
                Some("queued") => InputState::Queued,
                Some("started") => InputState::Started,
                _ => return CliEvent::Other,
            };
            v["command_uuid"].as_str().map_or(CliEvent::Other, |id| CliEvent::Input { id: id.to_owned(), state })
        }
        _ => CliEvent::Other,
    }
}

fn stream_event(e: &Value) -> CliEvent {
    let index = e.get("index").and_then(Value::as_u64).unwrap_or(0);
    match e.get("type").and_then(Value::as_str) {
        Some("content_block_start") => {
            let block = e.get("content_block");
            let field = |k: &str| block.and_then(|b| b.get(k)).and_then(Value::as_str);
            match field("type") {
                Some("tool_use") => match (field("id"), field("name")) {
                    (Some(id), Some(name)) => CliEvent::ToolStart { index, id: id.to_owned(), name: name.to_owned() },
                    _ => CliEvent::Other,
                },
                Some("thinking") => match field("thinking") {
                    Some(t) if !t.is_empty() => CliEvent::Thinking { index, text: t.to_owned() },
                    _ => CliEvent::Other,
                },
                _ => CliEvent::Other,
            }
        }
        Some("content_block_delta") => {
            let delta = e.get("delta");
            let field = |k: &str| delta.and_then(|d| d.get(k)).and_then(Value::as_str);
            match field("type") {
                Some("text_delta") => match field("text") {
                    Some(t) if !t.is_empty() => CliEvent::Text(t.to_owned()),
                    _ => CliEvent::Other,
                },
                Some("thinking_delta") => match field("thinking") {
                    Some(t) if !t.is_empty() => CliEvent::Thinking { index, text: t.to_owned() },
                    _ => CliEvent::Other,
                },
                Some("input_json_delta") => {
                    CliEvent::ToolInput { index, partial: field("partial_json").unwrap_or("").to_owned() }
                }
                _ => CliEvent::Other,
            }
        }
        Some("content_block_stop") => CliEvent::BlockStop { index },
        Some("message_start") => CliEvent::MessageStart {
            usage: Usage::of(e["message"].get("usage")),
            model: e["message"]["model"].as_str().and_then(safety_word),
        },
        Some("message_delta") => match e["delta"]["stop_reason"].as_str() {
            Some(reason) => CliEvent::MessageEnd {
                stop_reason: reason.to_owned(),
                usage: Usage::of(e.get("usage")),
                safety_category: if reason == "refusal" {
                    e["delta"]["stop_details"]["category"].as_str().and_then(safety_word)
                } else {
                    None
                },
            },
            None => CliEvent::Other,
        },
        _ => CliEvent::Other,
    }
}

/// A finished tool_use block of the gateway's own MCP server.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolUse {
    /// The CLI's `toolu_...` id.
    pub id: String,
    /// The client's tool name, without the `mcp__app__` prefix.
    pub name: String,
    /// The arguments as one compact JSON object text (`{}` when the model gave none). None:
    /// what the model wrote could not be read as that (more than [`MAX_ARGUMENTS`], or not one
    /// JSON object). Such a call is never handed to a client as a call with other arguments.
    pub arguments: Option<String>,
}

/// The most bytes of arguments one tool call may have.
pub const MAX_ARGUMENTS: usize = 1024 * 1024;

#[derive(Debug, Default)]
struct Pending {
    id: String,
    name: String,
    json: String,
    /// The arguments went over [`MAX_ARGUMENTS`]; what came of them was let go.
    too_large: bool,
}

/// Gathers the tool_use blocks of one assistant message.
#[derive(Debug, Default)]
pub struct Turn {
    open: BTreeMap<u64, Pending>,
    done: Vec<ToolUse>,
}

impl Turn {
    pub fn start(&mut self, index: u64, id: String, name: String) {
        self.open.insert(index, Pending { id, name, json: String::new(), too_large: false });
    }

    pub fn input(&mut self, index: u64, partial: &str) {
        if let Some(p) = self.open.get_mut(&index) {
            // Arguments are small; a runaway one is not kept, and the call is marked.
            if !p.too_large && p.json.len() + partial.len() <= MAX_ARGUMENTS {
                p.json.push_str(partial);
            } else {
                p.too_large = true;
                p.json = String::new();
            }
        }
    }

    pub fn stop(&mut self, index: u64) {
        let Some(p) = self.open.remove(&index) else { return };
        // Tools of other servers cannot exist (strict MCP config, built-ins off); skip any.
        let Some(name) = p.name.strip_prefix(TOOL_PREFIX) else { return };
        let given = if p.json.trim().is_empty() { "{}" } else { &p.json };
        let arguments = match serde_json::from_str::<Value>(given) {
            Ok(v @ Value::Object(_)) if !p.too_large => Some(v.to_string()),
            _ => None,
        };
        self.done.push(ToolUse { id: p.id, name: name.to_owned(), arguments });
    }

    /// Both complete and interrupted tool calls of a stopped message, never to be run.
    pub fn discard(&mut self) -> impl Iterator<Item = String> {
        let open = std::mem::take(&mut self.open);
        let done = std::mem::take(&mut self.done);
        open.into_values().map(|p| p.id).chain(done.into_iter().map(|call| call.id))
    }

    /// The calls of the message, in order; the turn starts empty again.
    pub fn take(&mut self) -> Vec<ToolUse> {
        self.open.clear();
        std::mem::take(&mut self.done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROBE: &str = include_str!("../tests/data/probe-out.jsonl");

    #[test]
    fn reads_the_probe_stream() {
        let mut turn = Turn::default();
        let mut text = String::new();
        let mut turns = Vec::new();
        let mut result = None;
        let mut total = Usage::default();
        let mut start = None;
        for line in PROBE.lines() {
            match parse_line(line) {
                CliEvent::Text(t) => text.push_str(&t),
                CliEvent::ToolStart { index, id, name } => turn.start(index, id, name),
                CliEvent::ToolInput { index, partial } => turn.input(index, &partial),
                CliEvent::BlockStop { index } => turn.stop(index),
                CliEvent::MessageEnd { stop_reason, usage, .. } => {
                    total.add(&usage.after(start.as_ref()));
                    turns.push((stop_reason, turn.take()))
                }
                CliEvent::Result { is_error, text } => result = Some((is_error, text)),
                CliEvent::MessageStart { usage, .. } => start = Some(usage),
                CliEvent::Thinking { .. }
                | CliEvent::Refused(_)
                | CliEvent::Model(_)
                | CliEvent::ClaudeRequest(_)
                | CliEvent::SafetyNotice(_)
                | CliEvent::Input { .. }
                | CliEvent::Other => {}
            }
        }
        assert_eq!(turns.len(), 2);
        // The two API calls of the probe: their message_delta usage, added up, with the split of
        // the cache writes (all for an hour, as the CLI asks) and the tier their starts named.
        let counted = Usage { input: 4, cache_creation: 1848, cache_read: 1621, output: 151, ..Usage::default() };
        assert_eq!(total, Usage { cache_1h: 1848, tier: Tier::Standard, ..counted });
        assert!(total.cache_split_known());
        assert_eq!(start.map(|s| (s.cache_1h, s.tier)), Some((227, Tier::Standard)));
        let (reason, calls) = &turns[0];
        assert_eq!(reason, "tool_use");
        assert_eq!(
            calls,
            &vec![
                ToolUse {
                    id: "toolu_012Y1N72oUnXUJsGDSPr7Cf8".into(),
                    name: "search_mail".into(),
                    arguments: Some("{\"query\":\"invoice\"}".into())
                },
                ToolUse {
                    id: "toolu_01DQCokdEefYDhPYWStCzWVM".into(),
                    name: "list_folders".into(),
                    arguments: Some("{}".into())
                },
            ]
        );
        assert_eq!(turns[1].0, "end_turn");
        assert!(turns[1].1.is_empty());
        let (is_error, final_text) = result.unwrap();
        assert!(!is_error);
        assert_eq!(final_text.unwrap(), text);
        assert!(text.starts_with("Your search for \"invoice\""));
    }

    #[test]
    fn ignores_noise_and_foreign_tools() {
        assert_eq!(parse_line("not json"), CliEvent::Other);
        assert_eq!(parse_line(r#"{"type":"system","subtype":"init"}"#), CliEvent::Other);
        let sub = r#"{"type":"stream_event","parent_tool_use_id":"toolu_x","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"x"}}}"#;
        assert_eq!(parse_line(sub), CliEvent::Other);
        let mut turn = Turn::default();
        turn.start(0, "toolu_1".into(), "Bash".into());
        turn.stop(0);
        turn.start(1, "toolu_2".into(), "mcp__app__t".into());
        turn.input(1, "[1,2]");
        turn.stop(1);
        // Arguments that are no JSON object, cut short or too large are not made into `{}`:
        // the call is marked as one that could not be read.
        assert_eq!(turn.take(), vec![ToolUse { id: "toolu_2".into(), name: "t".into(), arguments: None }]);
        let arguments_of = |parts: &[&str]| {
            let mut turn = Turn::default();
            turn.start(0, "toolu_3".into(), "mcp__app__t".into());
            for part in parts {
                turn.input(0, part);
            }
            turn.stop(0);
            turn.take().remove(0).arguments
        };
        assert_eq!(arguments_of(&[]).as_deref(), Some("{}"));
        assert_eq!(arguments_of(&["", " "]).as_deref(), Some("{}"));
        assert_eq!(arguments_of(&["{\"a\"", ": 1}"]).as_deref(), Some("{\"a\":1}"));
        assert_eq!(arguments_of(&["{\"a\": "]), None);
        let half = "x".repeat(MAX_ARGUMENTS / 2);
        let (open, close) = (format!("{{\"a\":\"{half}"), format!("{half}\"}}"));
        assert_eq!(arguments_of(&[&open, &close]), None, "over the size");
        assert_eq!(arguments_of(&[&open, &close, "{}"]), None, "and what follows does not make it whole again");
        assert!(arguments_of(&[&open, "\"}"]).is_some());
        assert_eq!(parse_line(r#"{"type":"result"}"#), CliEvent::Result { is_error: true, text: None });
    }

    /// What CLI 2.1.333 wrote for a conversation of 600000 tokens and a model that takes 200000
    /// (shortened): a message of its own making that names the failure, then an error result.
    #[test]
    fn reads_why_the_service_gave_no_answer() {
        let made_up = |error: &str, text: &str| {
            serde_json::json!({"type": "assistant", "message": {"id": "50c6dc92", "model": "<synthetic>",
                "role": "assistant", "stop_reason": "stop_sequence", "type": "message",
                "content": [{"type": "text", "text": text}]},
                "parent_tool_use_id": null, "error": error, "is_api_error_message": true})
            .to_string()
        };
        assert_eq!(parse_line(&made_up("invalid_request", "Prompt is too long")), CliEvent::Refused(Refused::TooLong));
        assert_eq!(
            parse_line(&made_up("rate_limit", "You've hit your limit")),
            CliEvent::Refused(Refused::UsageLimit(None))
        );
        // Another invalid request, another failure, and the model's own messages say nothing.
        assert_eq!(parse_line(&made_up("invalid_request", "Something else")), CliEvent::Other);
        assert_eq!(parse_line(&made_up("authentication_failed", "Prompt is too long")), CliEvent::Other);
        let real = r#"{"type":"assistant","message":{"model":"claude-haiku-4-5","content":[{"type":"text","text":"Prompt is too long"}]},"parent_tool_use_id":null,"error":"rate_limit"}"#;
        assert_eq!(parse_line(real), CliEvent::Other);
        assert!(too_long("Prompt is too long") && !too_long("The prompt is too long"));
    }

    /// The end of a turn as CLI 2.1.333 writes it: the thinking's tokens, and the split of the
    /// cache writes under each API call of the turn.
    #[test]
    fn reads_thinking_tokens_and_the_split_of_a_turns_end() {
        let end = r#"{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null,"stop_details":null,"container":null},"usage":{"input_tokens":694,"cache_creation_input_tokens":30,"cache_read_input_tokens":5,"output_tokens":267,"output_tokens_details":{"thinking_tokens":164},"iterations":[{"input_tokens":694,"output_tokens":267,"cache_read_input_tokens":5,"cache_creation_input_tokens":30,"cache_creation":{"ephemeral_5m_input_tokens":10,"ephemeral_1h_input_tokens":20},"type":"message"}]}}}"#;
        let CliEvent::MessageEnd { usage, .. } = parse_line(end) else { panic!("a turn's end") };
        assert_eq!((usage.thinking, usage.cache_5m, usage.cache_1h, usage.tier), (164, 10, 20, Tier::Unknown));
        let start = Usage { tier: Tier::Priority, ..Usage::default() };
        assert_eq!(usage.after(Some(&start)).tier, Tier::Priority);
        assert_eq!(
            (Tier::Standard.openai(), Tier::Batch.openai(), Tier::Batch.anthropic()),
            (Some("default"), None, Some("batch"))
        );
        // Without a split, none is known unless nothing was written.
        let bare = Usage { cache_creation: 3, ..Usage::default() };
        assert!(!bare.cache_split_known() && Usage::default().cache_split_known());
    }

    #[test]
    fn reads_visible_thinking_and_drops_signatures_and_redacted_blocks() {
        let wrap = |event: serde_json::Value| {
            serde_json::json!({"type": "stream_event", "parent_tool_use_id": null, "event": event}).to_string()
        };
        assert_eq!(
            parse_line(&wrap(serde_json::json!({
                "type": "content_block_start", "index": 0,
                "content_block": {"type": "thinking", "thinking": ""}
            }))),
            CliEvent::Other
        );
        assert_eq!(
            parse_line(&wrap(serde_json::json!({
                "type": "content_block_start", "index": 2,
                "content_block": {"type": "thinking", "thinking": "Initial "}
            }))),
            CliEvent::Thinking { index: 2, text: "Initial ".into() }
        );
        assert_eq!(
            parse_line(&wrap(serde_json::json!({
                "type": "content_block_delta", "index": 2,
                "delta": {"type": "thinking_delta", "thinking": "Step 1."}
            }))),
            CliEvent::Thinking { index: 2, text: "Step 1.".into() }
        );
        // Omitted thinking, signatures, redacted thinking and subagent thinking never pass through.
        assert_eq!(
            parse_line(&wrap(serde_json::json!({
                "type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "", "estimated_tokens": 50}
            }))),
            CliEvent::Other
        );
        assert_eq!(
            parse_line(&wrap(serde_json::json!({
                "type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": "sig_abc"}
            }))),
            CliEvent::Other
        );
        assert_eq!(
            parse_line(&wrap(serde_json::json!({
                "type": "content_block_start", "index": 1,
                "content_block": {"type": "redacted_thinking", "data": "ENC_BLOB"}
            }))),
            CliEvent::Other
        );
        let sub = r#"{"type":"stream_event","parent_tool_use_id":"toolu_x","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hidden"}}}"#;
        assert_eq!(parse_line(sub), CliEvent::Other);
    }
}
