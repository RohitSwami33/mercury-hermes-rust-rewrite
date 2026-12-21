//! Opt-in, non-streaming Chat Completions and model discovery.
use axum::{
    Json, Router,
    extract::{Path as RoutePath, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use mercury_gateway_core::rest::inbound::{
    Adapter, Failure, ImageDataPart, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENT_TOTAL_BYTES,
    MAX_ATTACHMENTS, Service, Submission,
};
use serde_json::{Value, json};
mod request;
#[cfg(test)]
use request::Parsed;
use request::parse_messages;

pub fn adapter() -> Adapter {
    Adapter { routes, rejected }
}
fn rejected(status: StatusCode) -> Response {
    let (kind, code) = if status == StatusCode::UNAUTHORIZED {
        ("authentication_error", "invalid_api_key")
    } else {
        ("permission_error", "permission_denied")
    };
    ApiError::coded(
        status,
        "Full-profile credentials required",
        kind,
        code,
        None,
    )
    .into_response()
}
fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
const SESSION_HEADER: &str = "x-hermes-session-id";

pub(crate) fn routes() -> Router<Service> {
    Router::new()
        .route("/v1/models", get(models))
        .route("/v1/models/{*model_id}", get(model_retrieve))
        .route("/v1/chat/completions", post(chat_completions))
}
/// An OpenAI-shaped error envelope: `{"error":{message,type,param,code}}`.
#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: String,
    err_type: &'static str,
    code: Option<String>,
    param: Option<String>,
}

impl From<Failure> for ApiError {
    fn from(failure: Failure) -> Self {
        let kind = match failure.status {
            StatusCode::FORBIDDEN => "permission_error",
            status if status.is_server_error() => "server_error",
            _ => "invalid_request_error",
        };
        let param = match failure.code.as_str() {
            "model_not_found" => Some("model"),
            "session_not_continuable" | "session_not_found" => Some("session_id"),
            "admission_conflict" => Some("Idempotency-Key"),
            _ => None,
        };
        Self::coded(failure.status, failure.message, kind, &failure.code, param)
    }
}

impl ApiError {
    fn invalid(message: impl Into<String>, param: Option<&str>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
            err_type: "invalid_request_error",
            code: None,
            param: param.map(str::to_owned),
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
        }
    }

    fn into_response(self) -> Response {
        let error = json!({
            "message": self.message,
            "type": self.err_type,
            "param": self.param,
            "code": self.code,
        });

        (
            self.status,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({"error": error})),
        )
            .into_response()
    }
}
fn model_object(model: &str) -> Value {
    json!({
        "id": model,
        "object": "model",
        "created": now(),
        "owned_by": "mercury",
        "permission": [],
        "root": model,
        "parent": null,
        "mercury_capabilities": {
            "chat_completions": true,
            "responses": false,
            "streaming": false,
            "client_tools": false,
            "response_formats": ["text"],
        },
    })
}

async fn models(State(shared): State<Service>) -> Response {
    let model = shared.model();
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
    State(shared): State<Service>,
    RoutePath(requested): RoutePath<String>,
) -> Response {
    let model = shared.model();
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
fn single_header<'a>(
    headers: &'a HeaderMap,
    name: &'static str,
) -> Result<Option<&'a header::HeaderValue>, ApiError> {
    let mut values = headers.get_all(name).iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(ApiError::invalid("Duplicate request header", Some(name)));
    }
    Ok(first)
}

fn continuation_session(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let Some(value) = single_header(headers, SESSION_HEADER)? else {
        return Ok(None);
    };
    let id = value.to_str().ok().map(str::trim).unwrap_or("");
    if id.is_empty()
        || id.len() > 256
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
async fn chat_completions(
    State(shared): State<Service>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    match chat_completions_inner(shared, &headers, body).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

fn completion_body(body: Result<Json<Value>, JsonRejection>) -> Result<Value, ApiError> {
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
    Ok(body)
}

fn completion_request_key(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    // Idempotency-Key makes retries safe: the same key resumes the same
    // adapter session (deterministic request key) and settles under the
    // same submission id, so the admission layer replays the receipt
    // instead of running (and billing) the turn twice.
    let idempotency_key = match single_header(headers, "idempotency-key")? {
        None => None,
        Some(value) => {
            let key = value.to_str().ok().map(str::trim).unwrap_or("");
            if key.is_empty() || key.len() > 128 || !key.bytes().all(|b| b.is_ascii_graphic()) {
                return Err(ApiError::invalid(
                    "Invalid Idempotency-Key",
                    Some("Idempotency-Key"),
                ));
            }
            Some(key.to_owned())
        }
    };
    Ok(idempotency_key)
}

fn submission(
    headers: &HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Submission, ApiError> {
    let body = completion_body(body)?;
    let Some(body) = body.as_object() else {
        return Err(ApiError::invalid(
            "Request body must be a JSON object",
            None,
        ));
    };
    request::validate_completion_options(body)?;

    let requested_model = match body.get("model") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        _ => return Err(ApiError::invalid("'model' must be a string", Some("model"))),
    };
    let Some(messages) = body.get("messages") else {
        return Err(ApiError::invalid(
            "Missing or invalid 'messages' field",
            Some("messages"),
        ));
    };
    let parsed = parse_messages(messages)?;
    Ok(Submission {
        session: continuation_session(headers)?,
        key: completion_request_key(headers)?,
        requested_model,
        prompt: parsed.prompt_text(),
        images: parsed.prompt_images,
        history: parsed.pairs,
    })
}

async fn chat_completions_inner(
    shared: Service,
    headers: &HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ApiError> {
    let input = submission(headers, body)?;
    let created = now();
    let finished = shared.submit(input).await?;
    let completion_id = format!("chatcmpl-{}", finished.id);
    let session_id = finished.session_id;
    let model = finished.model;
    let complete = finished.complete;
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
    if let Some(usage) = finished.usage {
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
mod tests;
