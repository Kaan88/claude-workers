//! The legacy OpenAI text completions (`POST /v1/completions`), on the same runs as chat: one
//! prompt string becomes one user message, and the gateway asks the model in the system prompt to
//! continue the text (or, with `suffix`, to fill the gap between prompt and suffix). No tools.

use bytes::Bytes;
use serde_json::{json, Value};

use crate::config::Limits;
use crate::openai::{self, ChatRequest, Content, Message, Refusal};
use crate::run::Finish;
use crate::stream::Usage;

/// What the gateway asks of the model for a plain completion.
pub const CONTINUE_NOTE: &str = "Continue the text the user gives from exactly where it ends. Answer with the \
     continuation only: no introduction, no comment, and do not repeat the given text.";

/// What the gateway asks of the model when a `suffix` is given (fill in the middle).
pub const FILL_NOTE: &str = "The user gives the text before a gap and the text after it. Answer with only the \
     text that belongs in the gap: no introduction, no comment, and neither given part.";

/// Reads and checks a completions request. `models` is the allow-list.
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
    let stream = match body.get("stream") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(Refusal::NotChat),
    };
    for field in ["n", "best_of"] {
        match body.get(field) {
            None | Some(Value::Null) => {}
            Some(n) if n.as_u64() == Some(1) => {}
            Some(_) => return Err(Refusal::OneAnswer),
        }
    }
    if body.get("echo").and_then(Value::as_bool) == Some(true) {
        return Err(Refusal::Echo);
    }
    if body.get("logprobs").is_some_and(|l| !l.is_null() && l != &json!(0) && l != &json!(false)) {
        return Err(Refusal::Logprobs);
    }
    let prompt = match body.get("prompt") {
        Some(Value::String(s)) => s.as_str(),
        Some(Value::Array(list)) if list.len() == 1 => list[0].as_str().ok_or(Refusal::OnePrompt)?,
        None | Some(Value::Null) => return Err(Refusal::NoUserMessage),
        Some(_) => return Err(Refusal::OnePrompt),
    };
    let suffix = match body.get("suffix") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return Err(Refusal::NotChat),
    };
    let include_usage = stream
        && body.get("stream_options").and_then(|o| o.get("include_usage")).and_then(Value::as_bool) == Some(true);
    let max_tokens = openai::max_tokens_of(body.get("max_tokens"))?;
    let stop = openai::stop_of(body.get("stop"))?;
    let (text, note) = match suffix {
        None => (prompt.to_string(), CONTINUE_NOTE),
        Some(after) => (format!("Text before the gap:\n{prompt}\n\nText after the gap:\n{after}"), FILL_NOTE),
    };
    let messages = vec![Message::User(Content::from(text))];
    openai::check_conversation(&messages, limits)?;
    Ok(ChatRequest {
        stream,
        include_usage,
        max_tokens,
        stop,
        extra_notes: vec![note.to_string()],
        ..ChatRequest::new(model, messages)
    })
}

/// Writes the chunks of one streamed completion and the whole answer.
pub struct Chunks {
    pub id: String,
    pub model: String,
    pub created: u64,
}

impl Chunks {
    fn chunk(&self, text: &str, finish: Option<&str>) -> Bytes {
        let value = json!({
            "id": self.id,
            "object": "text_completion",
            "created": self.created,
            "model": self.model,
            "system_fingerprint": openai::system_fingerprint(),
            "choices": [{"text": text, "index": 0, "logprobs": null, "finish_reason": finish}],
        });
        Bytes::from(format!("data: {value}\n\n"))
    }

    pub fn text(&self, text: &str) -> Bytes {
        self.chunk(text, None)
    }

    pub fn finish(&self, finish: &Finish) -> Bytes {
        self.chunk("", Some(finish.openai()))
    }

    pub fn usage(&self, usage: &Usage) -> Bytes {
        let value = json!({
            "id": self.id,
            "object": "text_completion",
            "created": self.created,
            "model": self.model,
            "system_fingerprint": openai::system_fingerprint(),
            "choices": [],
            "usage": openai::usage_json(usage),
        });
        Bytes::from(format!("data: {value}\n\n"))
    }

    pub fn whole(&self, text: &str, usage: &Usage, finish: &Finish) -> Value {
        json!({
            "id": self.id,
            "object": "text_completion",
            "created": self.created,
            "model": self.model,
            "system_fingerprint": openai::system_fingerprint(),
            "choices": [{"text": text, "index": 0, "logprobs": null, "finish_reason": finish.openai()}],
            "usage": openai::usage_json(usage),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn models() -> Vec<String> {
        crate::config::BUILTIN_MODELS.iter().map(|m| m.to_string()).collect()
    }

    fn parse(v: Value) -> Result<ChatRequest, Refusal> {
        parse_request(v.to_string().as_bytes(), &Limits::default(), &models())
    }

    #[test]
    fn reads_a_prompt_and_asks_for_a_continuation() {
        let req = parse(json!({"model": "haiku", "prompt": ["fn main() {"], "max_tokens": 16, "stop": "\n\n",
            "stream": true, "stream_options": {"include_usage": true}, "temperature": 0, "logprobs": null}))
        .unwrap();
        assert_eq!(req.messages, vec![Message::User("fn main() {".into())]);
        assert_eq!(req.max_tokens, Some(16));
        assert_eq!(req.stop, ["\n\n"]);
        assert!(req.include_usage && req.tools.is_empty());
        assert_eq!(req.notes(), [CONTINUE_NOTE]);
        let fim = parse(json!({"prompt": "let x = ", "suffix": ";"})).unwrap();
        assert_eq!(fim.notes(), [FILL_NOTE]);
        assert_eq!(
            fim.messages,
            vec![Message::User("Text before the gap:\nlet x = \n\nText after the gap:\n;".into())]
        );
    }

    #[test]
    fn refuses_what_it_must() {
        assert_eq!(parse(json!({"prompt": ["a", "b"]})).unwrap_err(), Refusal::OnePrompt);
        assert_eq!(parse(json!({"prompt": [1, 2, 3]})).unwrap_err(), Refusal::OnePrompt);
        assert_eq!(parse(json!({"prompt": [[1, 2]]})).unwrap_err(), Refusal::OnePrompt);
        assert_eq!(parse(json!({})).unwrap_err(), Refusal::NoUserMessage);
        assert_eq!(parse(json!({"prompt": "  "})).unwrap_err(), Refusal::NoUserMessage);
        assert_eq!(parse(json!({"prompt": "a", "n": 2})).unwrap_err(), Refusal::OneAnswer);
        assert_eq!(parse(json!({"prompt": "a", "best_of": 3})).unwrap_err(), Refusal::OneAnswer);
        assert_eq!(parse(json!({"prompt": "a", "echo": true})).unwrap_err(), Refusal::Echo);
        assert_eq!(parse(json!({"prompt": "a", "logprobs": 5})).unwrap_err(), Refusal::Logprobs);
        assert_eq!(parse(json!({"prompt": "a", "model": "davinci-002"})).unwrap_err(), Refusal::UnknownModel);
    }

    #[test]
    fn writes_chunks_and_whole_answers() {
        let c = Chunks { id: "cmpl-1".into(), model: "haiku".into(), created: 1 };
        let usage = Usage { input: 2, output: 3, ..Default::default() };
        let whole = c.whole("abc", &usage, &Finish::Length);
        assert_eq!(whole["object"], "text_completion");
        assert_eq!(whole["choices"][0]["text"], "abc");
        assert_eq!(whole["choices"][0]["finish_reason"], "length");
        assert_eq!(whole["usage"]["total_tokens"], 5);
        let chunk = String::from_utf8(c.text("x").to_vec()).unwrap();
        let v: Value = serde_json::from_str(chunk.strip_prefix("data: ").unwrap().trim()).unwrap();
        assert_eq!(v["choices"][0]["text"], "x");
        assert_eq!(v["choices"][0]["finish_reason"], Value::Null);
    }
}
