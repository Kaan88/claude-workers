//! OpenAI Images generations, using a single turn of a served Codex model.

use std::num::NonZeroU32;

use serde_json::{json, Value};

use crate::config::{Config, Limits};
use crate::image::Image;
use crate::openai::{self, ChatRequest, Message, Refusal};

#[derive(Clone, Copy)]
pub enum ResponseFormat {
    Base64,
    Url,
}

impl ResponseFormat {
    pub fn body(self, created: u64, image: Image) -> String {
        let item = match self {
            Self::Base64 => json!({"b64_json": Value::String(image.data)}),
            Self::Url => json!({"url": format!("data:{};base64,{}", image.media_type, image.data)}),
        };
        json!({"created": created, "data": [item]}).to_string()
    }
}

fn model<'a>(config: &'a Config, requested: Option<&Value>) -> Result<&'a str, Refusal> {
    let default = config.default_image_model().ok_or(Refusal::ImagesNeedCodex)?;
    match requested {
        None | Some(Value::Null) => Ok(default),
        Some(Value::String(id)) => {
            if let Some(served) = config.codex_models.iter().find(|m| *m == id) {
                return Ok(served);
            }
            let alias = ["gpt-image-", "dall-e-"]
                .iter()
                .any(|prefix| id.strip_prefix(prefix).is_some_and(|suffix| !suffix.is_empty()));
            if alias && !config.models.contains(id) {
                return Ok(default);
            }
            Err(Refusal::ImageModel)
        }
        Some(_) => Err(Refusal::InvalidImageRequest("model", "model must be a string")),
    }
}

fn dimensions(size: &str) -> Option<(NonZeroU32, NonZeroU32)> {
    let (width, height) = size.split_once('x')?;
    if !width.bytes().chain(height.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((width.parse().ok()?, height.parse().ok()?))
}

pub fn parse_request(body: &[u8], limits: &Limits, config: &Config) -> Result<(ChatRequest, ResponseFormat), Refusal> {
    let body = openai::json_body(body, limits)?;
    let model = model(config, body.get("model"))?;
    let prompt = body["prompt"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or(Refusal::InvalidImageRequest("prompt", "prompt must be a non-empty string"))?;
    if !body["n"].is_null() && body["n"].as_u64() != Some(1) {
        return Err(Refusal::OneAnswer);
    }
    let format = match &body["response_format"] {
        Value::Null => ResponseFormat::Base64,
        Value::String(s) if s == "b64_json" => ResponseFormat::Base64,
        Value::String(s) if s == "url" => ResponseFormat::Url,
        _ => return Err(Refusal::InvalidImageRequest("response_format", "response_format must be b64_json or url")),
    };

    let mut notes =
        vec!["Call the image generation tool (image_gen) exactly once to generate one image. Use the user's message \
        as the image prompt. Do no other work and return no text after generating the image. If you cannot \
        generate it, briefly explain why."
            .to_string()];
    if !body["size"].is_null() && body["size"].as_str() != Some("auto") {
        let (width, height) = body["size"].as_str().and_then(dimensions).ok_or(Refusal::InvalidImageRequest(
            "size",
            "size must be auto or WxH with positive integer dimensions, for example 1024x1024",
        ))?;
        notes.push(format!(
            "Use a size of {width}x{height} pixels. If the exact size is unavailable, match its aspect ratio."
        ));
    }
    for (field, allowed, message) in [
        (
            "quality",
            &["auto", "low", "medium", "high", "standard", "hd"][..],
            "quality must be auto, low, medium, high, standard or hd",
        ),
        ("background", &["auto", "opaque", "transparent"][..], "background must be auto, opaque or transparent"),
    ] {
        if !body[field].is_null() {
            let value = body[field].as_str().filter(|v| allowed.contains(v));
            match value {
                Some("auto") => {}
                Some(value) => notes.push(format!("Use {value} for the image's {field}.")),
                None => return Err(Refusal::InvalidImageRequest(field, message)),
            }
        }
    }
    // `output_format` and `user` are accepted as compatibility fields. The bytes are the
    // tool's own output, and no end-user identifier is needed by Codex.
    let messages = vec![Message::User(prompt.into())];
    openai::check_conversation(&messages, limits)?;
    Ok((ChatRequest { extra_notes: notes, ..ChatRequest::new(model, messages) }, format))
}
