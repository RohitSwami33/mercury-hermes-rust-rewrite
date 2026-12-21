use super::*;
use base64::Engine as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImageDataError {
    Invalid,
    RemoteUrl,
    UnsupportedType,
    TypeMismatch,
    TooLarge,
}

impl ImageDataError {
    fn message(self) -> String {
        match self {
            Self::Invalid => "image_url must carry a base64 data URL".into(),
            Self::RemoteUrl => {
                "Remote image URLs are not fetched; send the image as a data URL".into()
            }
            Self::UnsupportedType => "image_url must carry a PNG, JPEG, GIF, or WebP image".into(),
            Self::TypeMismatch => {
                "image_url declared media type does not match its image bytes".into()
            }
            Self::TooLarge => "image_url exceeds the 4 MiB per-image limit".into(),
        }
    }
}

fn decode_image_data_url(url: &str) -> std::result::Result<ImageDataPart, ImageDataError> {
    let text = url.trim();
    let Some(rest) = text
        .get(..5)
        .filter(|head| head.eq_ignore_ascii_case("data:"))
        .map(|_| &text[5..])
    else {
        return Err(if text.contains("://") {
            ImageDataError::RemoteUrl
        } else {
            ImageDataError::Invalid
        });
    };
    let Some((header, payload)) = rest.split_once(',') else {
        return Err(ImageDataError::Invalid);
    };
    let header = header.to_ascii_lowercase();
    let Some(declared) = header.strip_suffix(";base64") else {
        return Err(ImageDataError::Invalid);
    };
    if !declared.starts_with("image/") {
        return Err(ImageDataError::UnsupportedType);
    }
    let cleaned: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
    let cap = MAX_ATTACHMENT_BYTES as usize;
    let padding = cleaned.len() - cleaned.trim_end_matches('=').len();
    if padding > 2 {
        return Err(ImageDataError::Invalid);
    }
    if cleaned.len() > 4 * cap.div_ceil(3) {
        return Err(ImageDataError::TooLarge);
    }
    let data = base64::engine::general_purpose::STANDARD
        .decode(&cleaned)
        .map_err(|_| ImageDataError::Invalid)?;
    if data.is_empty() {
        return Err(ImageDataError::Invalid);
    }
    if data.len() > cap {
        return Err(ImageDataError::TooLarge);
    }
    let media = ImageDataPart::validate(&data).map_err(|_| ImageDataError::UnsupportedType)?;
    if !media.starts_with("image/") {
        return Err(ImageDataError::UnsupportedType);
    }
    if declared != media {
        return Err(ImageDataError::TypeMismatch);
    }
    let ext = match media.as_str() {
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        _ => ".png",
    };
    Ok(ImageDataPart {
        name: format!("image{ext}"),
        media_type: media.to_owned(),
        data,
    })
}

/// A parsed OpenAI conversation: system texts, completed user/assistant
/// pairs to seed as history, and the final user prompt. Pair images ride
/// along per user turn so seeded history keeps its attachments; the
/// final prompt's images stage onto the submitted turn.
#[derive(Debug)]
pub(super) struct Parsed {
    pub(super) system: Option<String>,
    pub(super) pairs: Vec<(String, Vec<ImageDataPart>, String)>,
    pub(super) prompt: String,
    pub(super) prompt_images: Vec<ImageDataPart>,
}

impl Parsed {
    pub(super) fn prompt_text(&self) -> String {
        match &self.system {
            Some(system) if !system.is_empty() => format!("{system}\n\n{}", self.prompt),
            _ => self.prompt.clone(),
        }
    }
}

/// Decode one `image_url` part. Every refusal is static text: the URL
/// and its base64 payload never reach the error. `detail` is accepted
/// (the provider bills the staged image itself) but must be in the
/// OpenAI vocabulary; unknown keys refuse rather than being ignored.
fn image_url_part(
    part: &Value,
    index: usize,
    part_index: usize,
) -> Result<ImageDataPart, ApiError> {
    let param = format!("messages[{index}].content[{part_index}].image_url");
    let url_param = format!("{param}.url");
    let Some(image) = part.get("image_url").filter(|value| value.is_object()) else {
        return Err(ApiError::invalid(
            "image_url parts must carry an image_url object",
            Some(&param),
        ));
    };
    if image
        .as_object()
        .unwrap()
        .keys()
        .any(|key| key != "url" && key != "detail")
    {
        return Err(ApiError::invalid(
            "image_url carries unexpected keys",
            Some(&param),
        ));
    }
    if let Some(detail) = image.get("detail").filter(|detail| !detail.is_null())
        && !matches!(detail.as_str(), Some("auto" | "low" | "high" | "original"))
    {
        return Err(ApiError::invalid(
            "image_url detail must be one of: auto, low, high, original",
            Some(&format!("{param}.detail")),
        ));
    }
    let Some(url) = image.get("url").and_then(Value::as_str) else {
        return Err(ApiError::invalid(
            "image_url parts must carry a url string",
            Some(&url_param),
        ));
    };
    decode_image_data_url(url).map_err(|error| match error {
        ImageDataError::Invalid => ApiError::invalid(error.message(), Some(&url_param)),
        ImageDataError::TooLarge => ApiError::coded(
            StatusCode::PAYLOAD_TOO_LARGE,
            error.message(),
            "invalid_request_error",
            "image_too_large",
            Some(&url_param),
        ),
        ImageDataError::RemoteUrl
        | ImageDataError::UnsupportedType
        | ImageDataError::TypeMismatch => ApiError::coded(
            StatusCode::BAD_REQUEST,
            error.message(),
            "invalid_request_error",
            "unsupported_content",
            Some(&url_param),
        ),
    })
}

fn too_many_images(index: usize) -> ApiError {
    ApiError::coded(
        StatusCode::BAD_REQUEST,
        format!("At most {} image parts per message", MAX_ATTACHMENTS),
        "invalid_request_error",
        "too_many_images",
        Some(&format!("messages[{index}].content")),
    )
}

fn message_content(
    message: &Value,
    index: usize,
    allow_images: bool,
) -> Result<(String, Vec<ImageDataPart>), ApiError> {
    let param = format!("messages[{index}].content");
    if message
        .get("function_call")
        .is_some_and(|call| !call.is_null())
    {
        return Err(ApiError::coded(
            StatusCode::BAD_REQUEST,
            "Function call history is unsupported",
            "invalid_request_error",
            "tool_history_unsupported",
            Some(&format!("messages[{index}].function_call")),
        ));
    }
    if let Some(calls) = message.get("tool_calls")
        && !calls.is_null()
        && calls.as_array().is_none_or(|calls| !calls.is_empty())
    {
        return Err(ApiError::coded(
            StatusCode::BAD_REQUEST,
            "Assistant tool-call history is not supported by this adapter",
            "invalid_request_error",
            "tool_history_unsupported",
            Some(&format!("messages[{index}].tool_calls")),
        ));
    }
    match message.get("content") {
        Some(Value::String(text)) => Ok((text.clone(), Vec::new())),
        Some(Value::Array(parts)) => {
            let mut text = String::new();
            let mut images: Vec<ImageDataPart> = Vec::new();
            let mut image_bytes = 0usize;
            for (part_index, part) in parts.iter().enumerate() {
                match part.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let Some(chunk) = part.get("text").and_then(Value::as_str) else {
                            return Err(ApiError::invalid(
                                "Text content parts must carry a text string",
                                Some(&param),
                            ));
                        };
                        text.push_str(chunk);
                    }
                    Some("image_url") => {
                        if !allow_images {
                            return Err(ApiError::coded(
                                StatusCode::BAD_REQUEST,
                                "Image content parts are only supported on user messages",
                                "invalid_request_error",
                                "unsupported_content",
                                Some(&param),
                            ));
                        }
                        let image = image_url_part(part, index, part_index)?;
                        image_bytes += image.data.len();
                        if image_bytes > MAX_ATTACHMENT_TOTAL_BYTES {
                            return Err(ApiError::coded(
                                StatusCode::PAYLOAD_TOO_LARGE,
                                format!(
                                    "Image parts exceed the {} MiB combined limit",
                                    MAX_ATTACHMENT_TOTAL_BYTES / (1024 * 1024)
                                ),
                                "invalid_request_error",
                                "image_too_large",
                                Some(&param),
                            ));
                        }
                        images.push(image);
                        if images.len() > MAX_ATTACHMENTS {
                            return Err(too_many_images(index));
                        }
                    }
                    _ => {
                        return Err(ApiError::coded(
                            StatusCode::BAD_REQUEST,
                            "Only text and image_url content parts are supported by this adapter",
                            "invalid_request_error",
                            "unsupported_content",
                            Some(&param),
                        ));
                    }
                }
            }
            Ok((text, images))
        }
        _ => Err(ApiError::invalid(
            "Message content must be a string or an array of text parts",
            Some(&param),
        )),
    }
}

pub(super) fn parse_messages(messages: &Value) -> Result<Parsed, ApiError> {
    let Some(messages) = messages.as_array().filter(|messages| !messages.is_empty()) else {
        return Err(ApiError::invalid(
            "Missing or invalid 'messages' field",
            Some("messages"),
        ));
    };
    let mut system: Vec<String> = Vec::new();
    let mut conversation: Vec<(usize, &str, String, Vec<ImageDataPart>)> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .filter(|role| matches!(*role, "system" | "developer" | "user" | "assistant"))
            .ok_or_else(|| {
                ApiError::invalid(
                    "Message role must be one of: system, developer, user, assistant",
                    Some(&format!("messages[{index}].role")),
                )
            })?;
        let (text, images) = message_content(message, index, role == "user")?;
        if matches!(role, "system" | "developer") {
            if !text.trim().is_empty() {
                system.push(text);
            }
        } else {
            conversation.push((index, role, text, images));
        }
    }
    let Some((_, last_role, prompt, prompt_images)) = conversation.last() else {
        return Err(ApiError::invalid(
            "No user message found in messages",
            Some("messages"),
        ));
    };
    if *last_role != "user" {
        return Err(ApiError::invalid(
            "The last message must have role 'user'",
            Some("messages"),
        ));
    }
    if prompt.trim().is_empty() && prompt_images.is_empty() {
        return Err(ApiError::invalid(
            "No user message found in messages",
            Some("messages"),
        ));
    }
    // Seed history as native turns: consecutive same-role messages merge,
    // then the sequence must alternate user/assistant from a user start.
    // Merged user turns keep every image; the per-message caps re-check
    // on the merged turn (parameter points at the later source message).
    let mut merged: Vec<(&str, String, Vec<ImageDataPart>)> = Vec::new();
    for (source_index, role, text, images) in conversation {
        match merged.last_mut() {
            Some((last, joined, joined_images)) if *last == role => {
                joined.push_str("\n\n");
                joined.push_str(&text);
                joined_images.extend(images);
                let total: usize = joined_images.iter().map(|image| image.data.len()).sum();
                if joined_images.len() > MAX_ATTACHMENTS {
                    return Err(too_many_images(source_index));
                }
                if total > MAX_ATTACHMENT_TOTAL_BYTES {
                    return Err(ApiError::coded(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        format!(
                            "Image parts exceed the {} MiB combined limit",
                            MAX_ATTACHMENT_TOTAL_BYTES / (1024 * 1024)
                        ),
                        "invalid_request_error",
                        "image_too_large",
                        Some(&format!("messages[{source_index}].content")),
                    ));
                }
            }
            _ => merged.push((role, text, images)),
        }
    }
    let (_, prompt, prompt_images) = merged.pop().expect("validated final user message");
    let mut pairs = Vec::with_capacity(merged.len() / 2);
    let mut history = merged.into_iter();
    while let Some((role, user, user_images)) = history.next() {
        if role != "user" {
            return Err(ApiError::invalid(
                "Conversation history must start with a user message",
                Some("messages"),
            ));
        }
        let Some((assistant_role, assistant, _)) = history.next() else {
            return Err(ApiError::invalid(
                "Conversation history must pair every user message with an assistant reply, except the last message",
                Some("messages"),
            ));
        };
        if assistant_role != "assistant" {
            return Err(ApiError::invalid(
                "Conversation history must alternate user and assistant messages",
                Some("messages"),
            ));
        }
        pairs.push((user, user_images, assistant));
    }
    Ok(Parsed {
        system: if system.is_empty() {
            None
        } else {
            Some(system.join("\n\n"))
        },
        pairs,
        prompt,
        prompt_images,
    })
}

pub(super) fn validate_completion_options(
    body: &serde_json::Map<String, Value>,
) -> Result<(), ApiError> {
    if let Some(format) = body.get("response_format")
        && !format.is_null()
        && format.get("type").and_then(Value::as_str) != Some("text")
    {
        return Err(ApiError::coded(
            StatusCode::BAD_REQUEST,
            "Only text response_format is supported",
            "invalid_request_error",
            "unsupported_parameter",
            Some("response_format"),
        ));
    }
    let streaming = match body.get("stream") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(stream)) => *stream,
        Some(Value::String(text)) if text.eq_ignore_ascii_case("true") => true,
        Some(Value::String(text)) if text.eq_ignore_ascii_case("false") => false,
        Some(_) => {
            return Err(ApiError::invalid(
                "'stream' must be a boolean",
                Some("stream"),
            ));
        }
    };
    if streaming {
        return Err(ApiError::coded(
            StatusCode::BAD_REQUEST,
            "Streaming is not supported by this gateway's OpenAI adapter yet; send stream=false",
            "invalid_request_error",
            "streaming_unsupported",
            Some("stream"),
        ));
    }
    for name in ["functions", "function_call"] {
        if body.get(name).is_some_and(|value| !value.is_null()) {
            return Err(ApiError::coded(
                StatusCode::BAD_REQUEST,
                "Legacy function calling is unsupported",
                "invalid_request_error",
                "tools_unsupported",
                Some(name),
            ));
        }
    }
    let tools_present = body.get("tools").is_some_and(|tools| {
        !tools.is_null() && tools.as_array().is_none_or(|tools| !tools.is_empty())
    });
    if tools_present
        || body
            .get("tool_choice")
            .is_some_and(|choice| !choice.is_null())
    {
        return Err(ApiError::coded(
            StatusCode::BAD_REQUEST,
            "Client-provided tools are not supported by this adapter yet",
            "invalid_request_error",
            "tools_unsupported",
            Some("tools"),
        ));
    }
    if let Some(n) = body.get("n")
        && !n.is_null()
        && n.as_u64() != Some(1)
    {
        return Err(ApiError::coded(
            StatusCode::BAD_REQUEST,
            "Only n=1 is supported by this adapter",
            "invalid_request_error",
            "unsupported_parameter",
            Some("n"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
