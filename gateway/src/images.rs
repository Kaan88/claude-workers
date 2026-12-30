//! OpenAI Images operations, with one served Codex run per result.

use serde::Serialize;
use serde_json::{Map, Value};

use crate::config::{valid_model_name, Config, Limits, BUILTIN_MODELS};
use crate::image::Image;
use crate::image_output::{self, Format, Rendered, Settings};
use crate::multipart;
use crate::openai::{self, ChatRequest, Content, Message, Refusal};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Generate,
    Edit,
    Vary,
}

enum ResponseFormat {
    Base64,
    Url,
}

pub struct Reply {
    pub count: usize,
    pub output: Settings,
    format: ResponseFormat,
    quality: &'static str,
    background: &'static str,
}

impl Reply {
    pub fn body(self, created: u64, images: Vec<Rendered>) -> Result<String, Refusal> {
        #[derive(Serialize)]
        #[serde(rename_all = "snake_case")]
        enum Item {
            B64Json(String),
            Url(String),
        }
        #[derive(Serialize)]
        struct Body {
            created: u64,
            data: Vec<Item>,
            output_format: &'static str,
            size: String,
            quality: &'static str,
            background: &'static str,
        }
        let size = images
            .first()
            .filter(|first| images.iter().all(|image| image.size == first.size))
            .map_or_else(|| "auto".to_owned(), |first| format!("{}x{}", first.size.0, first.size.1));
        let data = images
            .into_iter()
            .map(|result| match self.format {
                ResponseFormat::Base64 => Item::B64Json(result.image.into_data()),
                ResponseFormat::Url => {
                    Item::Url(format!("data:{};base64,{}", result.image.media_type, result.image.data()))
                }
            })
            .collect();
        serde_json::to_string(&Body {
            created,
            data,
            output_format: self.output.format.name(),
            size,
            quality: self.quality,
            background: self.background,
        })
        .map_err(|_| Refusal::Internal)
    }
}

fn claude_id(config: &Config, id: &str) -> bool {
    let id = id.strip_suffix("[1m]").unwrap_or(id);
    if config.models.iter().any(|m| m == id) && !config.is_codex(id) {
        return true;
    }
    // Claude's current ids put the family first. Older ids such as claude-3-5-sonnet-20241022
    // put it after the version. Only known family names and version/date components match.
    let mut parts = match id.strip_prefix("claude-") {
        Some(id) => id.split('-'),
        None if id.split('-').next().is_some_and(|part| BUILTIN_MODELS.contains(&part)) => id.split('-'),
        None => return false,
    }
    .peekable();
    let mut family = false;
    while let Some(part) = parts.next() {
        if !family && BUILTIN_MODELS.contains(&part) {
            family = true;
        } else if !(part.bytes().all(|b| b.is_ascii_digit()) && !part.is_empty()
            || part == "latest" && family && parts.peek().is_none())
        {
            return false;
        }
    }
    family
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
            if valid_model_name(id) && (alias || claude_id(config, id)) {
                return Ok(default);
            }
            Err(Refusal::ImageModel)
        }
        Some(_) => Err(Refusal::InvalidImageRequest("model", "model must be a string")),
    }
}

fn dimensions(size: &str) -> Option<(u32, u32)> {
    let (width, height) = size.split_once('x')?;
    if !width.bytes().chain(height.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let bounded = |side: &str| {
        side.parse().ok().filter(|n| (image_output::MIN_DIMENSION..=image_output::MAX_DIMENSION).contains(n))
    };
    Some((bounded(width)?, bounded(height)?))
}

const BAD_COMPRESSION: Refusal =
    Refusal::InvalidImageRequest("output_compression", "output_compression must be a whole number from 0 to 100");

fn output_settings(body: &Value, background: &str) -> Result<Settings, Refusal> {
    let size = match &body["size"] {
        Value::Null => None,
        Value::String(s) if s == "auto" => None,
        other => Some(other.as_str().and_then(dimensions).ok_or(Refusal::InvalidImageRequest(
            "size",
            "size must be auto or WxH with both dimensions from 64 to 4096 pixels",
        ))?),
    };
    let format = match &body["output_format"] {
        Value::Null => Format::Png,
        Value::String(s) if s == "png" => Format::Png,
        Value::String(s) if s == "jpeg" => Format::Jpeg,
        Value::String(s) if s == "webp" => Format::Webp,
        _ => return Err(Refusal::InvalidImageRequest("output_format", "output_format must be png, jpeg or webp")),
    };
    if format == Format::Jpeg && background == "transparent" {
        return Err(Refusal::InvalidImageRequest(
            "background",
            "transparent background is unavailable with jpeg output",
        ));
    }
    let compression = match &body["output_compression"] {
        Value::Null => 85,
        _ if format == Format::Png => {
            return Err(Refusal::InvalidImageRequest(
                "output_compression",
                "output_compression requires jpeg or webp output",
            ))
        }
        value => value.as_u64().filter(|n| *n <= 100).ok_or(BAD_COMPRESSION)? as u8,
    };
    Ok(Settings { format, size, compression })
}

fn setting(
    body: &Value,
    field: &'static str,
    allowed: &[&'static str],
    message: &'static str,
) -> Result<&'static str, Refusal> {
    match &body[field] {
        Value::Null => Ok("auto"),
        value => allowed
            .iter()
            .copied()
            .find(|&word| value.as_str() == Some(word))
            .ok_or(Refusal::InvalidImageRequest(field, message)),
    }
}

#[derive(Default)]
struct Inputs {
    images: Vec<Image>,
    mask: Option<Image>,
    decoded_bytes: u64,
}

impl Inputs {
    fn check_image(&mut self, bytes: &[u8], param: &'static str) -> Result<(), Refusal> {
        const DECODE_BUDGET: u64 = 128 * 1024 * 1024;
        let size = image_output::attachment_bytes(bytes).map_err(|error| {
            let message = match error {
                image_output::Error::TooLarge => {
                    "the attachment dimensions exceed the 16 megapixel or decoded size limit"
                }
                _ => "the attachment does not have a readable image header",
            };
            Refusal::InvalidImageRequest(param, message)
        })?;
        self.decoded_bytes = self.decoded_bytes.saturating_add(size);
        if self.decoded_bytes > DECODE_BUDGET {
            return Err(Refusal::InvalidImageRequest(
                param,
                "attachments exceed the combined 128 MiB decoded image budget",
            ));
        }
        Ok(())
    }
}

const STREAM_TYPE: Refusal = Refusal::InvalidImageRequest("stream", "stream must be a boolean");

fn form_request(content_type: &str, body: &[u8], limits: &Limits) -> Result<(Value, Inputs), Refusal> {
    let mut fields = multipart::Fields::new(content_type, body)?;
    let mut options = Map::new();
    let mut inputs = Inputs::default();
    let mut count = 0;
    while let Some(field) = fields.next_field()? {
        let name = std::str::from_utf8(field.name).unwrap_or_default();
        match name {
            "image" | "image[]" | "mask" => {
                openai::count_image(&mut count, limits)?;
                if field.bytes.len() > limits.max_image_bytes {
                    return Err(Refusal::ImageTooLarge);
                }
                let image = Image::from_bytes(field.bytes).ok_or(Refusal::ImageType)?;
                inputs.check_image(field.bytes, if name == "mask" { "mask" } else { "image" })?;
                if name == "mask" {
                    if inputs.mask.replace(image).is_some() {
                        return Err(Refusal::InvalidImageRequest("mask", "send at most one mask"));
                    }
                } else {
                    inputs.images.push(image);
                }
            }
            "prompt" | "model" | "n" | "size" | "quality" | "response_format" | "background" | "output_format"
            | "output_compression" | "stream" => {
                let text = std::str::from_utf8(field.bytes)
                    .map_err(|_| Refusal::InvalidImageRequest("body", "multipart text fields must be UTF-8"))?;
                let value = match name {
                    "n" => text.parse::<u64>().map(Value::from).map_err(|_| BAD_COUNT)?,
                    "output_compression" => text.parse::<u64>().map(Value::from).map_err(|_| BAD_COMPRESSION)?,
                    "stream" => text.parse::<bool>().map(Value::from).map_err(|_| STREAM_TYPE)?,
                    _ => Value::from(text),
                };
                if options.insert(name.to_string(), value).is_some() {
                    return Err(Refusal::InvalidImageRequest("body", "multipart text fields may appear only once"));
                }
            }
            _ => {}
        }
    }
    Ok((Value::Object(options), inputs))
}

fn json_edit_inputs(body: &Value, limits: &Limits) -> Result<Inputs, Refusal> {
    let images = body["images"].as_array().ok_or(Refusal::InvalidImageRequest("images", "send an array of images"))?;
    let mut count = 0;
    let mut inputs = Inputs::default();
    for image in images {
        openai::count_image(&mut count, limits)?;
        let url = image["image_url"]
            .as_str()
            .ok_or(Refusal::InvalidImageRequest("images", "each image needs an inline image_url"))?;
        let image = Image::from_url(url, limits)?;
        inputs.check_image(&image.bytes().ok_or(Refusal::BadImage)?, "images")?;
        inputs.images.push(image);
    }
    if !body["mask"].is_null() {
        openai::count_image(&mut count, limits)?;
        let url = body["mask"]["image_url"]
            .as_str()
            .ok_or(Refusal::InvalidImageRequest("mask", "the mask needs an inline image_url"))?;
        let image = Image::from_url(url, limits)?;
        inputs.check_image(&image.bytes().ok_or(Refusal::BadImage)?, "mask")?;
        inputs.mask = Some(image);
    }
    Ok(inputs)
}

const BAD_COUNT: Refusal = Refusal::InvalidImageRequest("n", "n must be a whole number from 1 to 4");

pub fn parse_request(
    operation: Operation,
    content_type: Option<&str>,
    body: &[u8],
    limits: &Limits,
    config: &Config,
) -> Result<(ChatRequest, Reply), Refusal> {
    if config.default_image_model().is_none() {
        return Err(Refusal::ImagesNeedCodex);
    }
    let content_type = content_type.unwrap_or_default();
    let is_form =
        content_type.split(';').next().is_some_and(|ct| ct.trim().eq_ignore_ascii_case("multipart/form-data"));
    let (body, inputs) = match operation {
        Operation::Vary => form_request(content_type, body, limits)?,
        Operation::Edit if is_form => form_request(content_type, body, limits)?,
        Operation::Edit => {
            let body = openai::json_body(body, limits)?;
            let inputs = json_edit_inputs(&body, limits)?;
            (body, inputs)
        }
        Operation::Generate => (openai::json_body(body, limits)?, Inputs::default()),
    };
    match body["stream"] {
        Value::Bool(true) => {
            return Err(Refusal::InvalidImageRequest("stream", "streaming image responses are not supported"))
        }
        Value::Null | Value::Bool(false) => {}
        _ => return Err(STREAM_TYPE),
    }
    let model = model(config, body.get("model"))?;
    let prompt = match operation {
        Operation::Vary => "Create a variation of the attached image, preserving its recognizable subject and style.",
        _ => body["prompt"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or(Refusal::InvalidImageRequest("prompt", "prompt must be a non-empty string"))?,
    };
    match operation {
        Operation::Edit if inputs.images.is_empty() => {
            return Err(Refusal::InvalidImageRequest("image", "send at least one image to edit"));
        }
        Operation::Vary if inputs.images.len() != 1 || inputs.mask.is_some() => {
            return Err(Refusal::InvalidImageRequest("image", "send exactly one image for a variation"));
        }
        _ => {}
    }
    let count = match &body["n"] {
        Value::Null => 1,
        n => n.as_u64().filter(|n| (1..=4).contains(n)).ok_or(BAD_COUNT)? as usize,
    };
    let format = match &body["response_format"] {
        Value::Null => ResponseFormat::Base64,
        Value::String(s) if s == "b64_json" => ResponseFormat::Base64,
        Value::String(s) if s == "url" => ResponseFormat::Url,
        _ => return Err(Refusal::InvalidImageRequest("response_format", "response_format must be b64_json or url")),
    };
    let quality = setting(
        &body,
        "quality",
        &["auto", "low", "medium", "high", "standard", "hd"],
        "quality must be auto, low, medium, high, standard or hd",
    )?;
    let background = setting(
        &body,
        "background",
        &["auto", "opaque", "transparent"],
        "background must be auto, opaque or transparent",
    )?;
    let output = output_settings(&body, background)?;

    let task = match operation {
        Operation::Generate => "Use the user's message as the image prompt.",
        Operation::Edit => "Edit the attached input image or images according to the user's prompt.",
        Operation::Vary => "Use the attached image as the source for a variation.",
    };
    let mut notes = vec![format!("Call the image generation tool (image_gen) exactly once to generate one image. {task} \
        Do no other work and return no text after generating the image. If you cannot generate it, briefly explain why.")];
    if let Some((width, height)) = output.size {
        notes.push(format!(
            "Use a size of {width}x{height} pixels. If the exact size is unavailable, match its aspect ratio."
        ));
    }
    for (field, value) in [("quality", quality), ("background", background)] {
        if value != "auto" {
            notes.push(format!("Use {value} for the image's {field}."));
        }
    }
    let mut content = Content::from(prompt);
    for image in inputs.images {
        content.push_text("\n");
        content.push_image(image);
    }
    if let Some(mask) = inputs.mask {
        notes.push(
            "The last attachment is a mask for the first input image. Transparent areas are where to edit. \
            Preserve opaque areas of that image."
                .to_string(),
        );
        content.push_text("\nMask for the first input image: ");
        content.push_image(mask);
    }
    let messages = vec![Message::User(content)];
    openai::check_conversation(&messages, limits)?;
    Ok((
        ChatRequest { extra_notes: notes, ..ChatRequest::new(model, messages) },
        Reply { count, format, output, quality, background },
    ))
}
