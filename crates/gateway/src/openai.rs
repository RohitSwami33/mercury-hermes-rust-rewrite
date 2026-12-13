//! OpenAI-compatible HTTP adapter: `GET /v1/models` and
//! `POST /v1/chat/completions` (non-streaming JSON, or `stream: true`
//! answered with final-chunk SSE), served by the profile listener under the
//! same full-profile credential as the native HTTP routes.
//!
//! First slice, deliberately narrower than the stock API server:
//! - Only the profile's configured model is listed and served.
//! - With `stream: true`, the turn still runs to completion first; only on
//!   success is the reply sent as SSE, in one content chunk carrying the
//!   full text rather than token-by-token. Every error keeps the JSON
//!   envelope and its status, sent before any SSE byte.
//! - `tools` and `tool_choice` requests are refused rather than ignored.
//! - System messages are prepended to the submitted prompt, because
//!   background admission has no ephemeral system-prompt channel.
//! - Sampling parameters (`temperature`, `max_tokens`, ...) are accepted and
//!   ignored; generation uses the profile's configured options.
use super::*;
use axum::{
    extract::{DefaultBodyLimit, FromRequestParts, Path as RoutePath, rejection::JsonRejection},
    http::request::Parts,
};

const MAX_BODY: usize = 1024 * 1024;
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
/// pairs to seed as history, and the final user prompt.
#[derive(Debug)]
struct Parsed {
    system: Option<String>,
    pairs: Vec<(String, String)>,
    prompt: String,
}

impl Parsed {
    fn prompt_text(&self) -> String {
        match &self.system {
            Some(system) if !system.is_empty() => format!("{system}\n\n{}", self.prompt),
            _ => self.prompt.clone(),
        }
    }
}

fn message_text(message: &Value, index: usize) -> Result<String, ApiError> {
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
        Some(Value::String(text)) => Ok(text.clone()),
        Some(Value::Array(parts)) => {
            let mut text = String::new();
            for part in parts {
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
                    _ => {
                        return Err(ApiError::coded(
                            StatusCode::BAD_REQUEST,
                            "Only text content parts are supported by this adapter",
                            "invalid_request_error",
                            "unsupported_content",
                            Some(&param),
                        ));
                    }
                }
            }
            Ok(text)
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
    let mut conversation: Vec<(&str, String)> = Vec::new();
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
        let text = message_text(message, index)?;
        if matches!(role, "system" | "developer") {
            if !text.trim().is_empty() {
                system.push(text);
            }
        } else {
            conversation.push((role, text));
        }
    }
    let Some((last_role, prompt)) = conversation.last() else {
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
    if prompt.trim().is_empty() {
        return Err(ApiError::invalid(
            "No user message found in messages",
            Some("messages"),
        ));
    }
    // Seed history as native turns: consecutive same-role messages merge,
    // then the sequence must alternate user/assistant from a user start.
    let mut merged: Vec<(&str, String)> = Vec::new();
    for (role, text) in &conversation[..conversation.len() - 1] {
        match merged.last_mut() {
            Some((last, joined)) if *last == *role => {
                joined.push_str("\n\n");
                joined.push_str(text);
            }
            _ => merged.push((role, text.clone())),
        }
    }
    let mut pairs = Vec::new();
    let mut index = 0;
    while index < merged.len() {
        let (role, user) = &merged[index];
        if *role != "user" {
            return Err(ApiError::invalid(
                "Conversation history must start with a user message",
                Some("messages"),
            ));
        }
        let Some((assistant_role, assistant)) = merged.get(index + 1) else {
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
        pairs.push((user.clone(), assistant.clone()));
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

/// Whether the request asked to stream. Accepts a JSON boolean or the
/// strings `"true"`/`"false"`; anything else is refused as before.
fn parse_stream(body: &serde_json::Map<String, Value>) -> Result<bool, ApiError> {
    match body.get("stream") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(stream)) => Ok(*stream),
        Some(Value::String(text)) if text.eq_ignore_ascii_case("true") => Ok(true),
        Some(Value::String(text)) if text.eq_ignore_ascii_case("false") => Ok(false),
        Some(_) => Err(ApiError::invalid("'stream' must be a boolean", Some("stream"))),
    }
}

/// Whether the request asked for the trailing usage chunk
/// (`stream_options.include_usage == true`). Anything other than a JSON
/// boolean `true` counts as not requested.
fn stream_include_usage(body: &serde_json::Map<String, Value>) -> bool {
    body.get("stream_options")
        .and_then(|options| options.get("include_usage"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The SSE body for a settled turn, in final-chunk form: a role chunk,
/// one content chunk carrying the full reply (not token-by-token), an
/// optional usage chunk, then `data: [DONE]`.
fn stream_body(
    id: &str,
    created: u64,
    model: &str,
    text: &str,
    finish_reason: &str,
    usage: Option<&Value>,
    include_usage: bool,
) -> String {
    fn chunk(id: &str, created: u64, model: &str, choices: Value) -> Value {
        json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": choices,
        })
    }
    let mut body = String::new();
    let mut push = |value: &Value| {
        body.push_str("data: ");
        body.push_str(&serde_json::to_string(value).expect("chunk serializes"));
        body.push_str("\n\n");
    };
    push(&chunk(
        id,
        created,
        model,
        json!([{
            "index": 0,
            "delta": {"role": "assistant"},
            "finish_reason": null,
        }]),
    ));
    push(&chunk(
        id,
        created,
        model,
        json!([{
            "index": 0,
            "delta": {"content": text},
            "finish_reason": finish_reason,
        }]),
    ));
    if include_usage {
        if let Some(usage) = usage {
            let mut usage_chunk = chunk(id, created, model, json!([]));
            usage_chunk["usage"] = usage.clone();
            push(&usage_chunk);
        }
    }
    body.push_str("data: [DONE]\n\n");
    body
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

fn idempotency_conflict() -> ApiError {
    ApiError::coded(
        StatusCode::CONFLICT,
        "Idempotency-Key was already used for a different request",
        "invalid_request_error",
        "idempotency_key_reused",
        Some("Idempotency-Key"),
    )
}

/// The complete request an idempotent submission is already bound to, when
/// its submission receipt exists: the seeded pairs (rebuilt from the
/// published seed turns), the submitted prompt text, and the model. A retry
/// whose key is bound to a different complete request fails before any
/// seeding, so the transcript is never mutated by the mismatch.
fn bound_idempotent_request(
    session: &LiveSession,
    submission_id: &str,
    seed_identity: &str,
) -> Option<(Vec<(String, String)>, String, String)> {
    let view = lock(&session.view);
    let submission = view
        .authority
        .receipts
        .iter()
        .find(|receipt| receipt.input_id.as_deref() == Some(submission_id))?;
    let prefix = format!("producer-result:openai-seed:{seed_identity}:");
    let mut seeds: Vec<(usize, String, String)> = Vec::new();
    for receipt in &view.authority.receipts {
        let Some(source) = receipt.input_id.as_deref() else {
            continue;
        };
        let Some(index) = source
            .strip_prefix(&prefix)
            .and_then(|index| index.parse::<usize>().ok())
        else {
            continue;
        };
        let turn = receipt
            .turn_index
            .and_then(|turn| view.history.turns.get(turn));
        let (user, assistant) = match turn {
            Some(turn) => (
                turn.prompt.clone(),
                turn.entries
                    .iter()
                    .find_map(|entry| match entry {
                        Entry::Assistant { text, .. } => Some(text.clone()),
                        _ => None,
                    })
                    .unwrap_or_default(),
            ),
            None => (String::new(), String::new()),
        };
        seeds.push((index, user, assistant));
    }
    seeds.sort_by_key(|(index, _, _)| *index);
    Some((
        seeds
            .into_iter()
            .map(|(_, user, assistant)| (user, assistant))
            .collect(),
        submission.text.clone(),
        submission.model.clone(),
    ))
}

fn seed_history(
    shared: &Arc<Shared>,
    session: &Arc<LiveSession>,
    seed_identity: &str,
    model: &str,
    pairs: &[(String, String)],
) -> Result<(), ApiError> {
    for (index, (user, assistant)) in pairs.iter().enumerate() {
        let turn = mercury_engine::Turn {
            attachments: Vec::new(),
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
        let source = format!("openai-seed:{seed_identity}:{index}");
        match shared.try_publish_background_turn(session, &source, &turn, || Ok(())) {
            Ok(true) => {}
            Ok(false) => {
                return Err(ApiError::server(
                    StatusCode::CONFLICT,
                    "The chat session is busy",
                    "session_busy",
                ));
            }
            Err(error) => {
                // A stable seed identity reused for a different turn means
                // the idempotency key is bound to another request (seeded
                // before its submission settled): fail as a conflict and
                // publish nothing further.
                if error.to_string().contains("Producer identity reused") {
                    return Err(idempotency_conflict());
                }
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
    let streaming = parse_stream(body)?;
    let include_usage = stream_include_usage(body);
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
    // instead of running (and billing) the turn twice. The key is bound
    // to the complete request (seeded history, prompt, model): reusing it
    // for a different request is a conflict, never a mutation.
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
    let completion_id = format!("chatcmpl-{}", &new_id()[..29]);
    let created = now() as u64;
    // The submission id is derived before routing so the keyed-session path
    // can check what the key is already bound to (see
    // `bound_idempotent_request`) before seeding anything.
    let submission_id = match &idempotency_key {
        Some(key) => format!("openai:idem:{key}"),
        None => format!("openai:{completion_id}"),
    };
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
                ..Default::default()
            };
            let key = match &idempotency_key {
                Some(key) => format!("openai-chat:idem:{key}"),
                None => format!("openai-chat:{completion_id}"),
            };
            let summary = shared
                .library
                .create_background_session("OpenAI chat", &key, |summary| {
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
            // Stable seed publication identities for a keyed retry: derived
            // from the key, never from this call's fresh completion id, so
            // `try_publish_background_turn` deduplicates the seeded pairs
            // instead of appending them again after the answer (and a retry
            // during generation finds them committed instead of busy).
            // The key is bound to the complete request: if its submission
            // already exists for different seeded history, prompt, or
            // model, fail before seeding so nothing mutates.
            let seed_identity = match &idempotency_key {
                Some(key) => format!("idem:{key}"),
                None => completion_id.clone(),
            };
            if idempotency_key.is_some()
                && let Some((bound_pairs, bound_text, bound_model)) =
                    bound_idempotent_request(&session, &submission_id, &seed_identity)
                && (bound_pairs != parsed.pairs
                    || bound_text != prompt_text
                    || bound_model != model)
            {
                return Err(idempotency_conflict());
            }
            seed_history(&shared, &session, &seed_identity, &model, &parsed.pairs)?;
            (session, session_id)
        }
    };
    shared
        .submit_background(
            session.clone(),
            prompt_text,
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
    let finish_reason = if complete { "stop" } else { "length" };
    let usage = turn_usage(session.dir.clone(), finished.turn_index).await;
    if streaming {
        // The turn has settled and every error above kept its JSON
        // mapping, so no SSE byte precedes an error. The reply is
        // complete here, so it goes out as one content chunk in
        // final-chunk SSE form rather than token-by-token.
        let body = stream_body(
            &completion_id,
            created,
            &model,
            &finished.text,
            finish_reason,
            usage.as_ref(),
            include_usage,
        );
        return Ok((
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "text/event-stream"),
                (header::CACHE_CONTROL, "no-store"),
                (
                    axum::http::HeaderName::from_static("x-hermes-session-id"),
                    session_id.as_str(),
                ),
            ],
            axum::body::Body::from(body),
        )
            .into_response());
    }
    let mut completion = json!({
        "id": completion_id,
        "object": "chat.completion",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": finished.text},
            "finish_reason": finish_reason,
        }],
    });
    if let Some(usage) = usage {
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
            vec![("first".to_owned(), "answer one".to_owned())]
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
            vec![("ab\n\nc".to_owned(), "reply".to_owned())]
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

        let image = messages(json!([
            {"role": "user", "content": [{"type": "image_url", "image_url": {"url": "data:x"}}]},
        ]))
        .unwrap_err();
        assert_eq!(image.code.as_deref(), Some("unsupported_content"));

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

    #[test]
    fn stream_flag_accepts_bools_and_true_false_strings() {
        let parse = |value: Value| parse_stream(value.as_object().unwrap());
        assert!(parse(json!({"stream": true})).unwrap());
        assert!(parse(json!({"stream": "true"})).unwrap());
        assert!(parse(json!({"stream": "TRUE"})).unwrap());
        assert!(!parse(json!({"stream": false})).unwrap());
        assert!(!parse(json!({"stream": "false"})).unwrap());
        assert!(!parse(json!({"stream": "False"})).unwrap());
        assert!(!parse(json!({})).unwrap());
        assert!(!parse(json!({"stream": null})).unwrap());
        for bad in [json!({"stream": 1}), json!({"stream": "yes"}), json!({"stream": {}})] {
            let error = parse(bad).unwrap_err();
            assert_eq!(error.status, StatusCode::BAD_REQUEST);
            assert_eq!(error.param.as_deref(), Some("stream"));
        }
    }

    #[test]
    fn stream_usage_flag_requires_boolean_true() {
        let wants = |value: Value| stream_include_usage(value.as_object().unwrap());
        assert!(wants(json!({"stream_options": {"include_usage": true}})));
        assert!(!wants(json!({"stream_options": {"include_usage": false}})));
        assert!(!wants(json!({"stream_options": {"include_usage": "true"}})));
        assert!(!wants(json!({"stream_options": {"include_usage": 1}})));
        assert!(!wants(json!({"stream_options": {}})));
        assert!(!wants(json!({"stream_options": true})));
        assert!(!wants(json!({})));
    }

    #[test]
    fn stream_body_is_role_then_content_then_done() {
        fn data_lines(body: &str) -> Vec<&str> {
            body.lines().filter(|line| !line.is_empty()).collect()
        }
        fn chunk_of(line: &str) -> Value {
            serde_json::from_str(line.strip_prefix("data: ").unwrap()).unwrap()
        }
        let usage = json!({"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5});
        let body = stream_body("chatcmpl-test", 42, "model-x", "hello", "stop", Some(&usage), true);
        let lines = data_lines(&body);
        assert_eq!(lines.len(), 4, "{body}");
        assert_eq!(lines[3], "data: [DONE]");
        let chunks: Vec<Value> = lines[..3].iter().map(|line| chunk_of(line)).collect();
        for chunk in &chunks {
            assert_eq!(chunk["id"], "chatcmpl-test");
            assert_eq!(chunk["object"], "chat.completion.chunk");
            assert_eq!(chunk["created"], 42);
            assert_eq!(chunk["model"], "model-x");
        }
        assert_eq!(chunks[0]["choices"][0]["index"], 0);
        assert_eq!(chunks[0]["choices"][0]["delta"]["role"], "assistant");
        assert_eq!(chunks[0]["choices"][0]["finish_reason"], Value::Null);
        assert_eq!(chunks[1]["choices"][0]["index"], 0);
        assert_eq!(chunks[1]["choices"][0]["delta"]["content"], "hello");
        assert_eq!(chunks[1]["choices"][0]["finish_reason"], "stop");
        assert_eq!(chunks[2]["choices"], json!([]));
        assert_eq!(chunks[2]["usage"], usage);

        // The usage chunk needs both the request flag and reported usage;
        // the mapped finish reason passes through either way.
        let no_flag = stream_body("chatcmpl-test", 42, "model-x", "hello", "length", Some(&usage), false);
        let lines = data_lines(&no_flag);
        assert_eq!(lines.len(), 3, "{no_flag}");
        assert_eq!(chunk_of(lines[1])["choices"][0]["finish_reason"], "length");
        let no_usage = stream_body("chatcmpl-test", 42, "model-x", "hello", "stop", None, true);
        assert_eq!(data_lines(&no_usage).len(), 3, "{no_usage}");
        assert!(!no_usage.contains("usage"), "{no_usage}");
    }
}
