//! OpenAI-compatible HTTP adapter: `GET /v1/models` and non-streaming
//! `POST /v1/chat/completions`, served by the profile listener under the same
//! full-profile credential as the native HTTP routes.
//!
//! First slice, deliberately narrower than the stock API server:
//! - Only the profile's configured model is listed and served.
//! - `stream: true` is refused; there is no SSE writer yet.
//! - `tools` and `tool_choice` requests are refused rather than ignored.
//! - `image_url` parts carrying base64 data URLs are staged as session
//!   attachments under the substrate caps (PNG/JPEG/GIF/WebP only, the
//!   declared type must match the magic bytes); remote URLs and every
//!   other part type are refused, never silently dropped. Image bytes
//!   never reach an error, a log line, or the transcript: stored
//!   attachments carry only name, digest, media type, and size.
//! - System messages are prepended to the submitted prompt, because
//!   background admission has no ephemeral system-prompt channel.
//! - Sampling parameters (`temperature`, `max_tokens`, ...) are accepted and
//!   ignored; generation uses the profile's configured options.
use super::*;
use axum::{
    extract::{DefaultBodyLimit, FromRequestParts, Path as RoutePath, rejection::JsonRejection},
    http::request::Parts,
};

use crate::methods::images::{ImageDataError, ImageDataPart, decode_image_data_url};

/// Transport bound sized for the largest honest request: the base64
/// expansion of `MAX_ATTACHMENT_TOTAL_BYTES` plus prompt/history slack
/// (the `* 2` covers the 4/3 expansion with room to spare). The parser
/// enforces the tighter per-image and per-message caps inside it.
const MAX_BODY: usize = mercury_engine::MAX_ATTACHMENT_TOTAL_BYTES * 2 + MAX_PROMPT_BYTES;
const TURN_TIMEOUT: Duration = Duration::from_secs(600);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const SESSION_HEADER: &str = "x-hermes-session-id";

pub(super) fn routes() -> Router<Arc<Shared>> {
    Router::new()
        .route("/v1/models", get(models))
        .route("/v1/models/{model_id}", get(model_retrieve))
        .route("/v1/chat/completions", post(chat_completions))
        .layer(DefaultBodyLimit::max(MAX_BODY))
}

/// An OpenAI-shaped error envelope: `{"error":{message,type,param,code}}`.
#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: String,
    err_type: &'static str,
    code: Option<String>,
    param: Option<String>,
    extra: Option<Value>,
}

impl ApiError {
    fn invalid(message: impl Into<String>, param: Option<&str>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
            err_type: "invalid_request_error",
            code: None,
            param: param.map(str::to_owned),
            extra: None,
        }
    }

    fn coded(
        status: StatusCode,
        message: impl Into<String>,
        err_type: &'static str,
        code: &str,
        param: Option<&str>,
    ) -> Self {
        Self {
            status,
            message: message.into(),
            err_type,
            code: Some(code.to_owned()),
            param: param.map(str::to_owned),
            extra: None,
        }
    }

    fn server(status: StatusCode, message: impl Into<String>, code: &str) -> Self {
        Self::coded(status, message, "server_error", code, None)
    }

    fn into_response(self) -> Response {
        let mut error = json!({
            "message": self.message,
            "type": self.err_type,
            "param": self.param,
            "code": self.code,
        });
        if let Some(extra) = self.extra {
            error["hermes"] = extra;
        }
        (
            self.status,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({"error": error})),
        )
            .into_response()
    }
}

/// Full-profile HTTP access with OpenAI-shaped rejections. Mirrors the run
/// routes: a Teams member identity never executes unattended profile work.
struct OpenAiAccess(auth::Access);

impl FromRequestParts<Arc<Shared>> for OpenAiAccess {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, shared: &Arc<Shared>) -> Result<Self, Response> {
        let access = auth::Access::from_request_parts(parts, shared)
            .await
            .map_err(|response| {
                let status = response.status();
                let (err_type, code, message) = if status == StatusCode::UNAUTHORIZED {
                    (
                        "authentication_error",
                        "invalid_api_key",
                        "Incorrect API key provided. Send the gateway credential as a Bearer token.",
                    )
                } else {
                    (
                        "permission_error",
                        "permission_denied",
                        "This credential cannot access the OpenAI-compatible routes.",
                    )
                };
                ApiError::coded(status, message, err_type, code, None).into_response()
            })?;
        // Only full-profile admin credentials (loopback owner or deployment
        // token) may run unattended turns; read-only dashboard web sessions
        // stay read-only here too.
        if access.member().is_some() || !access.provider_admin() {
            return Err(ApiError::coded(
                StatusCode::FORBIDDEN,
                "OpenAI-compatible routes require a full-profile credential",
                "permission_error",
                "permission_denied",
                None,
            )
            .into_response());
        }
        if access
            .revoked
            .as_ref()
            .is_some_and(|token| token.is_cancelled())
        {
            return Err(ApiError::coded(
                StatusCode::UNAUTHORIZED,
                "Access revoked",
                "authentication_error",
                "invalid_api_key",
                None,
            )
            .into_response());
        }
        Ok(Self(access))
    }
}

fn configured_model(shared: &Shared) -> String {
    shared.profile_model().config.model
}

fn model_object(model: &str) -> Value {
    json!({
        "id": model,
        "object": "model",
        "created": now() as u64,
        "owned_by": "mercury",
        "permission": [],
        "root": model,
        "parent": null,
    })
}

async fn models(
    OpenAiAccess(_access): OpenAiAccess,
    State(shared): State<Arc<Shared>>,
) -> Response {
    let model = configured_model(&shared);
    let data = if model.is_empty() {
        Vec::new()
    } else {
        vec![model_object(&model)]
    };
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"object": "list", "data": data})),
    )
        .into_response()
}

async fn model_retrieve(
    OpenAiAccess(_access): OpenAiAccess,
    State(shared): State<Arc<Shared>>,
    RoutePath(requested): RoutePath<String>,
) -> Response {
    let model = configured_model(&shared);
    if !model.is_empty() && requested == model {
        (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(model_object(&model)),
        )
            .into_response()
    } else {
        ApiError::coded(
            StatusCode::NOT_FOUND,
            format!("The model '{requested}' does not exist"),
            "invalid_request_error",
            "model_not_found",
            Some("model"),
        )
        .into_response()
    }
}

/// A parsed OpenAI conversation: system texts, completed user/assistant
/// pairs to seed as history, and the final user prompt. Pair images ride
/// along per user turn so seeded history keeps its attachments; the
/// final prompt's images stage onto the submitted turn.
#[derive(Debug)]
struct Parsed {
    system: Option<String>,
    pairs: Vec<(String, Vec<ImageDataPart>, String)>,
    prompt: String,
    prompt_images: Vec<ImageDataPart>,
}

impl Parsed {
    fn prompt_text(&self) -> String {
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
fn image_url_part(part: &Value, index: usize, part_index: usize) -> Result<ImageDataPart, ApiError> {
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
        && !matches!(
            detail.as_str(),
            Some("auto" | "low" | "high" | "original")
        )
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
        ImageDataError::Invalid => {
            ApiError::invalid(error.message(), Some(&url_param))
        }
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
        format!(
            "At most {} image parts per message",
            mercury_engine::MAX_ATTACHMENTS
        ),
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
                        if image_bytes > mercury_engine::MAX_ATTACHMENT_TOTAL_BYTES {
                            return Err(ApiError::coded(
                                StatusCode::PAYLOAD_TOO_LARGE,
                                format!(
                                    "Image parts exceed the {} MiB combined limit",
                                    mercury_engine::MAX_ATTACHMENT_TOTAL_BYTES / (1024 * 1024)
                                ),
                                "invalid_request_error",
                                "image_too_large",
                                Some(&param),
                            ));
                        }
                        images.push(image);
                        if images.len() > mercury_engine::MAX_ATTACHMENTS {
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

fn parse_messages(messages: &Value) -> Result<Parsed, ApiError> {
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
    for (source_index, role, text, images) in &conversation[..conversation.len() - 1] {
        match merged.last_mut() {
            Some((last, joined, joined_images)) if *last == *role => {
                joined.push_str("\n\n");
                joined.push_str(text);
                joined_images.extend(images.iter().cloned());
                let total: usize = joined_images.iter().map(|image| image.data.len()).sum();
                if joined_images.len() > mercury_engine::MAX_ATTACHMENTS {
                    return Err(too_many_images(*source_index));
                }
                if total > mercury_engine::MAX_ATTACHMENT_TOTAL_BYTES {
                    return Err(ApiError::coded(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        format!(
                            "Image parts exceed the {} MiB combined limit",
                            mercury_engine::MAX_ATTACHMENT_TOTAL_BYTES / (1024 * 1024)
                        ),
                        "invalid_request_error",
                        "image_too_large",
                        Some(&format!("messages[{source_index}].content")),
                    ));
                }
            }
            _ => merged.push((role, text.clone(), images.clone())),
        }
    }
    let mut pairs = Vec::new();
    let mut index = 0;
    while index < merged.len() {
        let (role, user, user_images) = &merged[index];
        if *role != "user" {
            return Err(ApiError::invalid(
                "Conversation history must start with a user message",
                Some("messages"),
            ));
        }
        let Some((assistant_role, assistant, _)) = merged.get(index + 1) else {
            return Err(ApiError::invalid(
                "Conversation history must pair every user message with an assistant reply, except the last message",
                Some("messages"),
            ));
        };
        if *assistant_role != "assistant" {
            return Err(ApiError::invalid(
                "Conversation history must alternate user and assistant messages",
                Some("messages"),
            ));
        }
        pairs.push((user.clone(), user_images.clone(), assistant.clone()));
        index += 2;
    }
    Ok(Parsed {
        system: if system.is_empty() {
            None
        } else {
            Some(system.join("\n\n"))
        },
        pairs,
        prompt: prompt.clone(),
        prompt_images: prompt_images.clone(),
    })
}

struct Finished {
    status: String,
    outcome: Option<String>,
    text: String,
    error: Option<String>,
    turn_index: Option<usize>,
}

async fn wait_for_turn(
    shared: &Arc<Shared>,
    session: &Arc<LiveSession>,
    submission_id: &str,
) -> Result<Finished, ApiError> {
    let deadline = Instant::now() + TURN_TIMEOUT;
    loop {
        if shared.shutdown.is_cancelled() {
            return Err(ApiError::server(
                StatusCode::SERVICE_UNAVAILABLE,
                "Gateway is shutting down",
                "gateway_shutting_down",
            ));
        }
        if Instant::now() >= deadline {
            return Err(ApiError::server(
                StatusCode::GATEWAY_TIMEOUT,
                "The agent turn did not complete within the OpenAI adapter time limit",
                "gateway_timeout",
            ));
        }
        {
            let view = lock(&session.view);
            if let Some(receipt) = view
                .authority
                .receipts
                .iter()
                .find(|receipt| receipt.input_id.as_deref() == Some(submission_id))
                && matches!(receipt.status.as_str(), "terminal" | "unknown")
            {
                let turn_text = receipt.turn_index.and_then(|turn| {
                    view.history.turns.get(turn).and_then(|turn| {
                        turn.entries.iter().rev().find_map(|entry| match entry {
                            Entry::Assistant { text, .. } if !text.is_empty() => Some(text.clone()),
                            _ => None,
                        })
                    })
                });
                let result = receipt.result.clone().unwrap_or(Value::Null);
                let text = result["text"]
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned)
                    .or(turn_text)
                    .unwrap_or_default();
                let error = result["error"]
                    .as_str()
                    .or_else(|| result["reason"].as_str())
                    .map(str::to_owned);
                return Ok(Finished {
                    status: receipt.status.clone(),
                    outcome: receipt.outcome.clone(),
                    text,
                    error,
                    turn_index: receipt.turn_index,
                });
            }
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn turn_usage(dir: PathBuf, turn_index: Option<usize>) -> Option<Value> {
    let records = tokio::task::spawn_blocking(move || mercury_engine::usage::read(&dir))
        .await
        .ok()?
        .ok()?;
    let turn = turn_index?;
    let mut prompt_tokens = 0u64;
    let mut completion_tokens = 0u64;
    let mut reported = false;
    for record in records.iter().filter(|record| record.turn == turn) {
        reported = true;
        prompt_tokens = prompt_tokens.saturating_add(record.usage.prompt());
        completion_tokens = completion_tokens.saturating_add(record.usage.output);
    }
    reported.then(|| {
        json!({
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens.saturating_add(completion_tokens),
        })
    })
}

fn rpc_error(error: &RpcError) -> ApiError {
    let reason = error.data["reason"].as_str().unwrap_or("");
    match reason {
        "owner_draining" | "shutdown" => ApiError::server(
            StatusCode::SERVICE_UNAVAILABLE,
            error.message.clone(),
            reason,
        ),
        // Static message: session-open errors can embed library/IO detail.
        "not_found" => ApiError::coded(
            StatusCode::NOT_FOUND,
            "Session not found",
            "invalid_request_error",
            "session_not_found",
            Some("session_id"),
        ),
        "invalid_params" => ApiError::invalid(error.message.clone(), None),
        _ => ApiError::server(
            StatusCode::INTERNAL_SERVER_ERROR,
            "The gateway could not run this request",
            "internal_error",
        ),
    }
}

fn continuation_session(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let Some(value) = headers.get(SESSION_HEADER) else {
        return Ok(None);
    };
    let Some(id) = value
        .to_str()
        .ok()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return Ok(None);
    };
    if id.len() > 256
        || id.chars().any(|c| c.is_control() || c == '/' || c == '\\')
        || id == "."
        || id == ".."
    {
        return Err(ApiError::invalid(
            "Invalid session ID",
            Some("X-Hermes-Session-Id"),
        ));
    }
    Ok(Some(id.to_owned()))
}

/// Stage decoded image parts into the session snapshot store. Capture
/// errors surface as a static server message: they carry paths and IO
/// detail that stay server-side, and never image bytes. The set caps
/// are checked from the decoded sizes before any blob is written, so a
/// refused set leaves no new blob behind.
fn capture_images(dir: &Path, images: &[ImageDataPart]) -> Result<Vec<Attachment>, ApiError> {
    let total = images
        .iter()
        .fold(0usize, |total, image| total.saturating_add(image.data.len()));
    if images.len() > mercury_engine::MAX_ATTACHMENTS
        || images
            .iter()
            .any(|image| image.data.len() > mercury_engine::MAX_ATTACHMENT_BYTES as usize)
        || total > mercury_engine::MAX_ATTACHMENT_TOTAL_BYTES
    {
        return Err(ApiError::invalid(
            "Attached images exceed the attachment limits",
            Some("messages"),
        ));
    }
    let mut attachments = Vec::with_capacity(images.len());
    for image in images {
        attachments.push(
            Attachment::capture_bytes(dir, image.name.clone(), &image.data).map_err(|error| {
                eprintln!("OpenAI adapter: could not stage an image part: {error:#}");
                ApiError::server(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not store the attached image",
                    "internal_error",
                )
            })?,
        );
    }
    Attachment::validate_set(&attachments).map_err(|_| {
        ApiError::invalid(
            "Attached images exceed the attachment limits",
            Some("messages"),
        )
    })?;
    Ok(attachments)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn image_fingerprints(images: &[ImageDataPart]) -> Value {
    json!(images
        .iter()
        .map(|image| json!([image.name, image.media_type, sha256_hex(&image.data)]))
        .collect::<Vec<_>>())
}

/// Bind an Idempotency-Key to the complete request: model, continuation,
/// system text, every seeded pair (text and image digests), and the final
/// prompt with its images. A retry that changes any of these is a
/// different request under the same key and must fail before it mutates
/// the keyed session.
fn request_fingerprint(
    key: &str,
    model: &str,
    continuation: &Option<String>,
    parsed: &Parsed,
) -> String {
    let canonical = json!({
        "key": key,
        "model": model,
        "continuation": continuation,
        "system": parsed.system,
        "pairs": parsed
            .pairs
            .iter()
            .map(|(user, images, assistant)| {
                json!([user, image_fingerprints(images), assistant])
            })
            .collect::<Vec<_>>(),
        "prompt": parsed.prompt,
        "prompt_images": image_fingerprints(&parsed.prompt_images),
    });
    sha256_hex(&serde_json::to_vec(&canonical).unwrap_or_default())
}

fn idempotency_conflict() -> ApiError {
    ApiError::coded(
        StatusCode::CONFLICT,
        "Idempotency-Key was already used with a different request",
        "invalid_request_error",
        "idempotency_conflict",
        Some("Idempotency-Key"),
    )
}

fn seed_history(
    shared: &Arc<Shared>,
    session: &Arc<LiveSession>,
    source_prefix: &str,
    model: &str,
    pairs: &[(String, Vec<ImageDataPart>, String)],
) -> Result<(), ApiError> {
    for (index, (user, user_images, assistant)) in pairs.iter().enumerate() {
        let turn = mercury_engine::Turn {
            attachments: capture_images(&session.dir, user_images)?,
            prompt: user.clone(),
            context: String::new(),
            model: model.to_owned(),
            entries: vec![Entry::Assistant {
                text: assistant.clone(),
                calls: Vec::new(),
                continuation: None,
            }],
            status: Status::Complete,
            message_times: Vec::new(),
        };
        let source = format!("{source_prefix}:{index}");
        match shared.try_publish_background_turn(session, &source, &turn, || Ok(())) {
            Ok(true) => {}
            Ok(false) => {
                return Err(ApiError::server(
                    StatusCode::CONFLICT,
                    "The chat session is busy",
                    "session_busy",
                ));
            }
            Err(error) if error.to_string().contains("Producer identity reused for another result") => {
                // The stable seed identity already published a different
                // payload: the key was reused with a changed history.
                return Err(idempotency_conflict());
            }
            Err(error) => {
                eprintln!("OpenAI adapter: could not seed conversation history: {error:#}");
                return Err(ApiError::server(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not prepare the chat session",
                    "internal_error",
                ));
            }
        }
    }
    Ok(())
}

async fn chat_completions(
    OpenAiAccess(_access): OpenAiAccess,
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    match chat_completions_inner(shared, &headers, body).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn chat_completions_inner(
    shared: Arc<Shared>,
    headers: &HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(body) = body.map_err(|error| match error.status() {
        StatusCode::PAYLOAD_TOO_LARGE => ApiError::coded(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Request body too large.",
            "invalid_request_error",
            "body_too_large",
            None,
        ),
        StatusCode::UNSUPPORTED_MEDIA_TYPE => ApiError::coded(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Send a JSON request body",
            "invalid_request_error",
            "unsupported_media_type",
            None,
        ),
        _ => ApiError::coded(
            StatusCode::BAD_REQUEST,
            "Invalid JSON in request body",
            "invalid_request_error",
            "invalid_json",
            None,
        ),
    })?;
    let Some(body) = body.as_object() else {
        return Err(ApiError::invalid(
            "Request body must be a JSON object",
            None,
        ));
    };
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
    let model = configured_model(&shared);
    if model.is_empty() {
        return Err(ApiError::server(
            StatusCode::SERVICE_UNAVAILABLE,
            "No model is configured for this profile",
            "model_not_configured",
        ));
    }
    match body.get("model") {
        None | Some(Value::Null) => {}
        Some(Value::String(requested)) if requested.is_empty() || requested == &model => {}
        Some(Value::String(requested)) => {
            return Err(ApiError::coded(
                StatusCode::NOT_FOUND,
                format!("The model '{requested}' does not exist"),
                "invalid_request_error",
                "model_not_found",
                Some("model"),
            ));
        }
        Some(_) => {
            return Err(ApiError::invalid("'model' must be a string", Some("model")));
        }
    }
    let Some(messages) = body.get("messages") else {
        return Err(ApiError::invalid(
            "Missing or invalid 'messages' field",
            Some("messages"),
        ));
    };
    let parsed = parse_messages(messages)?;
    let prompt_text = parsed.prompt_text();
    if prompt_text.len() > MAX_PROMPT_BYTES {
        return Err(ApiError::invalid(
            "Message exceeds the prompt limit",
            Some("messages"),
        ));
    }
    let continuation = continuation_session(headers)?;
    // Idempotency-Key makes retries safe: the same key resumes the same
    // adapter session (deterministic request key) and settles under the
    // same submission id, so the admission layer replays the receipt
    // instead of running (and billing) the turn twice.
    let idempotency_key = match headers.get("idempotency-key") {
        None => None,
        Some(value) => {
            let key = value.to_str().ok().map(str::trim).unwrap_or("");
            if key.is_empty()
                || key.len() > 128
                || !key.bytes().all(|b| b.is_ascii_graphic())
            {
                return Err(ApiError::invalid(
                    "Invalid Idempotency-Key",
                    Some("Idempotency-Key"),
                ));
            }
            Some(key.to_owned())
        }
    };
    let request_fingerprint = idempotency_key
        .as_deref()
        .map(|key| request_fingerprint(key, &model, &continuation, &parsed));
    // A keyed retry of a changed request fails here, before the keyed
    // session is opened, seeded, or submitted to: the first request bound
    // the key to its fingerprint in the session settings at creation.
    if continuation.is_none()
        && let (Some(key), Some(fingerprint)) = (&idempotency_key, &request_fingerprint)
    {
        let session_key = format!("openai-chat:idem:{key}");
        if let Some(existing) = shared.library.session_for_request_key(&session_key) {
            let stored = Settings::read(&existing.directory)
                .map_err(|error| {
                    eprintln!("OpenAI adapter: could not read the keyed session: {error:#}");
                    ApiError::server(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not prepare the chat session",
                        "internal_error",
                    )
                })?
                .creation_fingerprint;
            if stored.as_deref().is_some_and(|stored| stored != fingerprint) {
                return Err(idempotency_conflict());
            }
        }
    }
    let completion_id = format!("chatcmpl-{}", &new_id()[..29]);
    let created = now() as u64;
    let (session, session_id) = match &continuation {
        Some(id) => {
            // Continuation is an adapter contract: only sessions this
            // adapter created (settings source "api") may be continued,
            // and never bot or archived ones. Without this gate, any
            // credential holder could inject an unattended turn into a
            // native, bot, or group conversation by guessing its ID.
            let summary = shared.library.session(id).map_err(|_| {
                ApiError::coded(
                    StatusCode::NOT_FOUND,
                    "Session not found",
                    "invalid_request_error",
                    "session_not_found",
                    Some("session_id"),
                )
            })?;
            let own = summary.bot.is_none()
                && !summary.archived
                && Settings::read(&summary.directory)
                    .map(|settings| settings.source == "api")
                    .unwrap_or(false);
            if !own {
                return Err(ApiError::coded(
                    StatusCode::FORBIDDEN,
                    "Session cannot be continued through the OpenAI-compatible routes",
                    "permission_error",
                    "session_not_continuable",
                    Some("session_id"),
                ));
            }
            let session = shared
                .session(id)
                .await
                .map_err(|error| rpc_error(&error))?;
            (session, id.clone())
        }
        None => {
            let settings = Settings {
                source: "api".into(),
                model: Some(model.clone()),
                creation_fingerprint: request_fingerprint.clone(),
                ..Default::default()
            };
            let key = match &idempotency_key {
                Some(key) => format!("openai-chat:idem:{key}"),
                None => format!("openai-chat:{completion_id}"),
            };
            // The initialize closure also runs for an existing keyed
            // session; preserve its settings (and the fingerprint bound
            // at creation) instead of overwriting them on a retry.
            let preserve_existing = idempotency_key.is_some();
            let summary = shared
                .library
                .create_background_session("OpenAI chat", &key, |summary| {
                    if preserve_existing && summary.directory.join("gateway.json").exists() {
                        return Ok(());
                    }
                    settings.save(&summary.directory)
                })
                .map_err(|error| {
                    eprintln!("OpenAI adapter: could not create a chat session: {error:#}");
                    ApiError::server(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not create a chat session",
                        "internal_error",
                    )
                })?;
            let session_id = summary.id;
            let session = shared
                .session(&session_id)
                .await
                .map_err(|error| rpc_error(&error))?;
            // Re-check the binding on the live session before seeding: a
            // concurrent first request may have bound the key after the
            // pre-check above read no existing session. An unbound keyed
            // session (created before this binding existed) binds now.
            if let Some(fingerprint) = &request_fingerprint {
                let mut bound = lock(&session.settings).clone();
                match bound.creation_fingerprint.as_deref() {
                    Some(stored) if stored != fingerprint => {
                        return Err(idempotency_conflict());
                    }
                    Some(_) => {}
                    None => {
                        bound.creation_fingerprint = Some(fingerprint.clone());
                        bound.save(&session.dir).map_err(|error| {
                            eprintln!("OpenAI adapter: could not bind the idempotency key: {error:#}");
                            ApiError::server(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "Could not prepare the chat session",
                                "internal_error",
                            )
                        })?;
                        *lock(&session.settings) = bound;
                    }
                }
            }
            // Seed identities are stable for a keyed request, so a retry
            // during or after inference replays the published seeds
            // instead of appending the history again or hitting the busy
            // fence. Unkeyed requests keep their per-response identity.
            let seed_prefix = match &idempotency_key {
                Some(key) => format!("openai-seed:idem:{key}"),
                None => format!("openai-seed:{completion_id}"),
            };
            seed_history(&shared, &session, &seed_prefix, &model, &parsed.pairs)?;
            (session, session_id)
        }
    };
    let submission_id = match &idempotency_key {
        Some(key) => format!("openai:idem:{key}"),
        None => format!("openai:{completion_id}"),
    };
    // On the continuation path the seeded pairs are already in the
    // session from the request that created it, so only the final
    // prompt's images stage here; on creation they were seeded above.
    let attachments = capture_images(&session.dir, &parsed.prompt_images)?;
    shared
        .submit_background_attachments(
            session.clone(),
            prompt_text,
            attachments,
            submission_id.clone(),
            true,
            false,
        )
        .await
        .map_err(|error| rpc_error(&error))?;
    let finished = wait_for_turn(&shared, &session, &submission_id).await?;
    let complete = finished.status == "terminal" && finished.outcome.as_deref() == Some("complete");
    if !complete && finished.text.is_empty() {
        // Provider/worker error text stays server-side (logged here, not
        // returned): it can carry internal detail clients should not
        // receive (see rpc_error).
        if let Some(error) = finished.error.as_deref().filter(|e| !e.trim().is_empty()) {
            eprintln!("OpenAI adapter: turn did not complete: {error}");
        }
        let message = "Agent run did not produce a response.";
        let mut error = ApiError::server(StatusCode::BAD_GATEWAY, message, "agent_incomplete");
        error.extra = Some(json!({
            "completed": complete,
            "partial": !complete,
            "failed": finished.outcome.as_deref() == Some("error") || finished.status == "unknown",
        }));
        return Err(error);
    }
    let mut completion = json!({
        "id": completion_id,
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": finished.text},
            "finish_reason": if complete { "stop" } else { "length" },
        }],
    });
    if let Some(usage) = turn_usage(session.dir.clone(), finished.turn_index).await {
        completion["usage"] = usage;
    }
    Ok((
        StatusCode::OK,
        [
            (header::CACHE_CONTROL, "no-store"),
            (
                axum::http::HeaderName::from_static("x-hermes-session-id"),
                session_id.as_str(),
            ),
        ],
        Json(completion),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn messages(value: Value) -> Result<Parsed, ApiError> {
        parse_messages(&value)
    }

    #[test]
    fn parses_system_history_and_final_user() {
        let parsed = messages(json!([
            {"role": "system", "content": "Be terse."},
            {"role": "user", "content": "first"},
            {"role": "assistant", "content": "answer one"},
            {"role": "user", "content": "second"},
        ]))
        .unwrap();
        assert_eq!(parsed.system.as_deref(), Some("Be terse."));
        assert_eq!(
            parsed.pairs,
            vec![("first".to_owned(), Vec::new(), "answer one".to_owned())]
        );
        assert_eq!(parsed.prompt_text(), "Be terse.\n\nsecond");
    }

    #[test]
    fn joins_text_parts_and_merges_consecutive_roles() {
        let parsed = messages(json!([
            {"role": "user", "content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]},
            {"role": "user", "content": "c"},
            {"role": "assistant", "content": "reply"},
            {"role": "user", "content": "next"},
        ]))
        .unwrap();
        assert_eq!(
            parsed.pairs,
            vec![("ab\n\nc".to_owned(), Vec::new(), "reply".to_owned())]
        );
        assert_eq!(parsed.prompt, "next");
    }

    #[test]
    fn rejects_missing_or_non_user_tail() {
        for value in [
            json!([]),
            json!([{"role": "system", "content": "only system"}]),
            json!([{"role": "user", "content": "hi"}, {"role": "assistant", "content": "tail"}]),
            json!([{"role": "user", "content": "  "}]),
        ] {
            let error = messages(value).unwrap_err();
            assert_eq!(error.status, StatusCode::BAD_REQUEST);
        }
    }

    #[test]
    fn rejects_unsupported_roles_content_and_tool_history() {
        let tool_role = messages(json!([
            {"role": "tool", "content": "result"},
            {"role": "user", "content": "hi"},
        ]))
        .unwrap_err();
        assert_eq!(tool_role.param.as_deref(), Some("messages[0].role"));

        // A malformed data URL refuses as invalid (never echoed); a
        // remote URL refuses as unsupported instead of being fetched.
        let image = messages(json!([
            {"role": "user", "content": [{"type": "image_url", "image_url": {"url": "data:x"}}]},
        ]))
        .unwrap_err();
        assert_eq!(
            image.param.as_deref(),
            Some("messages[0].content[0].image_url.url")
        );
        assert!(!image.message.contains("data:x"));
        let remote = messages(json!([
            {"role": "user", "content": [{"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}]},
        ]))
        .unwrap_err();
        assert_eq!(remote.code.as_deref(), Some("unsupported_content"));
        assert!(remote.message.contains("data URL"), "{}", remote.message);

        let tool_calls = messages(json!([
            {"role": "assistant", "content": "", "tool_calls": [{"id": "c1"}]},
            {"role": "user", "content": "hi"},
        ]))
        .unwrap_err();
        assert_eq!(tool_calls.code.as_deref(), Some("tool_history_unsupported"));
    }

    #[test]
    fn rejects_unpaired_history() {
        // The seeded history ends with a user message that has no assistant
        // reply; consecutive users merge, so this is not the same as two
        // user messages in a row followed by an answer.
        let error = messages(json!([
            {"role": "user", "content": "one"},
            {"role": "assistant", "content": "answer"},
            {"role": "user", "content": "two"},
            {"role": "user", "content": "three"},
        ]))
        .unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        let leading_assistant = messages(json!([
            {"role": "assistant", "content": "opening"},
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "answer"},
            {"role": "user", "content": "next"},
        ]))
        .unwrap_err();
        assert_eq!(leading_assistant.status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn accepts_valid_image_parts_on_user_messages_only() {
        use base64::Engine as _;
        let png = |width: u32, height: u32| {
            let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
            data.extend_from_slice(&13u32.to_be_bytes());
            data.extend_from_slice(b"IHDR");
            data.extend_from_slice(&width.to_be_bytes());
            data.extend_from_slice(&height.to_be_bytes());
            data
        };
        let url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png(2, 3))
        );
        // Text + image on the final user turn stages one honest part.
        let parsed = messages(json!([
            {"role": "user", "content": [
                {"type": "text", "text": "look"},
                {"type": "image_url", "image_url": {"url": url, "detail": "auto"}},
            ]},
        ]))
        .unwrap();
        assert_eq!(parsed.prompt, "look");
        assert_eq!(parsed.prompt_images.len(), 1);
        assert_eq!(parsed.prompt_images[0].name, "image.png");
        assert_eq!(parsed.prompt_images[0].media_type, "image/png");
        assert_eq!(parsed.prompt_images[0].data, png(2, 3));
        // An image-only final message is a message.
        let parsed = messages(json!([
            {"role": "user", "content": [{"type": "image_url", "image_url": {"url": url}}]},
        ]))
        .unwrap();
        assert!(parsed.prompt.is_empty());
        assert_eq!(parsed.prompt_images.len(), 1);
        // History images seed with their user turn.
        let parsed = messages(json!([
            {"role": "user", "content": [
                {"type": "text", "text": "first"},
                {"type": "image_url", "image_url": {"url": url}},
            ]},
            {"role": "assistant", "content": "answer one"},
            {"role": "user", "content": "next"},
        ]))
        .unwrap();
        assert_eq!(parsed.pairs.len(), 1);
        assert_eq!(parsed.pairs[0].0, "first");
        assert_eq!(parsed.pairs[0].1.len(), 1);
        assert_eq!(parsed.pairs[0].1[0].data, png(2, 3));
        assert!(parsed.prompt_images.is_empty());
        // Images on system/assistant messages refuse, never drop.
        for role in ["system", "assistant"] {
            let error = messages(json!([
                {"role": role, "content": [{"type": "image_url", "image_url": {"url": url}}]},
                {"role": "user", "content": "hi"},
            ]))
            .unwrap_err();
            assert_eq!(error.code.as_deref(), Some("unsupported_content"), "{role}");
        }
    }

    #[test]
    fn refuses_oversize_unsupported_and_mismatched_image_parts() {
        use base64::Engine as _;
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let mut oversize = b"\x89PNG\r\n\x1a\n".to_vec();
        oversize.resize(mercury_engine::MAX_ATTACHMENT_BYTES as usize + 1, 0);
        let oversize_url = format!("data:image/png;base64,{}", encode(&oversize));
        let error = messages(json!([
            {"role": "user", "content": [{"type": "image_url", "image_url": {"url": oversize_url}}]},
        ]))
        .unwrap_err();
        assert_eq!(error.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(error.code.as_deref(), Some("image_too_large"));
        assert!(!error.message.contains(&oversize_url[..64.min(oversize_url.len())]));

        let error = messages(json!([
            {"role": "user", "content": [{"type": "image_url", "image_url": {"url": "data:text/plain;base64,aGVsbG8="}}]},
        ]))
        .unwrap_err();
        assert_eq!(error.code.as_deref(), Some("unsupported_content"));

        // JPEG bytes declared as PNG refuse on the mismatch.
        let jpeg = [0xff, 0xd8, 0xff, 0xe0, 0, 16, 74, 70, 73, 70, 0];
        let url = format!("data:image/png;base64,{}", encode(&jpeg));
        let error = messages(json!([
            {"role": "user", "content": [{"type": "image_url", "image_url": {"url": url}}]},
        ]))
        .unwrap_err();
        assert_eq!(error.code.as_deref(), Some("unsupported_content"));
        assert!(error.message.contains("does not match"), "{}", error.message);

        // More than MAX_ATTACHMENTS parts in one message refuse.
        let tiny = {
            let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
            data.extend_from_slice(&13u32.to_be_bytes());
            data.extend_from_slice(b"IHDR");
            data.extend_from_slice(&1u32.to_be_bytes());
            data.extend_from_slice(&1u32.to_be_bytes());
            format!("data:image/png;base64,{}", encode(&data))
        };
        let part = json!({"type": "image_url", "image_url": {"url": tiny}});
        let parts: Vec<Value> = (0..mercury_engine::MAX_ATTACHMENTS + 1)
            .map(|_| part.clone())
            .collect();
        let error = messages(json!([
            {"role": "user", "content": parts},
        ]))
        .unwrap_err();
        assert_eq!(error.code.as_deref(), Some("too_many_images"));
    }

    #[test]
    fn capture_images_refuses_over_cap_sets_before_writing_blobs() {
        // Regression: capture wrote every blob before `validate_set`
        // refused the set. The caps now run on the decoded sizes first.
        let dir = tempfile::tempdir().unwrap();
        let png = |width: u32, size: usize| {
            let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
            data.extend_from_slice(&13u32.to_be_bytes());
            data.extend_from_slice(b"IHDR");
            data.extend_from_slice(&width.to_be_bytes());
            data.extend_from_slice(&1u32.to_be_bytes());
            data.resize(size.max(data.len()), 0);
            ImageDataPart {
                name: "image.png".into(),
                media_type: "image/png".into(),
                data,
            }
        };
        let oversize = vec![
            png(1, 3 * 1024 * 1024),
            png(2, 3 * 1024 * 1024),
            png(3, 3 * 1024 * 1024),
        ];
        let error = capture_images(dir.path(), &oversize).unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        let blobs = dir.path().join("attachments");
        assert!(
            !blobs.exists() || std::fs::read_dir(&blobs).unwrap().next().is_none(),
            "refused staging wrote a blob"
        );
        // An honest set still captures.
        let staged = capture_images(dir.path(), &oversize[..2]).unwrap();
        assert_eq!(staged.len(), 2);
    }

    #[test]
    fn request_fingerprint_binds_the_complete_request() {
        let base = messages(json!([
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "first"},
            {"role": "assistant", "content": "answer one"},
            {"role": "user", "content": "next"},
        ]))
        .unwrap();
        let fingerprint = |parsed: &Parsed, continuation: Option<String>| {
            request_fingerprint("key-1", "fixture-model", &continuation, parsed)
        };
        assert_eq!(fingerprint(&base, None), fingerprint(&base, None));
        // The key, model, continuation, system, every history pair, and
        // the final prompt all bind: changing any one changes the digest.
        assert_ne!(
            request_fingerprint("key-1", "fixture-model", &None, &base),
            request_fingerprint("key-2", "fixture-model", &None, &base)
        );
        assert_ne!(
            request_fingerprint("key-1", "other-model", &None, &base),
            request_fingerprint("key-1", "fixture-model", &None, &base)
        );
        assert_ne!(
            fingerprint(&base, Some("session-1".into())),
            fingerprint(&base, None)
        );
        for changed in [
            json!([
                {"role": "system", "content": "other system"},
                {"role": "user", "content": "first"},
                {"role": "assistant", "content": "answer one"},
                {"role": "user", "content": "next"},
            ]),
            json!([
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "changed first"},
                {"role": "assistant", "content": "answer one"},
                {"role": "user", "content": "next"},
            ]),
            json!([
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "first"},
                {"role": "assistant", "content": "changed answer"},
                {"role": "user", "content": "next"},
            ]),
            json!([
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "first"},
                {"role": "assistant", "content": "answer one"},
                {"role": "user", "content": "changed next"},
            ]),
        ] {
            let parsed = messages(changed).unwrap();
            assert_ne!(fingerprint(&parsed, None), fingerprint(&base, None));
        }
        // An image part binds by content digest, not by reference.
        let mut with_image = Parsed {
            system: base.system.clone(),
            pairs: base.pairs.clone(),
            prompt: base.prompt.clone(),
            prompt_images: base.prompt_images.clone(),
        };
        with_image.pairs[0].1.push(ImageDataPart {
            name: "image.png".into(),
            media_type: "image/png".into(),
            data: vec![1, 2, 3],
        });
        assert_ne!(fingerprint(&with_image, None), fingerprint(&base, None));
        let mut other_image = Parsed {
            system: with_image.system.clone(),
            pairs: with_image.pairs.clone(),
            prompt: with_image.prompt.clone(),
            prompt_images: with_image.prompt_images.clone(),
        };
        other_image.pairs[0].1[0].data = vec![1, 2, 4];
        assert_ne!(fingerprint(&other_image, None), fingerprint(&with_image, None));
    }

    #[test]
    fn validates_continuation_header() {
        let headers = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(SESSION_HEADER, value.parse().unwrap());
            headers
        };
        assert_eq!(
            continuation_session(&headers("abc123")).unwrap().as_deref(),
            Some("abc123")
        );
        assert_eq!(continuation_session(&HeaderMap::new()).unwrap(), None);
        for bad in ["../escape", "a/b", "a\\b"] {
            let error = continuation_session(&headers(bad)).unwrap_err();
            assert_eq!(error.status, StatusCode::BAD_REQUEST, "{bad}");
        }
    }
}
