//! The OpenAI Responses API (`POST /v1/responses`): reading a request into the same
//! [`ChatRequest`] the other routes make, so runs, images, parking and follow-ups work the same
//! way, and writing the answer as a response object or as the API's semantic server-sent events.
//!
//! The gateway keeps no state: `previous_response_id`, `conversation`, stored prompts and item
//! references are refused, and `store` is ignored. A client continues a conversation, tool calls
//! included, by sending the whole of it in `input`, as with chat completions. Every error here is
//! a fixed sentence of the gateway's.

use bytes::Bytes;
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::config::Limits;
use crate::image::Image;
use crate::openai::{self, CallIn, ChatRequest, Choice, Content, Message, OutCall, Refusal, ToolDef};
use crate::run::{AnswerBlock, Finish};
use crate::stream::Usage;

/// What the response object repeats of the request (as the API does), and what the answer needs
/// of the request's tools.
#[derive(Debug, Clone, Default)]
pub struct Echo {
    pub(crate) fields: Map<String, Value>,
    /// The tools that came inside a `namespace` tool, by the name the model knows them by:
    /// the namespace and the tool's own name, as a call of theirs is written.
    spaces: HashMap<String, (String, String)>,
}

fn is_set(v: Option<&Value>) -> bool {
    v.is_some_and(|v| !v.is_null())
}

/// Tools the service itself runs. The gateway has none of them and reaches nothing, so they are
/// accepted and not offered to the model (Codex sends `web_search` with every request); the
/// response's `tools` leaves them out.
const HOSTED_TOOLS: [&str; 11] = [
    "web_search",
    "web_search_2025_08_26",
    "web_search_preview",
    "web_search_preview_2025_03_11",
    "file_search",
    "code_interpreter",
    "image_generation",
    "computer",
    "computer_use_preview",
    "mcp",
    "tool_search",
];

/// The name the model knows a tool of a namespace by.
fn spaced(namespace: &str, name: &str) -> String {
    format!("{namespace}__{name}")
}

/// The tools of a request: those offered to the model, and the list as the response repeats it.
#[derive(Debug, Default)]
struct Offered {
    tools: Vec<ToolDef>,
    echo: Vec<Value>,
    spaces: HashMap<String, (String, String)>,
}

/// A function tool as the response object repeats it: what the gateway read of it (so it is as
/// small as `--max-schema` makes it), never the request's own bytes.
fn echo_tool(name: &str, tool: &ToolDef, given: &Value) -> Value {
    let mut out = json!({"type": "function", "name": name, "description": tool.description,
        "parameters": tool.parameters});
    if let Some(strict) = given.get("strict").and_then(Value::as_bool) {
        out["strict"] = json!(strict);
    }
    out
}

fn tools_of(body: &Value, limits: &Limits) -> Result<Offered, Refusal> {
    let list = match body.get("tools") {
        None | Some(Value::Null) => return Ok(Offered::default()),
        Some(Value::Array(list)) => list,
        Some(_) => return Err(Refusal::NotChat),
    };
    let mut offered = Offered::default();
    let room = |tools: &[ToolDef], more: usize| match tools.len().saturating_add(more) {
        got if got > limits.max_tools => Err(Refusal::TooManyTools(openai::Over { got, max: limits.max_tools })),
        _ => Ok(()),
    };
    room(&[], list.len())?;
    for tool in list {
        let def = |from: &Value, earlier: &[ToolDef]| {
            openai::tool_def(earlier, from.get("name"), from.get("description"), from.get("parameters"), limits)
        };
        match tool.get("type").and_then(Value::as_str) {
            Some("function") => {
                let read = def(tool, &offered.tools)?;
                offered.echo.push(echo_tool(&read.name, &read, tool));
                offered.tools.push(read);
            }
            // Function tools under one name (Codex groups its sub-agent tools and each MCP
            // server's so): each is offered as `<namespace>__<name>`, and a call of it goes back
            // with the two apart, as the API writes it.
            Some("namespace") => {
                let space = tool.get("name").and_then(Value::as_str).ok_or(Refusal::NotChat)?;
                if !openai::valid_tool_name(space) {
                    return Err(Refusal::BadToolName);
                }
                let about = match tool.get("description") {
                    None | Some(Value::Null) => "",
                    Some(Value::String(s)) => s.as_str(),
                    Some(_) => return Err(Refusal::NotChat),
                };
                if about.len() > limits.max_schema {
                    return Err(Refusal::SchemaTooLarge(openai::Over { got: about.len(), max: limits.max_schema }));
                }
                let inner = tool.get("tools").and_then(Value::as_array).ok_or(Refusal::NotChat)?;
                room(&offered.tools, inner.len())?;
                let mut echoed = Vec::with_capacity(inner.len());
                for tool in inner {
                    if tool.get("type").and_then(Value::as_str) != Some("function") {
                        return Err(Refusal::ToolType);
                    }
                    let mut read = def(tool, &[])?;
                    echoed.push(echo_tool(&read.name, &read, tool));
                    let name = spaced(space, &read.name);
                    if offered.tools.iter().any(|t| t.name == name) {
                        return Err(Refusal::DuplicateTool);
                    }
                    let own = std::mem::replace(&mut read.name, name.clone());
                    offered.spaces.insert(name, (space.to_string(), own));
                    offered.tools.push(read);
                }
                let space = json!({"type": "namespace", "name": space, "description": about, "tools": echoed});
                offered.echo.push(space);
            }
            Some("custom") => return Err(Refusal::CustomTool),
            Some(kind) if HOSTED_TOOLS.contains(&kind) => {}
            _ => return Err(Refusal::ToolType),
        }
    }
    Ok(offered)
}

/// `text.format` in the form `openai::format_of` reads (chat's `response_format`).
fn format_value(body: &Value) -> Option<Value> {
    let format = body.get("text")?.get("format").filter(|f| !f.is_null())?;
    if format.get("type").and_then(Value::as_str) == Some("json_schema") {
        let schema = format.get("schema").cloned().unwrap_or(json!({}));
        return Some(json!({"type": "json_schema", "json_schema": {"schema": schema}}));
    }
    Some(format.clone())
}

/// `metadata` as the response object repeats it: the request's, when it is what the API takes
/// (at most 16 pairs of strings, a key of at most 64 characters and a value of at most 512);
/// otherwise none. It is accepted either way and never used.
fn echo_metadata(given: Option<&Value>) -> Value {
    let pairs = given.and_then(Value::as_object).filter(|pairs| {
        pairs.len() <= 16
            && pairs
                .iter()
                .all(|(k, v)| k.chars().count() <= 64 && v.as_str().is_some_and(|s| s.chars().count() <= 512))
    });
    pairs.map_or(json!({}), |pairs| Value::Object(pairs.clone()))
}

/// `text` as the response object repeats it: the format the gateway read (a schema is at most
/// `--max-schema`), with the schema's name when it is a short one.
fn echo_text(format: Option<&openai::Format>, given: &Value) -> Value {
    let format = match format {
        None => json!({"type": "text"}),
        Some(openai::Format::JsonObject) => json!({"type": "json_object"}),
        Some(openai::Format::JsonSchema(schema)) => {
            let asked = given.get("text").and_then(|text| text.get("format"));
            let name = asked.and_then(|f| f.get("name")).and_then(Value::as_str).filter(|n| n.len() <= 64);
            let mut out = json!({"type": "json_schema", "name": name.unwrap_or("response"), "schema": schema});
            if let Some(strict) = asked.and_then(|f| f.get("strict")).and_then(Value::as_bool) {
                out["strict"] = json!(strict);
            }
            out
        }
    };
    json!({ "format": format })
}

/// A function call of the conversation joins the assistant turn before it, as in chat.
fn push_call(messages: &mut Vec<Message>, call: CallIn) {
    match messages.last_mut() {
        Some(Message::Assistant { calls, .. }) => calls.push(call),
        _ => messages.push(Message::Assistant { text: String::new(), calls: vec![call] }),
    }
}

fn read_item(item: &Value, out: &mut Vec<Message>, limits: &Limits, images: &mut usize) -> Result<(), Refusal> {
    let field = |k: &str| item.get(k).and_then(Value::as_str).ok_or(Refusal::NotChat);
    match item.get("type").and_then(Value::as_str) {
        None | Some("message") => {
            let content = item.get("content");
            match field("role")? {
                "system" | "developer" => out.push(Message::System(openai::text_of(content)?)),
                "user" => out.push(Message::User(openai::user_message(content, limits, images)?)),
                "assistant" => {
                    let text = openai::text_of(content)?;
                    match out.last_mut() {
                        Some(Message::Assistant { text: earlier, calls }) if calls.is_empty() => {
                            earlier.push_str(&text)
                        }
                        _ => out.push(Message::Assistant { text, calls: Vec::new() }),
                    }
                }
                _ => return Err(Refusal::NotChat),
            }
        }
        Some("function_call") => {
            let arguments = match item.get("arguments") {
                None | Some(Value::Null) => "{}".to_string(),
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
            };
            let name = match item.get("namespace").and_then(Value::as_str) {
                Some(space) => spaced(space, field("name")?),
                None => field("name")?.to_string(),
            };
            push_call(out, CallIn { id: field("call_id")?.to_string(), name, arguments });
        }
        Some("function_call_output") => {
            // A string, or input_text / input_image parts.
            let output = openai::user_content(item.get("output"), limits, images)?;
            out.push(Message::Tool {
                call_id: field("call_id")?.to_string(),
                text: output.text(),
                is_error: false,
                images: output.image_list(),
            })
        }
        // The model's reasoning of an earlier turn: the CLI cannot take it back.
        Some("reasoning") => {}
        Some("item_reference") => return Err(Refusal::NoState),
        Some(kind) => return Err(openai::attachment_refusal(kind).unwrap_or(Refusal::NotChat)),
    }
    Ok(())
}

/// Reads and checks a Responses request. `models` is the allow-list.
pub fn parse_request(body: &[u8], limits: &Limits, models: &[String]) -> Result<(ChatRequest, Echo), Refusal> {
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
    if is_set(body.get("previous_response_id")) || is_set(body.get("conversation")) || is_set(body.get("prompt")) {
        return Err(Refusal::NoState);
    }
    if body.get("background").and_then(Value::as_bool) == Some(true) {
        return Err(Refusal::Background);
    }
    if body.get("top_logprobs").and_then(Value::as_u64).is_some_and(|n| n > 0) {
        return Err(Refusal::Logprobs);
    }
    let stream = match body.get("stream") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(Refusal::NotChat),
    };
    let effort = match body.get("reasoning").and_then(|r| r.get("effort")) {
        None | Some(Value::Null) => None,
        Some(Value::String(word)) => Some(openai::effort_of(word)?),
        Some(_) => return Err(Refusal::BadEffort),
    };
    let summary = body
        .get("reasoning")
        .and_then(|r| r.get("summary").or_else(|| r.get("generate_summary")))
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "auto" | "concise" | "detailed"));
    let max_tokens = openai::max_tokens_of(body.get("max_output_tokens"))?;
    let format = openai::format_of(format_value(&body).as_ref(), limits)?;
    let parallel_calls = body.get("parallel_tool_calls").and_then(Value::as_bool) != Some(false);

    let mut messages = Vec::new();
    match body.get("instructions") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if s.is_empty() => {}
        Some(Value::String(s)) => messages.push(Message::System(s.clone())),
        Some(_) => return Err(Refusal::NotChat),
    }
    let mut images = 0;
    match body.get("input") {
        Some(Value::String(text)) => messages.push(Message::User(Content::from(text.as_str()))),
        Some(Value::Array(items)) => {
            // The reasoning of earlier turns is skipped below: it takes no message's place.
            let got = items.iter().filter(|item| item["type"] != "reasoning").count();
            if got > limits.max_messages {
                return Err(Refusal::TooManyMessages(openai::Over { got, max: limits.max_messages }));
            }
            for item in items {
                read_item(item, &mut messages, limits, &mut images)?;
            }
        }
        _ => return Err(Refusal::NoUserMessage),
    }
    openai::check_conversation(&messages, limits)?;

    let choice = match body.get("tool_choice") {
        None | Some(Value::Null) => Some(Choice::Auto),
        Some(Value::String(word)) => match word.as_str() {
            "none" => None,
            "auto" => Some(Choice::Auto),
            "required" => Some(Choice::Required),
            _ => return Err(Refusal::BadToolChoice),
        },
        Some(Value::Object(o)) if o.get("type").and_then(Value::as_str) == Some("function") => {
            let name = o.get("name").and_then(Value::as_str).ok_or(Refusal::BadToolChoice)?;
            Some(Choice::Named(match o.get("namespace").and_then(Value::as_str) {
                Some(space) => spaced(space, name),
                None => name.to_string(),
            }))
        }
        Some(_) => return Err(Refusal::BadToolChoice),
    };
    // The response object repeats what was asked for, as the API does, three times in a stream.
    // Everything it repeats is something the gateway read and bounded, in the gateway's own
    // writing: never a field of the request as it came, whose size nothing but the body limit
    // bounds (with `tool_choice: "none"` not even the tools were looked at).
    let offered = tools_of(&body, limits);
    let (echoed_tools, spaces) = match &offered {
        Ok(offered) => (offered.echo.clone(), offered.spaces.clone()),
        Err(_) => Default::default(),
    };
    let echoed_choice = match &choice {
        None => json!("none"),
        Some(Choice::Auto) => json!("auto"),
        Some(Choice::Required) => json!("required"),
        Some(Choice::Named(name)) => match spaces.get(name) {
            Some((space, own)) => json!({"type": "function", "namespace": space, "name": own}),
            None => json!({"type": "function", "name": name}),
        },
    };
    let (tools, others, choice) = match choice {
        None => (Vec::new(), Vec::new(), Choice::Auto),
        Some(choice) => openai::apply_choice(offered?.tools, choice)?,
    };

    let mut echo = Map::new();
    // The system prompt, within `--max-system` (checked above with the conversation).
    let instructions = body.get("instructions").filter(|v| v.is_string()).cloned();
    echo.insert("instructions".into(), instructions.unwrap_or(Value::Null));
    echo.insert("tools".into(), Value::Array(echoed_tools));
    echo.insert("tool_choice".into(), echoed_choice);
    echo.insert("parallel_tool_calls".into(), json!(parallel_calls));
    echo.insert("max_output_tokens".into(), json!(max_tokens));
    echo.insert("text".into(), echo_text(format.as_ref(), &body));
    echo.insert("reasoning".into(), json!({"effort": effort, "summary": summary}));
    echo.insert("metadata".into(), echo_metadata(body.get("metadata")));
    echo.insert("previous_response_id".into(), Value::Null);
    echo.insert("store".into(), json!(false));
    echo.insert("truncation".into(), json!("disabled"));
    echo.insert("temperature".into(), Value::Null);
    echo.insert("top_p".into(), Value::Null);

    let req = ChatRequest {
        stream,
        tools,
        others,
        effort,
        max_tokens,
        format,
        choice,
        parallel_calls,
        ..ChatRequest::new(model, messages)
    };
    Ok((req, Echo { fields: echo, spaces }))
}

// ---- answers --------------------------------------------------------------------------------

/// The API's usage object. Cache reads and writes count as input tokens, and the model's
/// thinking is the output's `reasoning_tokens`, whether or not the answer shows its text.
fn usage_json(u: &Usage) -> Value {
    let input = u.prompt();
    let mut usage = json!({
        "input_tokens": input,
        "input_tokens_details": {"cached_tokens": u.cache_read},
        "output_tokens": u.output,
        "output_tokens_details": {"reasoning_tokens": u.thinking},
        "total_tokens": input.saturating_add(u.output),
    });
    if u.rounds > 1 {
        usage["rounds"] = json!(u.rounds);
    }
    usage
}

fn text_item(id: &str, text: &str, status: &str) -> Value {
    json!({"type": "message", "id": id, "status": status, "role": "assistant",
        "content": [{"type": "output_text", "text": text, "annotations": []}]})
}

fn reasoning_item(id: &str, text: Option<&str>) -> Value {
    match text {
        Some(text) => json!({
            "type": "reasoning",
            "id": id,
            "status": "completed",
            "summary": [{"type": "summary_text", "text": text}],
        }),
        None => json!({
            "type": "reasoning",
            "id": id,
            "status": "in_progress",
            "summary": [],
        }),
    }
}

/// A function call as an output item. A tool of a namespace is named as the API names it: the
/// namespace and the tool's own name apart.
fn call_item(echo: &Echo, id: &str, call: &OutCall, arguments: &str, status: &str) -> Value {
    let mut item = json!({"type": "function_call", "id": id, "call_id": call.id, "name": call.name,
        "arguments": arguments, "status": status});
    if let Some((space, own)) = echo.spaces.get(&call.name) {
        item["name"] = json!(own);
        item["namespace"] = json!(space);
    }
    item
}

/// Writes one answer: the response object, whole or as semantic events.
pub struct Writer {
    pub id: String,
    pub model: String,
    pub created: u64,
    pub(crate) completed_at: Option<u64>,
    echo: Echo,
    seq: u64,
    items: usize,
    /// The open reasoning item: its id and summary text so far.
    thinking: Option<(String, String)>,
    /// The open text item: its id and text so far.
    open: Option<(String, String)>,
    output: Vec<Value>,
    /// Images the model generated, each an output item of its own at the answer's end.
    images: Vec<Image>,
}

/// An image the model generated, as the Responses API's own image tool gives one.
fn image_item(id: &str, image: Option<&Image>) -> Value {
    match image {
        Some(image) => {
            json!({"type": "image_generation_call", "id": id, "status": "completed", "result": image.data()})
        }
        None => json!({"type": "image_generation_call", "id": id, "status": "in_progress", "result": null}),
    }
}

impl Writer {
    pub fn new(id: String, model: String, created: u64, echo: Echo) -> Self {
        Writer {
            id,
            model,
            created,
            completed_at: None,
            echo,
            seq: 0,
            items: 0,
            thinking: None,
            open: None,
            output: Vec::new(),
            images: Vec::new(),
        }
    }

    /// Images the model generated: after the text, an `image_generation_call` item for each.
    pub fn images(&mut self, images: &[Image]) {
        self.images.extend_from_slice(images);
    }

    /// An output item's id, as long as the response's own and beginning like it, as the API's
    /// do: the item's number takes the place of the last two digits.
    fn item_id(&mut self, prefix: &str) -> String {
        self.items += 1;
        let tail = self.id.strip_prefix("resp_").unwrap_or(&self.id);
        let head = tail.get(..tail.len().saturating_sub(2)).unwrap_or(tail);
        format!("{prefix}_{head}{:02x}", self.items)
    }

    /// The response object with this status, output and usage.
    pub fn object(&self, status: &str, output: &[Value], usage: Option<&Usage>, finish: Option<&Finish>) -> Value {
        let mut v = self.echo.fields.clone();
        v.insert("id".into(), json!(self.id));
        v.insert("object".into(), json!("response"));
        v.insert("created_at".into(), json!(self.created));
        v.insert("status".into(), json!(status));
        v.insert("model".into(), json!(self.model));
        v.insert("output".into(), json!(output));
        v.insert("error".into(), Value::Null);
        let incomplete = match finish {
            Some(Finish::Length) => Some(json!({"reason": "max_output_tokens"})),
            Some(Finish::Refusal) => Some(json!({"reason": "content_filter"})),
            _ => None,
        };
        v.insert("incomplete_details".into(), incomplete.unwrap_or(Value::Null));
        v.insert("usage".into(), usage.map(usage_json).unwrap_or(Value::Null));
        // The rest of what the API's response object has. None of it is taken from the request:
        // the gateway runs nothing in the background, keeps no cache key, user or safety
        // identifier, counts no tool calls and gives no logprobs.
        v.insert("background".into(), json!(false));
        v.insert("max_tool_calls".into(), Value::Null);
        v.insert("prompt_cache_key".into(), Value::Null);
        v.insert("safety_identifier".into(), Value::Null);
        v.insert("top_logprobs".into(), json!(0));
        v.insert("user".into(), Value::Null);
        // When the answer was complete: now, as this is written at its end.
        let now = || SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(self.created);
        v.insert(
            "completed_at".into(),
            if status == "completed" { json!(self.completed_at.unwrap_or_else(now)) } else { Value::Null },
        );
        // `auto`, as the API says while it has not chosen; then the tier the service named.
        let tier = usage.and_then(|u| u.tier.openai()).unwrap_or("auto");
        v.insert("service_tier".into(), json!(tier));
        Value::Object(v)
    }

    fn event(&mut self, kind: &str, data: Value) -> Bytes {
        let mut data = match data {
            Value::Object(o) => o,
            _ => Map::new(),
        };
        data.insert("type".into(), json!(kind));
        data.insert("sequence_number".into(), json!(self.seq));
        self.seq += 1;
        Bytes::from(format!("event: {kind}\ndata: {}\n\n", Value::Object(data)))
    }

    pub fn start(&mut self) -> Bytes {
        let response = self.object("in_progress", &[], None, None);
        let mut out = self.event("response.created", json!({"response": response})).to_vec();
        out.extend_from_slice(&self.event("response.in_progress", json!({"response": response})));
        Bytes::from(out)
    }

    pub fn shows_thinking(&self) -> bool {
        self.echo.fields.get("reasoning").is_some_and(|reasoning| reasoning["summary"].is_string())
    }

    pub fn thinking(&mut self, text: &str) -> Vec<Bytes> {
        if text.is_empty() || !self.shows_thinking() {
            return Vec::new();
        }
        let mut out = Vec::new();
        self.close_text(&mut out);
        let index = self.output.len();
        if self.thinking.is_none() {
            let id = self.item_id("rs");
            let item = reasoning_item(&id, None);
            out.push(self.event("response.output_item.added", json!({"output_index": index, "item": item})));
            let part = json!({"type": "summary_text", "text": ""});
            out.push(self.event(
                "response.reasoning_summary_part.added",
                json!({"item_id": id, "output_index": index, "summary_index": 0, "part": part}),
            ));
            self.thinking = Some((id, String::new()));
        }
        let id = self.thinking.as_ref().map(|(id, _)| id.clone()).unwrap_or_default();
        if let Some((_, all)) = self.thinking.as_mut() {
            all.push_str(text);
        }
        out.push(self.event(
            "response.reasoning_summary_text.delta",
            json!({"item_id": id, "output_index": index, "summary_index": 0, "delta": text}),
        ));
        out
    }

    fn finish_thinking(&mut self, out: &mut Vec<Bytes>) {
        let Some((id, text)) = self.thinking.take() else { return };
        let index = self.output.len();
        out.push(self.event(
            "response.reasoning_summary_text.done",
            json!({"item_id": id, "output_index": index, "summary_index": 0, "text": text}),
        ));
        let part = json!({"type": "summary_text", "text": text});
        out.push(self.event(
            "response.reasoning_summary_part.done",
            json!({"item_id": id, "output_index": index, "summary_index": 0, "part": part}),
        ));
        let item = reasoning_item(&id, Some(&text));
        out.push(self.event("response.output_item.done", json!({"output_index": index, "item": item})));
        self.output.push(item);
    }

    pub fn close_thinking(&mut self) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.finish_thinking(&mut out);
        out
    }

    pub fn text(&mut self, text: &str) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.finish_thinking(&mut out);
        let index = self.output.len();
        if self.open.is_none() {
            let id = self.item_id("msg");
            let item =
                json!({"type": "message", "id": id, "status": "in_progress", "role": "assistant", "content": []});
            out.push(self.event("response.output_item.added", json!({"output_index": index, "item": item})));
            let part = json!({"type": "output_text", "text": "", "annotations": []});
            out.push(self.event(
                "response.content_part.added",
                json!({"item_id": id, "output_index": index, "content_index": 0, "part": part}),
            ));
            self.open = Some((id, String::new()));
        }
        let id = self.open.as_ref().map(|(id, _)| id.clone()).unwrap_or_default();
        if let Some((_, all)) = self.open.as_mut() {
            all.push_str(text);
        }
        out.push(self.event(
            "response.output_text.delta",
            json!({"item_id": id, "output_index": index, "content_index": 0, "delta": text, "logprobs": []}),
        ));
        out
    }

    fn close_text(&mut self, out: &mut Vec<Bytes>) {
        let Some((id, text)) = self.open.take() else { return };
        let index = self.output.len();
        out.push(self.event(
            "response.output_text.done",
            json!({"item_id": id, "output_index": index, "content_index": 0, "text": text, "logprobs": []}),
        ));
        let part = json!({"type": "output_text", "text": text, "annotations": []});
        out.push(self.event(
            "response.content_part.done",
            json!({"item_id": id, "output_index": index, "content_index": 0, "part": part}),
        ));
        let item = text_item(&id, &text, "completed");
        out.push(self.event("response.output_item.done", json!({"output_index": index, "item": item})));
        self.output.push(item);
    }

    /// The last events: the calls (if any), then `response.completed` (or `response.incomplete`).
    pub fn end(&mut self, calls: &[OutCall], usage: &Usage, finish: &Finish) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.finish_thinking(&mut out);
        self.close_text(&mut out);
        for image in std::mem::take(&mut self.images) {
            let index = self.output.len();
            let id = self.item_id("ig");
            let added = image_item(&id, None);
            out.push(self.event("response.output_item.added", json!({"output_index": index, "item": added})));
            let item = image_item(&id, Some(&image));
            out.push(self.event("response.output_item.done", json!({"output_index": index, "item": item})));
            self.output.push(item);
        }
        for call in calls {
            let index = self.output.len();
            let id = self.item_id("fc");
            let added = call_item(&self.echo, &id, call, "", "in_progress");
            out.push(self.event("response.output_item.added", json!({"output_index": index, "item": added})));
            out.push(self.event(
                "response.function_call_arguments.delta",
                json!({"item_id": id, "output_index": index, "delta": call.arguments}),
            ));
            out.push(self.event(
                "response.function_call_arguments.done",
                json!({"item_id": id, "output_index": index, "arguments": call.arguments}),
            ));
            let item = call_item(&self.echo, &id, call, &call.arguments, "completed");
            out.push(self.event("response.output_item.done", json!({"output_index": index, "item": item})));
            self.output.push(item);
        }
        let (kind, status) = match finish {
            Finish::Length | Finish::Refusal if calls.is_empty() => ("response.incomplete", "incomplete"),
            _ => ("response.completed", "completed"),
        };
        let response = self.object(status, &self.output, Some(usage), Some(finish));
        out.push(self.event(kind, json!({"response": response})));
        out
    }

    /// An `error` event, then `response.failed` with the response as it stood (clients that wait
    /// for a terminal response event get one).
    pub fn error(&mut self, error: &crate::run::RunError, code: &str) -> Vec<Bytes> {
        let mut out = Vec::new();
        self.finish_thinking(&mut out);
        self.close_text(&mut out);
        let mut detail = json!({"code": code, "message": error.message, "param": null});
        error.annotate(&mut detail, true);
        out.push(self.event("error", detail.clone()));
        let mut response = self.object("failed", &self.output, None, None);
        if let Some(fields) = detail.as_object_mut() {
            fields.remove("param");
        }
        response["error"] = detail;
        out.push(self.event("response.failed", json!({"response": response})));
        out
    }

    /// A whole answer, with ordered thinking and text blocks only on opt-in.
    pub fn whole_blocks(
        &mut self,
        text: &str,
        blocks: &[AnswerBlock],
        calls: &[OutCall],
        usage: &Usage,
        finish: &Finish,
    ) -> Value {
        let mut output = Vec::new();
        if self.shows_thinking() {
            for block in blocks {
                match block {
                    AnswerBlock::Thinking(thinking) if !thinking.is_empty() => {
                        let id = self.item_id("rs");
                        output.push(reasoning_item(&id, Some(thinking)));
                    }
                    AnswerBlock::Text(text) if !text.is_empty() => {
                        let id = self.item_id("msg");
                        output.push(text_item(&id, text, "completed"));
                    }
                    _ => {}
                }
            }
        } else if !text.is_empty() {
            // Suppressed thinking must not split the answer into separate messages.
            let id = self.item_id("msg");
            output.push(text_item(&id, text, "completed"));
        }
        for image in std::mem::take(&mut self.images) {
            let id = self.item_id("ig");
            output.push(image_item(&id, Some(&image)));
        }
        for call in calls {
            let id = self.item_id("fc");
            output.push(call_item(&self.echo, &id, call, &call.arguments, "completed"));
        }
        let cut = matches!(finish, Finish::Length | Finish::Refusal) && calls.is_empty();
        let status = if cut { "incomplete" } else { "completed" };
        self.object(status, &output, Some(usage), Some(finish))
    }

    /// A whole answer.
    #[cfg(test)]
    pub fn whole(&mut self, text: &str, calls: &[OutCall], usage: &Usage, finish: &Finish) -> Value {
        self.whole_blocks(text, &[AnswerBlock::Text(text.to_owned())], calls, usage, finish)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openai::ToolOut;

    fn models() -> Vec<String> {
        crate::config::BUILTIN_MODELS.iter().map(|m| m.to_string()).collect()
    }

    fn parse(v: Value) -> Result<(ChatRequest, Echo), Refusal> {
        parse_request(v.to_string().as_bytes(), &Limits::default(), &models())
    }

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

    #[test]
    fn review_deprecated_summary_alias_respects_modern_field() {
        for (reasoning, expected) in [
            (json!({"generate_summary":"concise"}), json!("concise")),
            (json!({"generate_summary":"concise","summary":"detailed"}), json!("detailed")),
            (json!({"generate_summary":"concise","summary":null}), Value::Null),
        ] {
            let (_, echo) = parse(json!({"model":"haiku","input":"Ask","reasoning":reasoning})).unwrap();
            let mut w = Writer::new("resp_test".into(), "haiku".into(), 1, echo);
            assert_eq!(w.object("in_progress", &[], None, None)["reasoning"]["summary"], expected);
            assert_eq!(!w.thinking("Summary.").is_empty(), !expected.is_null());
        }
    }

    #[test]
    fn reads_a_string_input_and_instructions() {
        let (req, echo) = parse(json!({"model": "haiku", "input": "Hello", "instructions": "Be brief.",
            "max_output_tokens": 100, "reasoning": {"effort": "high"}, "store": true, "temperature": 0.3}))
        .unwrap();
        assert_eq!(req.messages, vec![Message::System("Be brief.".into()), Message::User("Hello".into())]);
        assert_eq!(req.max_tokens, Some(100));
        assert_eq!(req.effort.as_deref(), Some("high"));
        assert_eq!(echo.fields["store"], false);
        assert_eq!(echo.fields["instructions"], "Be brief.");
    }

    /// The response object repeats what the gateway read, in its own writing, never a field as it
    /// came: nothing a client sends in `tools`, `tool_choice`, `text` or `metadata` comes back
    /// larger than the limits allow, and what is ordinary comes back as the API gives it.
    #[test]
    fn the_response_repeats_only_what_was_read_and_bounded() {
        let big = "x".repeat(100_000);
        let tool = |name: &str| {
            json!({"type": "function", "name": name, "description": "d", "strict": true,
            "parameters": {"type": "object", "properties": {}}, "junk": big})
        };
        let echo_of = |v: Value| parse(v).unwrap().1.fields;
        let ask = |extra: Value| {
            let mut v = json!({"model": "haiku", "input": "Hello"});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            v
        };
        // An ordinary request comes back as the API repeats it.
        let schema = json!({"type": "object", "properties": {"a": {"type": "string"}}});
        let echo = echo_of(ask(json!({"tools": [tool("look"), tool("find")], "max_output_tokens": 50,
            "tool_choice": {"type": "function", "name": "find"}, "metadata": {"trace": "t-1"},
            "text": {"format": {"type": "json_schema", "name": "answer", "strict": true, "schema": schema}}})));
        assert_eq!(
            echo["tools"][1],
            json!({"type": "function", "name": "find", "description": "d", "strict": true,
                "parameters": {"type": "object", "properties": {}}})
        );
        assert_eq!(echo["tools"].as_array().unwrap().len(), 2, "all that were offered, though one was chosen");
        assert_eq!(echo["tool_choice"], json!({"type": "function", "name": "find"}));
        assert_eq!(echo["metadata"], json!({"trace": "t-1"}));
        assert_eq!(echo["max_output_tokens"], 50);
        assert_eq!(
            echo["text"],
            json!({"format": {"type": "json_schema", "name": "answer", "strict": true, "schema": schema}})
        );
        let plain = echo_of(ask(json!({})));
        assert_eq!(
            (&plain["tools"], &plain["tool_choice"], &plain["text"], &plain["metadata"], &plain["instructions"]),
            (&json!([]), &json!("auto"), &json!({"format": {"type": "text"}}), &json!({}), &Value::Null)
        );
        // Whatever else a field carries stays behind.
        let stuffed = ask(json!({
            "tools": [tool("look")], "tool_choice": {"type": "function", "name": "look", "junk": big},
            "text": {"format": {"type": "json_object", "junk": big}, "junk": big},
            "metadata": {"a": big}}));
        let echo = Value::Object(echo_of(stuffed));
        assert!(echo.to_string().len() < 2000, "{}", echo.to_string().len());
        assert_eq!(echo["metadata"], json!({}));
        assert_eq!(echo["text"], json!({"format": {"type": "json_object"}}));
        for metadata in [json!([big]), json!({"a": 1}), json!({"k".repeat(65): "v"}), json!("m")] {
            assert_eq!(echo_of(ask(json!({"metadata": metadata})))["metadata"], json!({}));
        }
        // With `tool_choice: "none"` no tool is offered to the model, and tools that are not
        // within the limits are not repeated either (they are not refused: they are not used).
        let none = echo_of(ask(json!({"tools": [tool("look")], "tool_choice": "none"})));
        assert_eq!((none["tools"].as_array().unwrap().len(), &none["tool_choice"]), (1, &json!("none")));
        let huge = json!({"type": "function", "name": "t", "parameters": {"type": "object", "description": big}});
        let (req, echo) = parse(ask(json!({"tools": [huge.clone()], "tool_choice": "none"}))).unwrap();
        assert!(req.tools.is_empty());
        assert_eq!(echo.fields["tools"], json!([]));
        assert!(matches!(parse(ask(json!({"tools": [huge]}))).unwrap_err(), Refusal::SchemaTooLarge(_)));
    }

    #[test]
    fn reads_items_with_images_calls_and_outputs() {
        let url = format!("data:image/png;base64,{PNG}");
        let (req, _) = parse(json!({"model": "haiku", "parallel_tool_calls": false,
        "tools": [{"type": "function", "name": "search_mail", "parameters": {"type": "object"}, "strict": true}],
        "text": {"format": {"type": "json_schema", "name": "x", "schema": {"type": "object"}}},
        "input": [
            {"role": "user", "content": [{"type": "input_text", "text": "Find "},
                {"type": "input_image", "image_url": url, "detail": "auto"}]},
            {"type": "reasoning", "id": "rs_1", "summary": []},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Looking."}]},
            {"type": "function_call", "call_id": "call_a", "name": "search_mail", "arguments": "{\"q\":1}"},
            {"type": "function_call", "call_id": "call_b", "name": "search_mail", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_a", "output": "one"},
            {"type": "function_call_output", "call_id": "call_b", "output": [{"type": "input_text", "text": "two"}]},
        ]}))
        .unwrap();
        assert_eq!(req.images(), 1);
        assert!(!req.parallel_calls);
        assert_eq!(req.tools[0].name, "search_mail");
        assert!(matches!(req.format, Some(openai::Format::JsonSchema(_))));
        match &req.messages[1] {
            Message::Assistant { text, calls } => {
                assert_eq!(text, "Looking.");
                assert_eq!(calls.len(), 2);
                assert_eq!(calls[0].arguments, "{\"q\":1}");
            }
            other => panic!("{other:?}"),
        }
        let out = |id: &str, text: &str| ToolOut {
            id: id.into(),
            text: text.into(),
            is_error: false,
            images: vec![],
            notes: None,
        };
        assert_eq!(req.trailing_results(), vec![out("call_a", "one"), out("call_b", "two")]);
    }

    #[test]
    fn refuses_what_it_must() {
        let base = || json!({"model": "haiku", "input": "hi"});
        let with = |k: &str, v: Value| {
            let mut b = base();
            b[k] = v;
            parse(b).unwrap_err()
        };
        assert_eq!(with("previous_response_id", json!("resp_1")), Refusal::NoState);
        assert_eq!(with("conversation", json!("conv_1")), Refusal::NoState);
        assert_eq!(with("background", json!(true)), Refusal::Background);
        assert_eq!(with("tools", json!([{"type": "local_shell"}])), Refusal::ToolType);
        assert_eq!(with("tools", json!([{"type": "custom", "name": "apply_patch"}])), Refusal::CustomTool);
        // The service's own tools are taken and not offered.
        let (req, echo) = parse(json!({"input": "hi", "tools": [{"type": "web_search"}, {"type": "mcp"}]})).unwrap();
        assert!(req.tools.is_empty());
        assert_eq!(echo.fields["tools"], json!([]));
        assert_eq!(with("model", json!("gpt-5")), Refusal::UnknownModel);
        assert_eq!(with("input", json!([{"type": "item_reference", "id": "msg_1"}])), Refusal::NoState);
        assert_eq!(
            with("input", json!([{"role": "user", "content": [{"type": "input_file", "file_id": "f"}]}])),
            Refusal::File
        );
        assert_eq!(
            with(
                "input",
                json!([{"role": "user", "content": [{"type": "input_image", "image_url": "https://x/y.png"}]}])
            ),
            Refusal::RemoteImage
        );
        assert_eq!(with("input", json!(5)), Refusal::NoUserMessage);
        assert_eq!(with("tool_choice", json!({"type": "web_search"})), Refusal::BadToolChoice);
        assert!(parse(json!({"input": "hi", "previous_response_id": null, "store": false})).is_ok());
    }

    #[test]
    fn writes_events_and_whole_answers() {
        let calls = vec![OutCall { id: "call_1".into(), name: "t".into(), arguments: "{\"a\":1}".into() }];
        let usage = Usage { input: 3, cache_read: 4, output: 5, ..Default::default() };
        let mut w = Writer::new("resp_abc".into(), "haiku".into(), 1, Echo::default());
        let mut all = vec![w.start()];
        all.extend(w.text("Hel"));
        all.extend(w.text("lo"));
        all.extend(w.end(&calls, &usage, &Finish::Stop));
        let text: String = all.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
        let kinds: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("event: ")).collect();
        assert_eq!(
            kinds,
            [
                "response.created",
                "response.in_progress",
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta",
                "response.output_text.delta",
                "response.output_text.done",
                "response.content_part.done",
                "response.output_item.done",
                "response.output_item.added",
                "response.function_call_arguments.delta",
                "response.function_call_arguments.done",
                "response.output_item.done",
                "response.completed",
            ]
        );
        let data: Vec<Value> =
            text.lines().filter_map(|l| l.strip_prefix("data: ")).map(|d| serde_json::from_str(d).unwrap()).collect();
        let seqs: Vec<u64> = data.iter().map(|d| d["sequence_number"].as_u64().unwrap()).collect();
        assert_eq!(seqs, (0..14).collect::<Vec<u64>>());
        let done = &data[13]["response"];
        assert_eq!(done["status"], "completed");
        // The fields of the API's response object that the gateway has nothing to say in.
        let started = &data[0]["response"];
        assert_eq!((&started["completed_at"], &started["service_tier"]), (&Value::Null, &json!("auto")));
        assert!(done["completed_at"].as_u64().is_some_and(|at| at >= 1));
        for (field, value) in [
            ("background", json!(false)),
            ("top_logprobs", json!(0)),
            ("user", Value::Null),
            ("max_tool_calls", Value::Null),
            ("prompt_cache_key", Value::Null),
            ("safety_identifier", Value::Null),
        ] {
            assert_eq!(done[field], value, "{field}");
            assert!(done.as_object().unwrap().contains_key(field), "{field}");
        }
        let named = Usage { tier: crate::stream::Tier::Standard, ..usage };
        let mut w2 = Writer::new("resp_abc".into(), "haiku".into(), 1, Echo::default());
        assert_eq!(w2.whole("x", &[], &named, &Finish::Stop)["service_tier"], "default");
        assert_eq!(done["output"][0]["content"][0]["text"], "Hello");
        assert_eq!(done["output"][1]["call_id"], "call_1");
        assert_eq!(done["usage"]["input_tokens"], 7);
        assert_eq!(done["usage"]["total_tokens"], 12);

        let mut w = Writer::new("resp_x".into(), "haiku".into(), 1, Echo::default());
        let whole = w.whole("cut", &[], &usage, &Finish::Length);
        assert_eq!(whole["status"], "incomplete");
        assert_eq!(whole["incomplete_details"]["reason"], "max_output_tokens");
        assert_eq!(whole["object"], "response");
        let mut w = Writer::new("resp_y".into(), "haiku".into(), 1, Echo::default());
        let ended: String =
            w.end(&[], &usage, &Finish::Length).iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
        assert!(ended.contains("event: response.incomplete"));
    }

    #[test]
    fn reasoning_sent_back_changes_nothing_of_the_conversation() {
        let thought = |text: &str| {
            json!({"type": "reasoning", "id": "rs_1", "status": "completed", "encrypted_content": null,
                "summary": [{"type": "summary_text", "text": text}]})
        };
        let said = |text: &str| json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]});
        let call = json!({"type": "function_call", "call_id": "c1", "name": "look", "arguments": "{}"});
        let result = json!({"type": "function_call_output", "call_id": "c1", "output": "found"});
        let ask = json!({"role": "user", "content": "hi"});
        let with = json!([
            ask,
            thought("one"),
            said("A"),
            thought("two"),
            said("B"),
            thought("three"),
            call,
            result,
            thought("four"),
            said("C"),
            ask
        ]);
        // As it was before answers had reasoning: one text in one item.
        let without = json!([ask, said("AB"), call, result, said("C"), ask]);
        let models = ["haiku".to_string()];
        let read = |input: &Value, max_messages: usize| {
            let limits = Limits { max_messages, ..Limits::default() };
            parse_request(json!({"model": "haiku", "input": input}).to_string().as_bytes(), &limits, &models)
                .map(|(req, _)| format!("{:?}", req.messages))
        };
        let plain = read(&without, 6).unwrap();
        assert_eq!(read(&with, 7).unwrap(), plain, "the seven other items are within the limit");
        assert!(matches!(read(&with, 6), Err(Refusal::TooManyMessages(openai::Over { got: 7, max: 6 }))));
        assert!(!plain.contains("three"));
    }

    #[test]
    fn writes_reasoning_items_in_order_and_closes_cut_streams() {
        let calls = vec![OutCall { id: "call_1".into(), name: "t".into(), arguments: "{}".into() }];
        let usage = Usage { input: 3, output: 9, thinking: 5, ..Default::default() };
        let (_, echo) = parse(json!({"model":"haiku", "input":"Ask", "reasoning":{"summary":"detailed"}})).unwrap();
        let mut w = Writer::new("resp_0123456789abcdef".into(), "fable".into(), 1, echo.clone());
        let mut all = vec![w.start()];
        all.extend(w.thinking("Step 1. "));
        all.extend(w.thinking("Step 2."));
        all.extend(w.close_thinking());
        all.extend(w.thinking("Step 3."));
        all.extend(w.text("Answer."));
        all.extend(w.end(&calls, &usage, &Finish::Stop));
        let text: String = all.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
        let kinds: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("event: ")).collect();
        assert_eq!(
            kinds,
            [
                "response.created",
                "response.in_progress",
                "response.output_item.added",
                "response.reasoning_summary_part.added",
                "response.reasoning_summary_text.delta",
                "response.reasoning_summary_text.delta",
                "response.reasoning_summary_text.done",
                "response.reasoning_summary_part.done",
                "response.output_item.done",
                "response.output_item.added",
                "response.reasoning_summary_part.added",
                "response.reasoning_summary_text.delta",
                "response.reasoning_summary_text.done",
                "response.reasoning_summary_part.done",
                "response.output_item.done",
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta",
                "response.output_text.done",
                "response.content_part.done",
                "response.output_item.done",
                "response.output_item.added",
                "response.function_call_arguments.delta",
                "response.function_call_arguments.done",
                "response.output_item.done",
                "response.completed",
            ]
        );
        let data: Vec<Value> =
            text.lines().filter_map(|l| l.strip_prefix("data: ")).map(|d| serde_json::from_str(d).unwrap()).collect();
        let seqs: Vec<u64> = data.iter().map(|d| d["sequence_number"].as_u64().unwrap()).collect();
        assert_eq!(seqs, (0..data.len() as u64).collect::<Vec<u64>>());
        let output = data.last().unwrap()["response"]["output"].as_array().unwrap();
        assert_eq!(output.len(), 4);
        assert_eq!(output[0]["type"], "reasoning");
        assert!(output[0]["id"].as_str().unwrap().starts_with("rs_"));
        assert_eq!(output[0]["status"], "completed");
        assert_eq!(output[0]["summary"], json!([{"type": "summary_text", "text": "Step 1. Step 2."}]));
        assert!(output[0].get("encrypted_content").is_none());
        assert_eq!(output[1]["summary"], json!([{"type": "summary_text", "text": "Step 3."}]));
        assert_eq!(output[2]["type"], "message");
        assert_eq!(output[2]["content"][0]["text"], "Answer.");
        assert_eq!(output[3]["type"], "function_call");

        // Whole answer preserves exact block order before tool calls.
        let mut w_whole = Writer::new("resp_0123456789abcdef".into(), "fable".into(), 1, echo.clone());
        let whole = w_whole.whole_blocks(
            "Answer.",
            &[
                AnswerBlock::Thinking("Step 1. Step 2.".into()),
                AnswerBlock::Thinking("Step 3.".into()),
                AnswerBlock::Text("Answer.".into()),
            ],
            &calls,
            &usage,
            &Finish::Stop,
        );
        assert_eq!(whole["output"], json!(output));
        assert_eq!(whole["reasoning"]["summary"], "detailed");
        for event in [&data[0], &data[1], data.last().unwrap()] {
            assert_eq!(event["response"]["reasoning"]["summary"], "detailed");
        }

        // Cut-off stream during thinking closes the partial reasoning item before response.failed.
        let mut cut = Writer::new("resp_cut00".into(), "fable".into(), 1, echo);
        let mut cut_bytes = vec![cut.start()];
        cut_bytes.extend(cut.thinking("Half thought"));
        cut_bytes.extend(cut.error(&"upstream failed".into(), "server_error"));
        let cut_text: String = cut_bytes.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
        let cut_data: Vec<Value> = cut_text
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .map(|d| serde_json::from_str(d).unwrap())
            .collect();
        let failed = &cut_data.last().unwrap()["response"];
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["output"][0]["summary"], json!([{"type": "summary_text", "text": "Half thought"}]));
    }
}
