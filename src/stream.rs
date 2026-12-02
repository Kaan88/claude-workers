//! Reading the CLI's `--output-format stream-json --include-partial-messages` output.
//!
//! Only a few events matter: text deltas, the tool_use blocks of an assistant message (start,
//! argument fragments, stop), the message's stop reason and token usage, and the final `result`
//! line.

use std::collections::BTreeMap;

use serde_json::Value;

/// How the CLI names the tools of the bridge's MCP server (the server is called "app").
pub const TOOL_PREFIX: &str = "mcp__app__";

/// Tokens of one or more model turns, as the Messages API counts them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub cache_creation: u64,
    pub cache_read: u64,
    pub output: u64,
}

impl Usage {
    pub fn add(&mut self, other: &Usage) {
        self.input = self.input.saturating_add(other.input);
        self.cache_creation = self.cache_creation.saturating_add(other.cache_creation);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.output = self.output.saturating_add(other.output);
    }

    /// Every input token: uncached, written to the cache and read from it.
    pub fn prompt(&self) -> u64 {
        self.input.saturating_add(self.cache_creation).saturating_add(self.cache_read)
    }

    fn of(v: Option<&Value>) -> Usage {
        let n = |k: &str| v.and_then(|u| u.get(k)).and_then(Value::as_u64).unwrap_or(0);
        Usage {
            input: n("input_tokens"),
            cache_creation: n("cache_creation_input_tokens"),
            cache_read: n("cache_read_input_tokens"),
            output: n("output_tokens"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum CliEvent {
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
    },
    /// The end of one model turn, with its usage (the `message_delta` of each API call).
    MessageEnd {
        stop_reason: String,
        usage: Usage,
    },
    Result {
        is_error: bool,
        text: Option<String>,
    },
    Other,
}

/// One line of the CLI's output.
pub fn parse_line(line: &str) -> CliEvent {
    let Ok(v) = serde_json::from_str::<Value>(line) else { return CliEvent::Other };
    match v.get("type").and_then(Value::as_str) {
        Some("result") => CliEvent::Result {
            is_error: v.get("is_error").and_then(Value::as_bool).unwrap_or(true),
            text: v.get("result").and_then(Value::as_str).map(str::to_owned),
        },
        Some("stream_event") => {
            // Events of a sub-agent carry the id of the tool call that started it; there are none
            // with every built-in tool off, and they are never the answer.
            if v.get("parent_tool_use_id").is_some_and(|p| !p.is_null()) {
                return CliEvent::Other;
            }
            v.get("event").map(stream_event).unwrap_or(CliEvent::Other)
        }
        _ => CliEvent::Other,
    }
}

fn stream_event(e: &Value) -> CliEvent {
    let index = e.get("index").and_then(Value::as_u64).unwrap_or(0);
    match e.get("type").and_then(Value::as_str) {
        Some("content_block_start") => {
            let block = e.get("content_block");
            if block.and_then(|b| b.get("type")).and_then(Value::as_str) != Some("tool_use") {
                return CliEvent::Other;
            }
            let field = |k: &str| block.and_then(|b| b.get(k)).and_then(Value::as_str).map(str::to_owned);
            match (field("id"), field("name")) {
                (Some(id), Some(name)) => CliEvent::ToolStart { index, id, name },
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
                Some("input_json_delta") => {
                    CliEvent::ToolInput { index, partial: field("partial_json").unwrap_or("").to_owned() }
                }
                _ => CliEvent::Other,
            }
        }
        Some("content_block_stop") => CliEvent::BlockStop { index },
        Some("message_start") => {
            CliEvent::MessageStart { usage: Usage::of(e.get("message").and_then(|m| m.get("usage"))) }
        }
        Some("message_delta") => match e.get("delta").and_then(|d| d.get("stop_reason")).and_then(Value::as_str) {
            Some(reason) => CliEvent::MessageEnd { stop_reason: reason.to_owned(), usage: Usage::of(e.get("usage")) },
            None => CliEvent::Other,
        },
        _ => CliEvent::Other,
    }
}

/// A finished tool_use block of the bridge's own MCP server.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolUse {
    /// The CLI's `toolu_...` id.
    pub id: String,
    /// The app's tool name, without the `mcp__app__` prefix.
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
        for line in PROBE.lines() {
            match parse_line(line) {
                CliEvent::Text(t) => text.push_str(&t),
                CliEvent::ToolStart { index, id, name } => turn.start(index, id, name),
                CliEvent::ToolInput { index, partial } => turn.input(index, &partial),
                CliEvent::BlockStop { index } => turn.stop(index),
                CliEvent::MessageEnd { stop_reason, usage } => {
                    total.add(&usage);
                    turns.push((stop_reason, turn.take()))
                }
                CliEvent::Result { is_error, text } => result = Some((is_error, text)),
                CliEvent::MessageStart { .. } | CliEvent::Other => {}
            }
        }
        assert_eq!(turns.len(), 2);
        // The two API calls of the probe: their message_delta usage, added up.
        assert_eq!(total, Usage { input: 4, cache_creation: 1848, cache_read: 1621, output: 151 });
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
}
