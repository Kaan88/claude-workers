//! The Anthropic Messages side (`POST /v1/messages`): reading a request into the same
//! [`ChatRequest`] the OpenAI side makes, so that runs, parking and follow-ups work the same way,
//! and writing answers in the Messages API's form (whole, or as its server-sent events).
//!
//! A follow-up is a request whose last user message holds `tool_result` blocks naming the
//! `tool_use` ids the gateway handed out. Every error here is a fixed sentence of the gateway's.

use bytes::Bytes;
use serde_json::{json, Value};

use crate::config::Limits;
use crate::image::Image;
use crate::openai::{self, CallIn, ChatRequest, Choice, Content, Message, OutCall, Refusal, ToolDef};
use crate::run::{AnswerBlock, Finish};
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

/// An image block: only a base64 source. A URL source would have the gateway fetch it; a file
/// source names a file the gateway does not have.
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

/// A `tool_result`'s content: a string, or text and image blocks. A `tool_reference` block (the
/// result of Claude Code's tool search: the name of a tool that is offered from now on) has no
/// text of its own; the tool it names comes with the request's `tools`.
fn result_of(content: Option<&Value>, limits: &Limits, images: &mut usize) -> Result<(String, Vec<Image>), Refusal> {
    let Some(Value::Array(blocks)) = content else { return Ok((text_of(content)?, Vec::new())) };
    let mut text = String::new();
    let mut found = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(block.get("text").and_then(Value::as_str).ok_or(Refusal::NotChat)?);
            }
            Some("image") => {
                openai::count_image(images, limits)?;
                found.push(image_of(block, limits)?);
            }
            Some("tool_reference") => {}
            Some(kind) => return Err(openai::attachment_refusal(kind).unwrap_or(Refusal::NotChat)),
            None => return Err(Refusal::NotChat),
        }
    }
    Ok((text, found))
}

/// One message of the request, as one or more of the gateway's messages.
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
        // A system message between the turns (Claude Code sends them): part of the system prompt.
        "system" => out.push(Message::System(text_of(content)?)),
        "user" => {
            let mut results = Vec::new();
            let mut content = Content::default();
            for block in &blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => content
                        .push_user_text(block.get("text").and_then(Value::as_str).ok_or(Refusal::NotChat)?, false),
                    Some("image") => {
                        openai::count_image(images, limits)?;
                        content.push_image(image_of(block, limits)?);
                    }
                    Some("tool_result") => {
                        let (text, found) = result_of(block.get("content"), limits, images)?;
                        results.push(Message::Tool {
                            call_id: block
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .ok_or(Refusal::NotChat)?
                                .to_string(),
                            text,
                            is_error: block.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                            images: found,
                        })
                    }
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
        return Err(Refusal::TooManyTools(openai::Over { got: list.len(), max: limits.max_tools }));
    }
    let mut tools: Vec<ToolDef> = Vec::with_capacity(list.len());
    for tool in list {
        // Server tools (web search and the like) have a type; only the client's own tools are run.
        match tool.get("type").and_then(Value::as_str) {
            None | Some("custom") => {}
            Some(_) => return Err(Refusal::ToolType),
        }
        let def =
            openai::tool_def(&tools, tool.get("name"), tool.get("description"), tool.get("input_schema"), limits)?;
        tools.push(def);
    }
    Ok(tools)
}

/// Whether the answer may hold `thinking` blocks: only for a client that asked for thinking and did
/// not have its text left out. Others often take the first block of an answer for its text.
fn shows_thinking(value: Option<&Value>) -> bool {
    matches!(openai::thinking_of(value), Some(openai::Thinking::On(_)))
        && value.is_some_and(|thinking| thinking["display"] != "omitted")
}

/// Reads and checks a Messages request. `models` is the allow-list. Sampling settings and
/// `metadata` are accepted and not used: the CLI decides those. `thinking` is read for
/// `--thinking request` and never refused, whatever it holds.
pub fn parse_request(body: &[u8], limits: &Limits, models: &[String]) -> Result<ChatRequest, Refusal> {
    let body = openai::json_body(body, limits)?;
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
    // The MCP connector would have the service reach remote servers; the gateway reaches nothing.
    if body.get("mcp_servers").and_then(Value::as_array).is_some_and(|list| !list.is_empty()) {
        return Err(Refusal::ToolType);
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
    // Structured outputs: `output_config.format` (`output_format` while it was a beta) with a
    // JSON schema. Asked of the model in words, as OpenAI's `response_format` is.
    let asked = body.get("output_config").and_then(|c| c.get("format")).filter(|f| !f.is_null());
    let format = match asked.or_else(|| body.get("output_format").filter(|f| !f.is_null())) {
        None => None,
        Some(asked) if asked.get("type").and_then(Value::as_str) == Some("json_schema") => {
            let schema = asked.get("schema").filter(|s| s.is_object()).ok_or(Refusal::BadOutputFormat)?;
            openai::format_of(Some(&json!({"type": "json_schema", "json_schema": {"schema": schema}})), limits)?
        }
        Some(_) => return Err(Refusal::BadOutputFormat),
    };
    let list = body.get("messages").and_then(Value::as_array).ok_or(Refusal::NotChat)?;
    if list.is_empty() {
        return Err(Refusal::NoUserMessage);
    }
    if list.len() > limits.max_messages {
        return Err(Refusal::TooManyMessages(openai::Over { got: list.len(), max: limits.max_messages }));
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
        // A message with tool results becomes one message per result; twice the limit is the
        // most the request may come to that way.
        let most = limits.max_messages.saturating_mul(2);
        if messages.len() > most {
            return Err(Refusal::TooManyMessages(openai::Over { got: messages.len(), max: most }));
        }
    }
    openai::check_conversation(&messages, limits)?;
    let (tools, others, choice) = match choice {
        None => (Vec::new(), Vec::new(), Choice::Auto),
        Some(choice) => openai::apply_choice(tools_of(&body, limits)?, choice)?,
    };
    Ok(ChatRequest {
        stream,
        tools,
        others,
        effort,
        thinking: openai::thinking_of(body.get("thinking")),
        show_thinking: shows_thinking(body.get("thinking")),
        max_tokens,
        stop,
        format,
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
        Finish::Refusal => ("refusal", Value::Null),
    }
}

const HUMAN: &str = "\n\nHuman:";
const ASSISTANT: &str = "\n\nAssistant:";
const BAD_COMPLETION_PROMPT: Refusal = Refusal::InvalidTextCompletion(
    "prompt",
    "prompt must alternate Human and Assistant turns and end with an Assistant marker or prefix",
);

fn completion_turns(prompt: &str, limits: &Limits) -> Result<(Vec<Message>, Option<String>), Refusal> {
    let (preamble, turns) = prompt.split_once(HUMAN).ok_or(BAD_COMPLETION_PROMPT)?;
    let (prompt, prefix) = turns.rsplit_once(ASSISTANT).ok_or(BAD_COMPLETION_PROMPT)?;
    if prefix.contains(HUMAN) {
        return Err(BAD_COMPLETION_PROMPT);
    }
    let prefix = prefix.strip_prefix(' ').unwrap_or(prefix);
    let prefill = (!prefix.trim().is_empty()).then(|| prefix.to_owned());
    let mut messages = Vec::new();
    if !preamble.trim().is_empty() {
        messages.push(Message::System(preamble.to_owned()));
    }
    let mut push_turn = |human, text: &str| {
        if text.trim().is_empty() {
            return Err(BAD_COMPLETION_PROMPT);
        }
        let got = messages.len() + 1 + usize::from(prefill.is_some());
        if got > limits.max_messages {
            return Err(Refusal::TooManyMessages(openai::Over { got, max: limits.max_messages }));
        }
        let text = text.strip_prefix(' ').unwrap_or(text);
        messages.push(if human {
            Message::User(text.into())
        } else {
            Message::Assistant { text: text.to_owned(), calls: Vec::new() }
        });
        Ok(())
    };
    let mut human = true;
    let mut from = 0;
    for (at, _) in prompt.match_indices('\n') {
        let turn = &prompt[at..];
        let (next_human, marker) = if turn.starts_with(HUMAN) {
            (true, HUMAN)
        } else if turn.starts_with(ASSISTANT) {
            (false, ASSISTANT)
        } else {
            continue;
        };
        if next_human == human {
            return Err(BAD_COMPLETION_PROMPT);
        }
        push_turn(human, &prompt[from..at])?;
        from = at + marker.len();
        human = next_human;
    }
    if !human {
        return Err(BAD_COMPLETION_PROMPT);
    }
    push_turn(human, &prompt[from..])?;
    Ok((messages, prefill))
}

pub fn parse_completion(body: &[u8], limits: &Limits, models: &[String]) -> Result<ChatRequest, Refusal> {
    let body = openai::json_body(body, limits)?;
    let model = body["model"].as_str().ok_or(Refusal::InvalidTextCompletion("model", "model must be a string"))?;
    if !models.iter().any(|m| m == model) {
        return Err(Refusal::UnknownModel);
    }
    let max_tokens = openai::max_tokens_of(body.get("max_tokens_to_sample")).ok().flatten().ok_or(
        Refusal::InvalidTextCompletion("max_tokens_to_sample", "max_tokens_to_sample must be a positive integer"),
    )?;
    let stream = match &body["stream"] {
        Value::Null => false,
        Value::Bool(stream) => *stream,
        _ => return Err(Refusal::InvalidTextCompletion("stream", "stream must be a boolean")),
    };
    let mut stop = openai::stop_of(body.get("stop_sequences")).map_err(|_| {
        Refusal::InvalidTextCompletion("stop_sequences", "stop_sequences must contain valid stop strings")
    })?;
    if !stop.iter().any(|s| s == HUMAN) {
        stop.push(HUMAN.to_owned());
    }
    let (messages, assistant_prefill) =
        completion_turns(body["prompt"].as_str().ok_or(BAD_COMPLETION_PROMPT)?, limits)?;
    openai::check_conversation(&messages, limits)?;
    Ok(ChatRequest {
        stream,
        stop,
        assistant_prefill,
        max_tokens: Some(max_tokens),
        ..ChatRequest::new(model, messages)
    })
}

// ---- answers --------------------------------------------------------------------------------

/// The four counts, as a stream's `message_delta` carries them, and, when the model thought,
/// the tokens of its thinking (`output_tokens_details.thinking_tokens`, which the service gives
/// at a turn's end; Claude Code reads it).
fn usage_json(u: &Usage) -> Value {
    let mut usage = json!({
        "input_tokens": u.input,
        "cache_creation_input_tokens": u.cache_creation,
        "cache_read_input_tokens": u.cache_read,
        "output_tokens": u.output,
    });
    if u.rounds > 1 {
        usage["rounds"] = json!(u.rounds);
    }
    if u.thinking > 0 {
        usage["output_tokens_details"] = json!({"thinking_tokens": u.thinking});
    }
    usage
}

/// The usage of a whole answer and of `message_start`: the counts, and what the service said
/// beside them when the CLI passed it on: how long the cache writes are kept (`cache_creation`;
/// the CLI's own choice, an hour, whatever `cache_control` the client sent) and the service tier.
fn full_usage_json(u: &Usage) -> Value {
    let mut usage = usage_json(u);
    if u.cache_split_known() {
        usage["cache_creation"] =
            json!({"ephemeral_5m_input_tokens": u.cache_5m, "ephemeral_1h_input_tokens": u.cache_1h});
    }
    if let Some(tier) = u.tier.anthropic() {
        usage["service_tier"] = json!(tier);
    }
    usage
}

/// A call's arguments as the object they are (the gateway always holds an object's text).
fn input_of(call: &OutCall) -> Value {
    serde_json::from_str::<Value>(&call.arguments).ok().filter(Value::is_object).unwrap_or_else(|| json!({}))
}

/// A whole answer with ordered thinking and text blocks. The API's `thinking` block always has a
/// `signature`, which strict clients look for; the gateway's is empty, since the real one is of
/// use only to the service.
pub fn message_blocks(
    id: &str,
    model: &str,
    blocks: &[AnswerBlock],
    calls: &[OutCall],
    usage: &Usage,
    finish: &Finish,
) -> Value {
    let mut content = Vec::new();
    for block in blocks {
        match block {
            AnswerBlock::Thinking(thinking) if !thinking.is_empty() => {
                content.push(json!({"type": "thinking", "thinking": thinking, "signature": ""}));
            }
            AnswerBlock::Text(text) if !text.is_empty() => {
                content.push(json!({"type": "text", "text": text}));
            }
            _ => {}
        }
    }
    if content.is_empty() && calls.is_empty() {
        content.push(json!({"type": "text", "text": ""}));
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
        "stop_details": null,
        "container": null,
        "usage": full_usage_json(usage),
    })
}

/// A whole answer without thinking.
pub fn message(id: &str, model: &str, text: &str, calls: &[OutCall], usage: &Usage, finish: &Finish) -> Value {
    message_blocks(id, model, &[AnswerBlock::Text(text.to_owned())], calls, usage, finish)
}

/// An error answer of the Messages API's form, with the request's id as in the `request-id`
/// header.
pub fn error_body(message: &str, kind: &str, request_id: &str, code: &str) -> Bytes {
    Bytes::from(error_envelope(error_detail(message, kind, code), request_id).to_string())
}

pub(crate) fn error_envelope(detail: Value, request_id: &str) -> Value {
    json!({"type": "error", "error": detail, "request_id": request_id})
}

pub(crate) fn error_detail(message: &str, kind: &str, code: &str) -> Value {
    let mut detail = json!({"type": kind, "message": message});
    // A busy session needs a retry, even though its API type is also used for
    // exhausted accounts. Allow clients to distinguish all session refusals.
    if matches!(
        code,
        "session_busy"
            | "tool_results_mismatch"
            | "tool_results_scope_mismatch"
            | "tool_response_unavailable"
            | "invalid_session"
    ) {
        detail["code"] = json!(code);
    }
    detail
}

/// What one image counts in [`estimate_tokens`]: the API's figure for an image at the largest
/// size it takes without scaling (about 1.15 megapixels), so the estimate errs high.
pub const IMAGE_TOKENS: u64 = 1600;

/// A rough count of the input tokens of a request, for `count_tokens`: about four characters a
/// token, a few tokens a message and a tool, and [`IMAGE_TOKENS`] an image. The CLI has no way
/// to count without a model call, and it adds its own system prompt to every run, which this
/// leaves out; the usage of an answer is the real count.
pub fn estimate_tokens(req: &ChatRequest) -> u64 {
    let mut chars = 0usize;
    let mut items = 0usize;
    let mut images = 0usize;
    for m in &req.messages {
        items += 1;
        match m {
            Message::System(t) => chars += t.chars().count(),
            Message::User(c) => {
                chars += c.text().chars().count();
                images += c.images();
            }
            Message::Assistant { text, calls } => {
                chars += text.chars().count();
                chars += calls.iter().map(|c| c.name.len() + c.arguments.chars().count()).sum::<usize>();
            }
            Message::Tool { text, images: found, .. } => {
                chars += text.chars().count();
                images += found.len();
            }
        }
    }
    for t in &req.tools {
        items += 1;
        chars += t.name.len() + t.description.chars().count() + t.parameters.to_string().chars().count();
    }
    let tokens = chars.div_ceil(4) + 4 * items + 1;
    (tokens as u64).saturating_add(IMAGE_TOKENS.saturating_mul(images as u64))
}

fn event(name: &str, data: Value) -> Bytes {
    Bytes::from(format!("event: {name}\ndata: {data}\n\n"))
}

pub fn error_event(error: &crate::run::RunError, kind: &str) -> Bytes {
    let mut detail = json!({"type": kind, "message": error.message});
    error.annotate(&mut detail, true);
    event("error", json!({"type": "error", "error": detail}))
}

pub fn ping() -> Bytes {
    event("ping", json!({"type": "ping"}))
}

pub struct Completion {
    pub id: String,
    pub model: String,
}

impl Completion {
    pub fn body(&self, text: &str, finish: Option<&Finish>) -> Value {
        let reason = finish.map(|finish| if *finish == Finish::Length { "max_tokens" } else { "stop_sequence" });
        json!({"type": "completion", "id": self.id, "completion": text, "stop_reason": reason, "model": self.model})
    }

    pub fn event(&self, text: &str, finish: Option<&Finish>) -> Bytes {
        event("completion", self.body(text, finish))
    }
}

/// Writes the events of one streamed answer: `message_start`, content blocks (thinking, text, then
/// the tool calls), `message_delta` with the stop reason and usage, `message_stop`.
pub struct Events {
    pub id: String,
    pub model: String,
    /// The request asked for thinking (see [`shows_thinking`]).
    pub show_thinking: bool,
    index: usize,
    thinking_open: bool,
    text_open: bool,
}

impl Events {
    pub fn new(id: String, model: String, show_thinking: bool) -> Self {
        Events { id, model, show_thinking, index: 0, thinking_open: false, text_open: false }
    }

    /// `message_start`, with the input usage the CLI's own turn began with.
    pub fn start(&self, usage: &Usage) -> Bytes {
        event(
            "message_start",
            json!({"type": "message_start", "message": {
                "id": self.id, "type": "message", "role": "assistant", "model": self.model, "content": [],
                "stop_reason": null, "stop_sequence": null, "stop_details": null, "container": null,
                "usage": full_usage_json(usage)}}),
        )
    }

    pub fn thinking(&mut self, thinking: &str) -> Vec<Bytes> {
        if thinking.is_empty() || !self.show_thinking {
            return Vec::new();
        }
        let mut out = Vec::new();
        self.close_text(&mut out);
        if !self.thinking_open {
            self.thinking_open = true;
            out.push(event(
                "content_block_start",
                json!({"type": "content_block_start", "index": self.index,
                    "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            ));
        }
        out.push(event(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": self.index,
                "delta": {"type": "thinking_delta", "thinking": thinking}}),
        ));
        out
    }

    fn finish_thinking(&mut self, out: &mut Vec<Bytes>) {
        if self.thinking_open {
            self.thinking_open = false;
            out.push(event("content_block_stop", json!({"type": "content_block_stop", "index": self.index})));
            self.index += 1;
        }
    }

    pub fn close_thinking(&mut self) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.finish_thinking(&mut out);
        out
    }

    pub fn text(&mut self, text: &str) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.finish_thinking(&mut out);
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
            json!({"type": "message_delta", "delta": {"stop_reason": reason, "stop_sequence": sequence,
                "stop_details": null, "container": null}, "usage": usage_json(usage)}),
        ));
        out.push(event("message_stop", json!({"type": "message_stop"})));
    }

    pub fn tool_calls(&mut self, calls: &[OutCall], usage: &Usage) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.finish_thinking(&mut out);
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
        self.finish_thinking(&mut out);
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
                ToolOut { id: "call_1".into(), text: "one hit".into(), is_error: false, images: vec![], notes: None },
                ToolOut { id: "call_2".into(), text: "no".into(), is_error: true, images: vec![], notes: None },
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
        // An image inside a tool result is taken (it goes to the CLI as the tool's image content).
        let in_result = json!({"messages": [
            {"role": "user", "content": "look"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "x", "name": "t", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "x",
                "content": [{"type": "text", "text": "the picture"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}]},
                {"type": "text", "text": "<system-reminder>note</system-reminder>"}]}],
            "tools": [{"name": "t", "input_schema": {"type": "object"}}]});
        let req = parse(in_result).unwrap();
        // The text beside the result is a message of its own as the request is read ...
        assert!(req.trailing_results().is_empty());
        assert!(matches!(req.messages.last(), Some(Message::User(c)) if c.text().contains("system-reminder")));
        // ... and, being a reminder of the client's, goes with the result when a run waits for it.
        let Some(openai::AfterResults::Reminders(results)) = req.after_results() else { panic!("reminders") };
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].images.len(), 1);
        assert_eq!(
            results[0].text,
            format!("the picture{}<system-reminder>note</system-reminder>", openai::SENT_WITH_RESULTS)
        );
        let named = json!({"messages": user, "tools": [{"name": "t"}], "tool_choice": {"type": "tool", "name": "u"}});
        assert_eq!(parse(named).unwrap_err(), Refusal::BadToolChoice);
        assert_eq!(parse(json!({"messages": user, "max_tokens": -1})).unwrap_err(), Refusal::BadMaxTokens);
        let server_tool = json!([{"type": "web_search_20250305", "name": "web_search"}]);
        assert_eq!(parse(json!({"messages": user, "tools": server_tool})).unwrap_err(), Refusal::ToolType);
        assert_eq!(
            parse(json!({"messages": user, "output_config": {"effort": "huge"}})).unwrap_err(),
            Refusal::BadEffort
        );
        let ends_with_assistant = json!([{"role": "user", "content": "hi"}, {"role": "assistant", "content": "yo"}]);
        assert_eq!(parse(json!({"messages": ends_with_assistant})).unwrap_err(), Refusal::BadEnding);
        let none = json!({"messages": user, "tools": [{"name": "t"}], "tool_choice": {"type": "none"}});
        assert!(parse(none).unwrap().tools.is_empty());
        // What Claude Code's tool search answers with: the name of a tool, no text.
        let loaded = parse(json!({"messages": [
            {"role": "user", "content": "load"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "x", "name": "ToolSearch", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "x",
                "content": [{"type": "tool_reference", "tool_name": "WebFetch"}]}]}],
            "tools": [{"name": "ToolSearch"}, {"name": "WebFetch", "defer_loading": true}]}))
        .unwrap();
        assert_eq!(loaded.trailing_results()[0].text, "");
        assert_eq!(loaded.tools.len(), 2);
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
        assert_eq!(whole["usage"]["cache_creation"]["ephemeral_1h_input_tokens"], 0);
        assert!(whole["usage"].get("service_tier").is_none(), "the CLI named none");
        // What the service said beside the counts is passed on, and a split that is not known
        // is not made up.
        let told = Usage { cache_creation: 9, cache_5m: 4, cache_1h: 5, tier: crate::stream::Tier::Standard, ..usage };
        let said = &message("msg_1", "haiku", "Hi", &[], &told, &Finish::Stop)["usage"];
        assert_eq!(said["cache_creation"], json!({"ephemeral_5m_input_tokens": 4, "ephemeral_1h_input_tokens": 5}));
        assert_eq!(said["service_tier"], "standard");
        let untold = Usage { cache_creation: 9, ..usage };
        assert!(message("msg_1", "haiku", "Hi", &[], &untold, &Finish::Stop)["usage"].get("cache_creation").is_none());
        // The thinking's tokens are named when there was thinking, as the service does.
        assert!(whole["usage"].get("output_tokens_details").is_none());
        let thought = Usage { thinking: 7, ..usage };
        let said = message("msg_1", "haiku", "Hi", &[], &thought, &Finish::Stop);
        assert_eq!(said["usage"]["output_tokens_details"], json!({"thinking_tokens": 7}));
        // The fields a message has whether or not they say anything.
        assert_eq!((&said["stop_details"], &said["container"]), (&Value::Null, &Value::Null));
        assert!(said.as_object().unwrap().contains_key("stop_details"));

        let mut events = Events::new("msg_1".into(), "haiku".into(), false);
        let mut all: Vec<Bytes> = vec![events.start(&Usage::default())];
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

    #[test]
    fn takes_system_blocks_and_ignores_what_the_cli_decides() {
        let req = parse(json!({"model": "haiku", "max_tokens": 1024,
            "system": [{"type": "text", "text": "Be brief.", "cache_control": {"type": "ephemeral"}},
                       {"type": "text", "text": "Use metric units."}],
            "thinking": {"type": "enabled", "budget_tokens": 2048}, "metadata": {"user_id": "u1"},
            "temperature": 0.3, "top_k": 5, "top_p": 0.9, "service_tier": "auto",
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}]}]}))
        .unwrap();
        assert_eq!(req.messages[0], Message::System("Be brief.\nUse metric units.".into()));
        let mcp = json!({"messages": [{"role": "user", "content": "hi"}],
            "mcp_servers": [{"type": "url", "url": "https://example.com/mcp", "name": "x"}]});
        assert_eq!(parse(mcp).unwrap_err(), Refusal::ToolType);
        // Structured outputs, under the field's name of today and of the beta.
        let schema = json!({"type": "object", "properties": {"a": {"type": "integer"}}});
        let ask = |field: &str, value: Value| {
            let mut body = json!({"messages": [{"role": "user", "content": "hi"}]});
            body[field] = value;
            parse(body)
        };
        let format = json!({"type": "json_schema", "schema": schema});
        for asked in [ask("output_config", json!({"format": format, "effort": "low"})), ask("output_format", format)] {
            assert_eq!(asked.unwrap().format, Some(openai::Format::JsonSchema(schema.clone())));
        }
        assert_eq!(ask("output_config", json!({"effort": "low"})).unwrap().format, None);
        for bad in [json!({"type": "json_object"}), json!({"type": "json_schema"}), json!("json")] {
            assert_eq!(ask("output_config", json!({"format": bad})).unwrap_err(), Refusal::BadOutputFormat);
        }
    }

    /// Requests in the shapes other harnesses give the Messages API. Written from what is known
    /// of their request code, not recorded from them: none of these was run against the gateway
    /// (Claude Code was; see tests/gateway.rs). Each must be read without a refusal.
    #[test]
    fn takes_the_shapes_other_harnesses_send() {
        let models: Vec<String> = vec!["claude-sonnet-4-5-20250929".into()];
        let take = |name: &str, v: Value| match parse_request(v.to_string().as_bytes(), &Limits::default(), &models) {
            Ok(req) => req,
            Err(refusal) => panic!("{name}: {}", refusal.text()),
        };
        let model = "claude-sonnet-4-5-20250929";
        let cached = json!({"type": "ephemeral"});
        // Cline and Roo Code with their Anthropic provider: thinking, cached system and text
        // blocks, earlier thinking, tools with a choice, a tool result beside the next words.
        let cline = take(
            "Cline",
            json!({"model": model, "max_tokens": 8192, "stream": true,
            "thinking": {"type": "enabled", "budget_tokens": 1024},
            "system": [{"text": "You are Cline.", "type": "text", "cache_control": cached}],
            "tools": [{"name": "read_file", "description": "Reads.", "input_schema": {"type": "object",
                "properties": {"path": {"type": "string"}}, "required": ["path"]}}],
            "tool_choice": {"type": "auto", "disable_parallel_tool_use": true},
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "<task>fix it</task>"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "hm", "signature": "sig"},
                    {"type": "redacted_thinking", "data": "xx"},
                    {"type": "text", "text": "Reading."},
                    {"type": "tool_use", "id": "toolu_01A", "name": "read_file", "input": {"path": "a"}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_01A", "content": [{"type": "text", "text": "x"}]},
                    {"type": "text", "text": "<environment_details>...</environment_details>",
                     "cache_control": cached}]}]}),
        );
        assert!(cline.stream && !cline.parallel_calls && cline.tools.len() == 1);
        // Continue: sampling settings, stop sequences, a plain system string.
        let cont = take(
            "Continue",
            json!({"model": model, "max_tokens": 4096, "stream": true, "system": "Be brief.",
            "temperature": 0.5, "top_p": 0.9, "top_k": 40, "stop_sequences": ["\n\nHuman:", "</edit>"],
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi", "cache_control": cached}]}]}),
        );
        assert_eq!(cont.stop.len(), 2);
        // Goose: a whole answer, tools named `extension__tool`, a failed tool's result.
        let goose = take(
            "Goose",
            json!({"model": model, "max_tokens": 16384,
            "system": [{"type": "text", "text": "You are goose.", "cache_control": cached}],
            "tools": [{"name": "developer__shell", "description": "Runs.", "input_schema": {"type": "object"},
                "cache_control": cached}],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "list"}]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_01B", "name": "developer__shell", "input": {"command": "ls"}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_01B", "content": "no such file", "is_error": true}]}]}),
        );
        assert!(!goose.stream && goose.trailing_results()[0].is_error);
        // Zed: every field it has is written, the ones it does not use as null or empty.
        let zed = take(
            "Zed",
            json!({"model": model, "max_tokens": 8192, "stream": true, "system": "You are Zed.",
            "metadata": null, "stop_sequences": [], "temperature": 1.0, "top_k": null, "top_p": null,
            "thinking": null, "tool_choice": {"type": "auto"},
            "tools": [{"name": "grep", "description": "Searches.", "input_schema": {"type": "object"}}],
            "messages": [{"role": "user", "content": [{"type": "text", "text": "find"}]},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_01C", "name": "grep",
                    "input": {"regex": "x"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_01C", "is_error": false,
                    "content": [{"type": "text", "text": "a.rs"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}]}]}]}),
        );
        assert_eq!(zed.trailing_results()[0].images.len(), 1);
        // Aider through LiteLLM's Anthropic route: text blocks throughout, a large max_tokens.
        take(
            "Aider",
            json!({"model": model, "max_tokens": 64000, "stream": true, "temperature": 0,
            "system": [{"type": "text", "text": "Act as an expert software developer.", "cache_control": cached}],
            "messages": [{"role": "user", "content": [{"type": "text", "text": "change x"}]},
                {"role": "assistant", "content": [{"type": "text", "text": "Ok."}]},
                {"role": "user", "content": [{"type": "text", "text": "now y", "cache_control": cached}]}]}),
        );
    }

    #[test]
    fn estimates_tokens_and_writes_refusals_and_error_ids() {
        let small = parse(json!({"messages": [{"role": "user", "content": "Hello there, how are you?"}]})).unwrap();
        let n = estimate_tokens(&small);
        assert!((6..=20).contains(&n), "{n}");
        let image = parse(json!({"messages": [{"role": "user", "content": [{"type": "text", "text": "x"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}]}]}))
        .unwrap();
        assert!(estimate_tokens(&image) >= IMAGE_TOKENS);
        let tools = parse(json!({"messages": [{"role": "user", "content": "Hello there, how are you?"}],
            "tools": [{"name": "search_mail", "description": "Search the mailbox for messages.",
                "input_schema": {"type": "object", "properties": {"query": {"type": "string"}}}}]}))
        .unwrap();
        assert!(estimate_tokens(&tools) > n + 10);

        let whole = message("msg_1", "haiku", "I can't help with that.", &[], &Usage::default(), &Finish::Refusal);
        assert_eq!(whole["stop_reason"], "refusal");
        let body: Value =
            serde_json::from_slice(&error_body("not found", "not_found_error", "req_1", "not_found")).unwrap();
        assert_eq!(
            body,
            json!({"type": "error", "error": {"type": "not_found_error", "message": "not found"},
            "request_id": "req_1"})
        );
    }

    #[test]
    fn writes_visible_thinking_blocks_without_signatures() {
        let calls = vec![OutCall { id: "toolu_1".into(), name: "look".into(), arguments: "{\"q\":1}".into() }];
        let usage = Usage { input: 4, output: 10, thinking: 6, ..Default::default() };
        let whole = message_blocks(
            "msg_1",
            "fable",
            &[
                AnswerBlock::Thinking("First. ".into()),
                AnswerBlock::Thinking("Second.".into()),
                AnswerBlock::Text("Here.".into()),
            ],
            &calls,
            &usage,
            &Finish::Stop,
        );
        assert_eq!(
            whole["content"],
            json!([
                {"type": "thinking", "thinking": "First. ", "signature": ""},
                {"type": "thinking", "thinking": "Second.", "signature": ""},
                {"type": "text", "text": "Here."},
                {"type": "tool_use", "id": "toolu_1", "name": "look", "input": {"q": 1}},
            ])
        );

        let mut hidden = Events::new("msg_1".into(), "fable".into(), false);
        assert!(hidden.thinking("Step 1. ").is_empty() && hidden.close_thinking().is_empty());
        let asks = |value: Value| shows_thinking(Some(&value));
        assert!(asks(json!({"type": "enabled", "budget_tokens": 2048})));
        assert!(asks(json!({"type": "adaptive", "display": "summarized"})));
        assert!(!asks(json!({"type": "adaptive", "display": "omitted"})));
        assert!(!asks(json!({"type": "disabled"})) && !asks(Value::Null) && !shows_thinking(None));

        let mut ev = Events::new("msg_1".into(), "fable".into(), true);
        let mut bytes = vec![ev.start(&usage)];
        bytes.extend(ev.thinking("Step 1. "));
        bytes.extend(ev.thinking("Step 2."));
        bytes.extend(ev.close_thinking());
        bytes.extend(ev.text("42"));
        bytes.extend(ev.done(&usage, &Finish::Stop));
        let stream: String = bytes.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
        assert!(!stream.contains("signature_delta"));
        let data: Vec<Value> =
            stream.lines().filter_map(|l| l.strip_prefix("data: ")).map(|d| serde_json::from_str(d).unwrap()).collect();
        assert_eq!(data[1]["content_block"], json!({"type": "thinking", "thinking": "", "signature": ""}));
        assert_eq!(data[2]["delta"], json!({"type": "thinking_delta", "thinking": "Step 1. "}));
        assert_eq!(data[3]["delta"], json!({"type": "thinking_delta", "thinking": "Step 2."}));
        assert_eq!(data[4], json!({"type": "content_block_stop", "index": 0}));
        assert_eq!(data[5]["index"], 1);
        assert_eq!(data[5]["content_block"], json!({"type": "text", "text": ""}));
    }
}
