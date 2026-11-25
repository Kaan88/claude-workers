//! The Anthropic Messages side (`POST /v1/messages`): reading a request into the same
//! [`ChatRequest`] the OpenAI side makes, so that runs, parking and follow-ups work the same way,
//! and writing answers in the Messages API's form (whole, or as its server-sent events).
//!
//! A follow-up is a request whose last user message holds `tool_result` blocks naming the
//! `tool_use` ids the bridge handed out. Every error here is a fixed sentence of the bridge's.

use bytes::Bytes;
use serde_json::{json, Value};

use crate::config::Limits;
use crate::image::Image;
use crate::openai::{self, CallIn, ChatRequest, Choice, Content, Message, OutCall, Refusal, ToolDef};
use crate::run::Finish;
use crate::stream::Usage;

/// The text of a `system` field or of a `tool_result`'s content: a string or text blocks.
fn text_of(content: Option<&Value>) -> Result<String, Refusal> {
    match content {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Array(blocks)) => {
            let mut out = String::new();
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(block.get("text").and_then(Value::as_str).ok_or(Refusal::NotChat)?);
                    }
                    Some(kind) => return Err(openai::attachment_refusal(kind).unwrap_or(Refusal::NotChat)),
                    None => return Err(Refusal::NotChat),
                }
            }
            Ok(out)
        }
        Some(_) => Err(Refusal::NotChat),
    }
}

/// An image block: only a base64 source. A URL source would have the bridge fetch it; a file
/// source names a file the bridge does not have.
fn image_of(block: &Value, limits: &Limits) -> Result<Image, Refusal> {
    let source = block.get("source").ok_or(Refusal::BadImage)?;
    match source.get("type").and_then(Value::as_str) {
        Some("base64") => {
            let field = |k: &str| source.get(k).and_then(Value::as_str).ok_or(Refusal::BadImage);
            Image::from_base64(field("media_type")?, field("data")?, limits)
        }
        Some("url") => Err(Refusal::RemoteImage),
        Some("file") => Err(Refusal::File),
        _ => Err(Refusal::BadImage),
    }
}

/// One message of the request, as one or more of the bridge's messages.
fn read_message(m: &Value, out: &mut Vec<Message>, limits: &Limits, images: &mut usize) -> Result<(), Refusal> {
    let role = m.get("role").and_then(Value::as_str).ok_or(Refusal::NotChat)?;
    let content = m.get("content");
    let blocks: Vec<Value> = match content {
        Some(Value::String(s)) => vec![json!({"type": "text", "text": s})],
        Some(Value::Array(list)) => list.clone(),
        _ => return Err(Refusal::NotChat),
    };
    let mut text = String::new();
    match role {
        "user" => {
            let mut results = Vec::new();
            let mut content = Content::default();
            for block in &blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        content.push_text(block.get("text").and_then(Value::as_str).ok_or(Refusal::NotChat)?)
                    }
                    Some("image") => {
                        openai::count_image(images, limits)?;
                        content.push_image(image_of(block, limits)?);
                    }
                    Some("tool_result") => results.push(Message::Tool {
                        call_id: block.get("tool_use_id").and_then(Value::as_str).ok_or(Refusal::NotChat)?.to_string(),
                        text: text_of(block.get("content"))?,
                        is_error: block.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                    }),
                    Some(kind) => return Err(openai::attachment_refusal(kind).unwrap_or(Refusal::NotChat)),
                    None => return Err(Refusal::NotChat),
                }
            }
            let had_results = !results.is_empty();
            out.extend(results);
            // Text beside tool results follows them, as a user turn of its own.
            if !had_results || !content.is_blank() {
                out.push(Message::User(content));
            }
        }
        "assistant" => {
            let mut calls = Vec::new();
            for block in &blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => text.push_str(block.get("text").and_then(Value::as_str).ok_or(Refusal::NotChat)?),
                    Some("tool_use") => {
                        let id = block.get("id").and_then(Value::as_str).ok_or(Refusal::NotChat)?;
                        let name = block.get("name").and_then(Value::as_str).ok_or(Refusal::NotChat)?;
                        let arguments = match block.get("input") {
                            None | Some(Value::Null) => "{}".to_string(),
                            Some(input) => input.to_string(),
                        };
                        calls.push(CallIn { id: id.to_string(), name: name.to_string(), arguments });
                    }
                    // The model's thinking of an earlier turn: the CLI cannot take it back.
                    Some("thinking" | "redacted_thinking") => {}
                    _ => return Err(Refusal::NotChat),
                }
            }
            out.push(Message::Assistant { text, calls });
        }
        _ => return Err(Refusal::NotChat),
    }
    Ok(())
}

fn tools_of(body: &Value, limits: &Limits) -> Result<Vec<ToolDef>, Refusal> {
    let list = match body.get("tools") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(list)) => list,
        Some(_) => return Err(Refusal::NotChat),
    };
    if list.len() > limits.max_tools {
        return Err(Refusal::TooManyTools);
    }
    let mut tools: Vec<ToolDef> = Vec::with_capacity(list.len());
    for tool in list {
        // Server tools (web search and the like) have a type; only the app's own tools are run.
        match tool.get("type").and_then(Value::as_str) {
            None | Some("custom") => {}
            Some(_) => return Err(Refusal::NotChat),
        }
        let def =
            openai::tool_def(&tools, tool.get("name"), tool.get("description"), tool.get("input_schema"), limits)?;
        tools.push(def);
    }
    Ok(tools)
}

/// Reads and checks a Messages request. `models` is the allow-list. Sampling settings, `thinking`
/// and `metadata` are accepted and not used: the CLI decides those.
pub fn parse_request(body: &[u8], limits: &Limits, models: &[String]) -> Result<ChatRequest, Refusal> {
    let body: Value = serde_json::from_slice(body).map_err(|_| Refusal::BadJson)?;
    if !body.is_object() {
        return Err(Refusal::NotChat);
    }
    let model = match body.get("model") {
        None | Some(Value::Null) => "default",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return Err(Refusal::NotChat),
    };
    if !models.iter().any(|m| m == model) {
        return Err(Refusal::UnknownModel);
    }
    let stream = match body.get("stream") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(Refusal::NotChat),
    };
    let effort = match body.get("output_config").and_then(|c| c.get("effort")) {
        None | Some(Value::Null) => None,
        Some(Value::String(word)) => Some(openai::effort_of(word)?),
        Some(_) => return Err(Refusal::BadEffort),
    };
    let list = body.get("messages").and_then(Value::as_array).ok_or(Refusal::NotChat)?;
    if list.is_empty() {
        return Err(Refusal::NoUserMessage);
    }
    if list.len() > limits.max_messages {
        return Err(Refusal::TooManyMessages);
    }
    let max_tokens = openai::max_tokens_of(body.get("max_tokens"))?;
    let stop = openai::stop_of(body.get("stop_sequences"))?;
    let choice = body.get("tool_choice").filter(|c| !c.is_null());
    let parallel_calls = choice.and_then(|c| c.get("disable_parallel_tool_use")).and_then(Value::as_bool) != Some(true);
    let choice = match choice.map(|c| (c.get("type").and_then(Value::as_str), c.get("name").and_then(Value::as_str))) {
        None | Some((Some("auto"), _)) => Some(Choice::Auto),
        Some((Some("none"), _)) => None,
        Some((Some("any"), _)) => Some(Choice::Required),
        Some((Some("tool"), Some(name))) => Some(Choice::Named(name.to_string())),
        Some(_) => return Err(Refusal::BadToolChoice),
    };
    let mut messages = Vec::with_capacity(list.len() + 1);
    let system = text_of(body.get("system"))?;
    if !system.is_empty() {
        messages.push(Message::System(system));
    }
    let mut images = 0;
    for m in list {
        read_message(m, &mut messages, limits, &mut images)?;
        if messages.len() > limits.max_messages * 2 {
            return Err(Refusal::TooManyMessages);
        }
    }
    openai::check_conversation(&messages, limits)?;
    let (tools, choice) = match choice {
        None => (Vec::new(), Choice::Auto),
        Some(choice) => openai::apply_choice(tools_of(&body, limits)?, choice)?,
    };
    Ok(ChatRequest {
        stream,
        tools,
        effort,
        max_tokens,
        stop,
        choice,
        parallel_calls,
        ..ChatRequest::new(model, messages)
    })
}

/// The Messages API's stop reason and stop sequence for how an answer without calls ended.
fn stop_of(finish: &Finish) -> (&'static str, Value) {
    match finish {
        Finish::Stop => ("end_turn", Value::Null),
        Finish::Length => ("max_tokens", Value::Null),
        Finish::StopSequence(s) => ("stop_sequence", json!(s)),
    }
}

// ---- answers --------------------------------------------------------------------------------

fn usage_json(u: &Usage) -> Value {
    json!({
        "input_tokens": u.input,
        "cache_creation_input_tokens": u.cache_creation,
        "cache_read_input_tokens": u.cache_read,
        "output_tokens": u.output,
    })
}

/// A call's arguments as the object they are (the bridge always holds an object's text).
fn input_of(call: &OutCall) -> Value {
    serde_json::from_str::<Value>(&call.arguments).ok().filter(Value::is_object).unwrap_or_else(|| json!({}))
}

/// A whole answer.
pub fn message(id: &str, model: &str, text: &str, calls: &[OutCall], usage: &Usage, finish: &Finish) -> Value {
    let mut content = Vec::new();
    if !text.is_empty() || calls.is_empty() {
        content.push(json!({"type": "text", "text": text}));
    }
    for call in calls {
        content.push(json!({"type": "tool_use", "id": call.id, "name": call.name, "input": input_of(call)}));
    }
    let (reason, sequence) = stop_of(finish);
    json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": if calls.is_empty() { reason } else { "tool_use" },
        "stop_sequence": if calls.is_empty() { sequence } else { Value::Null },
        "usage": usage_json(usage),
    })
}

/// An error answer of the Messages API's form.
pub fn error_body(message: &str, kind: &str) -> Bytes {
    Bytes::from(json!({"type": "error", "error": {"type": kind, "message": message}}).to_string())
}

fn event(name: &str, data: Value) -> Bytes {
    Bytes::from(format!("event: {name}\ndata: {data}\n\n"))
}

pub fn error_event(message: &str) -> Bytes {
    event("error", json!({"type": "error", "error": {"type": "api_error", "message": message}}))
}

pub fn ping() -> Bytes {
    event("ping", json!({"type": "ping"}))
}

/// Writes the events of one streamed answer: `message_start`, content blocks (text, then the
/// tool calls), `message_delta` with the stop reason and usage, `message_stop`.
pub struct Events {
    pub id: String,
    pub model: String,
    index: usize,
    text_open: bool,
}

impl Events {
    pub fn new(id: String, model: String) -> Self {
        Events { id, model, index: 0, text_open: false }
    }

    pub fn start(&self) -> Bytes {
        event(
            "message_start",
            json!({"type": "message_start", "message": {
                "id": self.id, "type": "message", "role": "assistant", "model": self.model, "content": [],
                "stop_reason": null, "stop_sequence": null, "usage": usage_json(&Usage::default())}}),
        )
    }

    pub fn text(&mut self, text: &str) -> Vec<Bytes> {
        let mut out = Vec::new();
        if !self.text_open {
            self.text_open = true;
            out.push(event(
                "content_block_start",
                json!({"type": "content_block_start", "index": self.index,
                    "content_block": {"type": "text", "text": ""}}),
            ));
        }
        out.push(event(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": self.index,
                "delta": {"type": "text_delta", "text": text}}),
        ));
        out
    }

    fn close_text(&mut self, out: &mut Vec<Bytes>) {
        if self.text_open {
            self.text_open = false;
            out.push(event("content_block_stop", json!({"type": "content_block_stop", "index": self.index})));
            self.index += 1;
        }
    }

    fn end(&mut self, out: &mut Vec<Bytes>, reason: &str, sequence: Value, usage: &Usage) {
        out.push(event(
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": reason, "stop_sequence": sequence},
                "usage": usage_json(usage)}),
        ));
        out.push(event("message_stop", json!({"type": "message_stop"})));
    }

    pub fn tool_calls(&mut self, calls: &[OutCall], usage: &Usage) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.close_text(&mut out);
        for call in calls {
            let index = self.index;
            out.push(event(
                "content_block_start",
                json!({"type": "content_block_start", "index": index,
                    "content_block": {"type": "tool_use", "id": call.id, "name": call.name, "input": {}}}),
            ));
            out.push(event(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": index,
                    "delta": {"type": "input_json_delta", "partial_json": input_of(call).to_string()}}),
            ));
            out.push(event("content_block_stop", json!({"type": "content_block_stop", "index": index})));
            self.index += 1;
        }
        self.end(&mut out, "tool_use", Value::Null, usage);
        out
    }

    pub fn done(&mut self, usage: &Usage, finish: &Finish) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.close_text(&mut out);
        let (reason, sequence) = stop_of(finish);
        self.end(&mut out, reason, sequence, usage);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openai::ToolOut;

    fn models() -> Vec<String> {
        crate::config::BUILTIN_MODELS.iter().map(|m| m.to_string()).collect()
    }

    fn parse(v: Value) -> Result<ChatRequest, Refusal> {
        parse_request(v.to_string().as_bytes(), &Limits::default(), &models())
    }

    #[test]
    fn reads_what_the_app_sends() {
        let req = parse(json!({
            "model": "haiku", "max_tokens": 32000, "stream": true,
            "system": "Be brief.",
            "output_config": {"effort": "high"},
            "messages": [
                {"role": "user", "content": "Any mail from Maria?"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "hmm", "signature": "s"},
                    {"type": "text", "text": "Looking."},
                    {"type": "tool_use", "id": "call_1", "name": "search_mail", "input": {"query": "maria"}},
                    {"type": "tool_use", "id": "call_2", "name": "list_folders", "input": {}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": "one hit", "is_error": false},
                    {"type": "tool_result", "tool_use_id": "call_2", "content": [{"type": "text", "text": "no"}],
                     "is_error": true}]}
            ],
            "tools": [{"name": "search_mail", "description": "Searches.", "input_schema": {"type": "object"}},
                      {"name": "list_folders", "input_schema": {"type": "object"}}]
        }))
        .unwrap();
        assert!(req.stream);
        assert_eq!(req.effort.as_deref(), Some("high"));
        assert_eq!(req.messages[0], Message::System("Be brief.".into()));
        assert_eq!(req.tools.len(), 2);
        assert_eq!(
            req.trailing_results(),
            vec![
                ToolOut { id: "call_1".into(), text: "one hit".into(), is_error: false },
                ToolOut { id: "call_2".into(), text: "no".into(), is_error: true },
            ]
        );
        match &req.messages[2] {
            Message::Assistant { text, calls } => {
                assert_eq!(text, "Looking.");
                assert_eq!(calls[0].arguments, r#"{"query":"maria"}"#);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn refuses_what_it_must() {
        let user = json!([{"role": "user", "content": "hi"}]);
        assert_eq!(parse(json!({"model": "claude-x", "messages": user})).unwrap_err(), Refusal::UnknownModel);
        let image = json!([{"role": "user", "content": [{"type": "image", "source": {"type": "base64"}}]}]);
        assert_eq!(parse(json!({"messages": image})).unwrap_err(), Refusal::BadImage);
        let block = |b: Value| json!({"messages": [{"role": "user", "content": [b]}]});
        let remote = block(json!({"type": "image", "source": {"type": "url", "url": "http://10.0.0.1/x.png"}}));
        assert_eq!(parse(remote).unwrap_err(), Refusal::RemoteImage);
        let pdf = block(json!({"type": "document", "source": {"type": "base64", "media_type": "application/pdf"}}));
        assert_eq!(parse(pdf).unwrap_err(), Refusal::File);
        let in_result = json!({"messages": [{"role": "user", "content": [{"type": "tool_result", "tool_use_id": "x",
            "content": [{"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}]}]}]});
        assert_eq!(parse(in_result).unwrap_err(), Refusal::ImageNotHere);
        let named = json!({"messages": user, "tools": [{"name": "t"}], "tool_choice": {"type": "tool", "name": "u"}});
        assert_eq!(parse(named).unwrap_err(), Refusal::BadToolChoice);
        assert_eq!(parse(json!({"messages": user, "max_tokens": -1})).unwrap_err(), Refusal::BadMaxTokens);
        let server_tool = json!([{"type": "web_search_20250305", "name": "web_search"}]);
        assert_eq!(parse(json!({"messages": user, "tools": server_tool})).unwrap_err(), Refusal::NotChat);
        assert_eq!(
            parse(json!({"messages": user, "output_config": {"effort": "huge"}})).unwrap_err(),
            Refusal::BadEffort
        );
        let ends_with_assistant = json!([{"role": "user", "content": "hi"}, {"role": "assistant", "content": "yo"}]);
        assert_eq!(parse(json!({"messages": ends_with_assistant})).unwrap_err(), Refusal::BadEnding);
        let none = json!({"messages": user, "tools": [{"name": "t"}], "tool_choice": {"type": "none"}});
        assert!(parse(none).unwrap().tools.is_empty());
    }

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

    #[test]
    fn reads_images_limits_stops_and_choices() {
        let req = parse(json!({"model": "haiku", "max_tokens": 64, "stop_sequences": ["###"],
            "tools": [{"name": "t"}, {"name": "u"}],
            "tool_choice": {"type": "tool", "name": "t", "disable_parallel_tool_use": true},
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "What is this?"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG},
                 "cache_control": {"type": "ephemeral"}}]}]}))
        .unwrap();
        assert_eq!(req.images(), 1);
        assert_eq!(req.max_tokens, Some(64));
        assert_eq!(req.stop, ["###"]);
        assert_eq!(req.choice, Choice::Named("t".into()));
        assert_eq!(req.tools.len(), 1);
        assert!(!req.parallel_calls);
        let any = parse(json!({"messages": [{"role": "user", "content": "hi"}], "tools": [{"name": "t"}],
            "tool_choice": {"type": "any"}}))
        .unwrap();
        assert_eq!(any.choice, Choice::Required);
        assert!(any.parallel_calls);
    }

    #[test]
    fn writes_whole_and_streamed_answers() {
        let calls = vec![OutCall { id: "call_1".into(), name: "t".into(), arguments: r#"{"a":1}"#.into() }];
        let usage = Usage { input: 1, output: 2, ..Default::default() };
        let whole = message("msg_1", "haiku", "Hi", &calls, &usage, &Finish::Stop);
        assert_eq!(whole["stop_reason"], "tool_use");
        assert_eq!(whole["content"][1]["input"], json!({"a": 1}));
        assert_eq!(whole["usage"]["output_tokens"], 2);

        let mut events = Events::new("msg_1".into(), "haiku".into());
        let mut all: Vec<Bytes> = vec![events.start()];
        all.extend(events.text("Hel"));
        all.extend(events.text("lo"));
        all.extend(events.tool_calls(&calls, &usage));
        let text: String = all.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
        let kinds: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("event: ")).collect();
        assert_eq!(
            kinds,
            [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        assert!(text.contains(r#""index":1"#) && text.contains(r#""stop_reason":"tool_use""#));
    }
}
