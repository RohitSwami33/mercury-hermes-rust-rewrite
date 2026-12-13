use axum::{Json, Router, http::header, response::Response, routing::post};
use mercury_engine::Config;
use mercury_gateway::{Gateway, GatewayConfig, RunningGateway};
use mercury_library::Library;
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tempfile::TempDir;
use tokio::task::JoinHandle;

const MODEL: &str = "openai-fixture-model";
const REPLY: &str = "Fixture reply.";

struct Provider {
    address: SocketAddr,
    requests: Arc<AtomicUsize>,
    bodies: Arc<Mutex<Vec<Value>>>,
    /// Requests whose messages carry `hold-sentinel` wait for a permit, so
    /// a test can hold generation open while a retry arrives.
    release: Arc<tokio::sync::Semaphore>,
    task: JoinHandle<()>,
}

impl Provider {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let observed_requests = Arc::clone(&requests);
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let observed_bodies = Arc::clone(&bodies);
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let observed_release = Arc::clone(&release);
        let task = tokio::spawn(async move {
            async fn complete(
                axum::extract::State((requests, bodies, release)): axum::extract::State<(
                    Arc<AtomicUsize>,
                    Arc<Mutex<Vec<Value>>>,
                    Arc<tokio::sync::Semaphore>,
                )>,
                Json(request): Json<Value>,
            ) -> Response {
                requests.fetch_add(1, Ordering::Relaxed);
                bodies.lock().unwrap().push(request.clone());
                let joined = request["messages"]
                    .as_array()
                    .map(|messages| {
                        messages
                            .iter()
                            .filter_map(|message| message["content"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                if joined.contains("hold-sentinel") {
                    let _permit = release.acquire().await.unwrap();
                }
                let mut body = format!(
                    "data: {}\n\n",
                    json!({
                        "choices": [{
                            "index": 0,
                            "delta": {"content": REPLY},
                            "finish_reason": "stop",
                        }]
                    })
                );
                if !joined.contains("no-usage-sentinel") {
                    body.push_str(&format!(
                        "data: {}\n\n",
                        json!({
                            "choices": [],
                            "usage": {
                                "prompt_tokens": 11,
                                "completion_tokens": 5,
                                "total_tokens": 16,
                            },
                        })
                    ));
                }
                body.push_str("data: [DONE]\n\n");
                axum::response::Response::builder()
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(axum::body::Body::from(body))
                    .unwrap()
            }

            axum::serve(
                listener,
                Router::new()
                    .route("/v1/chat/completions", post(complete))
                    .with_state((observed_requests, observed_bodies, observed_release)),
            )
            .await
            .unwrap();
        });
        Self {
            address,
            requests,
            bodies,
            release,
            task,
        }
    }

    fn config(&self) -> Config {
        Config {
            base_url: format!("http://{}/v1", self.address),
            model: MODEL.into(),
            api_key: String::new(),
            ..Default::default()
        }
    }

    fn provider_messages(&self) -> String {
        let bodies = self.bodies.lock().unwrap();
        bodies
            .last()
            .and_then(|body| body["messages"].as_array())
            .map(|messages| {
                messages
                    .iter()
                    .filter_map(|message| message["content"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n---\n")
            })
            .unwrap_or_default()
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn http() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

async fn launch(home: &std::path::Path, provider: &Provider) -> RunningGateway {
    Gateway::start(GatewayConfig::new(home, provider.config()))
        .await
        .unwrap()
}

fn assert_openai_error(body: &Value, err_type: &str) {
    assert_eq!(body["error"]["type"], err_type, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty()),
        "{body}"
    );
    assert!(body["error"].get("code").is_some(), "{body}");
    assert!(body["error"].get("param").is_some(), "{body}");
}

/// The JSON chunks of an SSE body, in wire order, `[DONE]` excluded.
fn sse_chunks(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).expect("SSE chunk is JSON"))
        .collect()
}

fn last_sse_line(text: &str) -> &str {
    text.lines()
        .filter(|line| !line.is_empty())
        .last()
        .unwrap_or_default()
}

#[tokio::test]
async fn models_list_and_retrieve_require_the_gateway_credential() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let client = http();

    let listed = client
        .get(format!("{}/v1/models", gateway.http_url()))
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), reqwest::StatusCode::OK);
    let listed: Value = listed.json().await.unwrap();
    assert_eq!(listed["object"], "list");
    let models = listed["data"].as_array().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["id"], MODEL);
    assert_eq!(models[0]["object"], "model");
    assert_eq!(models[0]["owned_by"], "mercury");
    assert_eq!(models[0]["root"], MODEL);
    assert_eq!(models[0]["parent"], Value::Null);
    assert!(
        models[0]["created"]
            .as_u64()
            .is_some_and(|created| created > 0)
    );

    let retrieved = client
        .get(format!("{}/v1/models/{MODEL}", gateway.http_url()))
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap();
    assert_eq!(retrieved.status(), reqwest::StatusCode::OK);
    assert_eq!(retrieved.json::<Value>().await.unwrap()["id"], MODEL);

    let missing = client
        .get(format!("{}/v1/models/no-such-model", gateway.http_url()))
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
    let missing: Value = missing.json().await.unwrap();
    assert_openai_error(&missing, "invalid_request_error");
    assert_eq!(missing["error"]["code"], "model_not_found");

    for request in [
        client.get(format!("{}/v1/models", gateway.http_url())),
        client
            .get(format!("{}/v1/models", gateway.http_url()))
            .bearer_auth("not-the-token"),
        client
            .post(format!("{}/v1/chat/completions", gateway.http_url()))
            .json(&json!({"messages": [{"role": "user", "content": "hi"}]})),
    ] {
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
        let body: Value = response.json().await.unwrap();
        assert_openai_error(&body, "authentication_error");
        assert_eq!(body["error"]["code"], "invalid_api_key");
    }
    assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn chat_completions_runs_one_unattended_turn_with_usage() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let client = http();

    let response = client
        .post(format!("{}/v1/chat/completions", gateway.http_url()))
        .bearer_auth(gateway.token())
        .json(&json!({
            "model": MODEL,
            "messages": [
                {"role": "system", "content": "system-sentinel"},
                {"role": "user", "content": "first question"},
                {"role": "assistant", "content": "first answer-sentinel"},
                {"role": "user", "content": "second question"},
            ],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let session_header = response
        .headers()
        .get("x-hermes-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    assert!(session_header.is_some_and(|id| !id.is_empty()));
    let completion: Value = response.json().await.unwrap();
    assert_eq!(completion["object"], "chat.completion");
    assert!(
        completion["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("chatcmpl-"))
    );
    assert_eq!(completion["model"], MODEL);
    assert_eq!(completion["choices"][0]["message"]["role"], "assistant");
    assert_eq!(completion["choices"][0]["message"]["content"], REPLY);
    assert_eq!(completion["choices"][0]["finish_reason"], "stop");
    assert_eq!(completion["usage"]["prompt_tokens"], 11);
    assert_eq!(completion["usage"]["completion_tokens"], 5);
    assert_eq!(completion["usage"]["total_tokens"], 16);
    assert!(provider.requests.load(Ordering::Relaxed) >= 1);

    // The seeded first exchange and the prepended system text reached the
    // provider as conversation history and prompt respectively.
    let seen = provider.provider_messages();
    assert!(
        seen.contains("first answer-sentinel"),
        "provider saw:\n{seen}"
    );
    assert!(seen.contains("system-sentinel"), "provider saw:\n{seen}");
    assert!(seen.contains("second question"), "provider saw:\n{seen}");

    // Without a usage report from the provider, usage is omitted, not zeroed.
    let no_usage = client
        .post(format!("{}/v1/chat/completions", gateway.http_url()))
        .bearer_auth(gateway.token())
        .json(&json!({
            "messages": [{"role": "user", "content": "no-usage-sentinel please"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(no_usage.status(), reqwest::StatusCode::OK);
    let completion: Value = no_usage.json().await.unwrap();
    assert_eq!(completion["choices"][0]["message"]["content"], REPLY);
    assert!(completion.get("usage").is_none(), "{completion}");

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn chat_completions_rejects_bad_requests_without_calling_the_provider() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let client = http();
    let url = format!("{}/v1/chat/completions", gateway.http_url());

    // Malformed JSON.
    let response = client
        .post(&url)
        .bearer_auth(gateway.token())
        .header("content-type", "application/json")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.unwrap();
    assert_openai_error(&body, "invalid_request_error");
    assert_eq!(body["error"]["code"], "invalid_json");

    let cases: Vec<(Value, reqwest::StatusCode, &str)> = vec![
        (
            json!({"messages": []}),
            reqwest::StatusCode::BAD_REQUEST,
            "messages",
        ),
        (
            json!({"messages": [{"role": "assistant", "content": "tail"}]}),
            reqwest::StatusCode::BAD_REQUEST,
            "messages",
        ),
        (
            json!({"model": "other-model", "messages": [{"role": "user", "content": "hi"}]}),
            reqwest::StatusCode::NOT_FOUND,
            "model",
        ),
        (
            json!({
                "tools": [{"type": "function", "function": {"name": "f"}}],
                "messages": [{"role": "user", "content": "hi"}],
            }),
            reqwest::StatusCode::BAD_REQUEST,
            "tools",
        ),
    ];
    for (payload, status, param) in cases {
        let response = client
            .post(&url)
            .bearer_auth(gateway.token())
            .json(&payload)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{payload}");
        let body: Value = response.json().await.unwrap();
        assert_openai_error(&body, "invalid_request_error");
        assert_eq!(body["error"]["param"], param, "{body}");
    }
    assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn chat_completions_stream_answers_with_final_chunk_sse() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let client = http();
    let url = format!("{}/v1/chat/completions", gateway.http_url());
    let chat = |payload: Value| {
        client
            .post(&url)
            .bearer_auth(gateway.token())
            .json(&payload)
    };

    // stream:true runs the same turn first, then answers in final-chunk
    // SSE form: a role chunk, one content chunk with the full reply, and
    // data: [DONE]. No usage chunk without include_usage.
    let response = chat(json!({
        "model": MODEL,
        "stream": true,
        "messages": [{"role": "user", "content": "stream please"}],
    }))
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(
        content_type.starts_with("text/event-stream"),
        "{content_type}"
    );
    assert!(
        response
            .headers()
            .get("x-hermes-session-id")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|id| !id.is_empty())
    );
    let text = response.text().await.unwrap();
    assert_eq!(last_sse_line(&text), "data: [DONE]", "{text}");
    let chunks = sse_chunks(&text);
    assert_eq!(chunks.len(), 2, "{text}");
    for chunk in &chunks {
        assert_eq!(chunk["object"], "chat.completion.chunk", "{chunk}");
        assert_eq!(chunk["model"], MODEL, "{chunk}");
        assert!(
            chunk["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("chatcmpl-")),
            "{chunk}"
        );
        assert!(
            chunk["created"].as_u64().is_some_and(|created| created > 0),
            "{chunk}"
        );
        assert!(chunk.get("usage").is_none(), "{chunk}");
    }
    assert_eq!(chunks[0]["id"], chunks[1]["id"], "{text}");
    assert_eq!(chunks[0]["choices"][0]["index"], 0);
    assert_eq!(chunks[0]["choices"][0]["delta"]["role"], "assistant");
    assert_eq!(
        chunks[0]["choices"][0]["finish_reason"],
        Value::Null,
        "{text}"
    );
    assert_eq!(chunks[1]["choices"][0]["index"], 0);
    assert_eq!(chunks[1]["choices"][0]["delta"]["content"], REPLY);
    assert_eq!(chunks[1]["choices"][0]["finish_reason"], "stop");

    // The "true" string form streams too, and include_usage adds the
    // trailing usage chunk with empty choices.
    let response = chat(json!({
        "stream": "true",
        "stream_options": {"include_usage": true},
        "messages": [{"role": "user", "content": "stream with usage please"}],
    }))
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let text = response.text().await.unwrap();
    assert_eq!(last_sse_line(&text), "data: [DONE]", "{text}");
    let chunks = sse_chunks(&text);
    assert_eq!(chunks.len(), 3, "{text}");
    assert_eq!(chunks[1]["choices"][0]["delta"]["content"], REPLY);
    assert_eq!(chunks[2]["id"], chunks[0]["id"], "{text}");
    assert_eq!(chunks[2]["object"], "chat.completion.chunk");
    assert_eq!(chunks[2]["choices"], json!([]));
    assert_eq!(chunks[2]["usage"]["prompt_tokens"], 11);
    assert_eq!(chunks[2]["usage"]["completion_tokens"], 5);
    assert_eq!(chunks[2]["usage"]["total_tokens"], 16);

    // include_usage:false keeps the usage chunk out.
    let response = chat(json!({
        "stream": true,
        "stream_options": {"include_usage": false},
        "messages": [{"role": "user", "content": "stream without usage please"}],
    }))
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let text = response.text().await.unwrap();
    let chunks = sse_chunks(&text);
    assert_eq!(chunks.len(), 2, "{text}");
    assert!(
        chunks.iter().all(|chunk| chunk.get("usage").is_none()),
        "{text}"
    );
    assert_eq!(last_sse_line(&text), "data: [DONE]", "{text}");

    // include_usage with no provider-reported usage omits the chunk
    // rather than zeroing it, matching the non-streaming JSON form.
    let response = chat(json!({
        "stream": true,
        "stream_options": {"include_usage": true},
        "messages": [{"role": "user", "content": "no-usage-sentinel please"}],
    }))
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let text = response.text().await.unwrap();
    let chunks = sse_chunks(&text);
    assert_eq!(chunks.len(), 2, "{text}");
    assert_eq!(chunks[1]["choices"][0]["delta"]["content"], REPLY);
    assert_eq!(last_sse_line(&text), "data: [DONE]", "{text}");

    // Errors keep their JSON mapping and precede any SSE byte.
    let response = chat(json!({
        "stream": true,
        "tools": [{"type": "function", "function": {"name": "f"}}],
        "messages": [{"role": "user", "content": "hi"}],
    }))
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(content_type.contains("application/json"), "{content_type}");
    let body: Value = response.json().await.unwrap();
    assert_openai_error(&body, "invalid_request_error");
    assert_eq!(body["error"]["code"], "tools_unsupported");

    // stream:false still answers with the non-streaming JSON completion.
    let response = chat(json!({
        "stream": false,
        "messages": [{"role": "user", "content": "not streamed please"}],
    }))
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let completion: Value = response.json().await.unwrap();
    assert_eq!(completion["object"], "chat.completion");
    assert_eq!(completion["choices"][0]["message"]["content"], REPLY);

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn chat_completions_continues_the_session_named_by_header() {
    let home = TempDir::new().unwrap();
    let library = Library::open(home.path()).unwrap();
    let native_session = library
        .create_session(None, Some("Native continuation fixture"))
        .unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let client = http();
    let url = format!("{}/v1/chat/completions", gateway.http_url());
    let chat = |session_id: Option<&str>| {
        let mut request = client
            .post(&url)
            .bearer_auth(gateway.token())
            .json(&json!({"messages": [{"role": "user", "content": "continue please"}]}));
        if let Some(id) = session_id {
            request = request.header("x-hermes-session-id", id);
        }
        request
    };

    // A header-less call creates an adapter session and returns its ID.
    let first = chat(None).send().await.unwrap();
    assert_eq!(first.status(), reqwest::StatusCode::OK);
    let adapter_session = first
        .headers()
        .get("x-hermes-session-id")
        .and_then(|value| value.to_str().ok())
        .unwrap()
        .to_owned();
    let completion: Value = first.json().await.unwrap();
    assert_eq!(completion["choices"][0]["message"]["content"], REPLY);

    // Continuing that adapter session works and stays on it.
    let continued = chat(Some(&adapter_session)).send().await.unwrap();
    assert_eq!(continued.status(), reqwest::StatusCode::OK);
    assert_eq!(
        continued
            .headers()
            .get("x-hermes-session-id")
            .and_then(|value| value.to_str().ok()),
        Some(adapter_session.as_str())
    );

    // A natively-created session cannot be continued through the adapter.
    let refused = chat(Some(&native_session.id)).send().await.unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
    let body: Value = refused.json().await.unwrap();
    assert_openai_error(&body, "permission_error");
    assert_eq!(body["error"]["code"], "session_not_continuable");

    let missing = chat(Some("no-such-session")).send().await.unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
    let body: Value = missing.json().await.unwrap();
    assert_openai_error(&body, "invalid_request_error");
    assert_eq!(body["error"]["code"], "session_not_found");

    gateway.shutdown().await.unwrap();
}

fn transcript_prompts(home: &std::path::Path, session_id: &str) -> Vec<String> {
    let library = Library::open(home).unwrap();
    let summary = library.session(session_id).unwrap();
    let record = mercury_engine::conversation_json(&summary.directory)
        .unwrap()
        .expect("recorded conversation");
    record["turns"]
        .as_array()
        .expect("turns array")
        .iter()
        .filter_map(|turn| turn["prompt"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn idempotent_retry_after_completion_replays_without_reseeding() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let client = http();
    let url = format!("{}/v1/chat/completions", gateway.http_url());
    let payload = json!({
        "model": MODEL,
        "messages": [
            {"role": "user", "content": "first question"},
            {"role": "assistant", "content": "first answer"},
            {"role": "user", "content": "second question"},
        ],
    });
    let send = |payload: Value| {
        client
            .post(&url)
            .bearer_auth(gateway.token())
            .header("Idempotency-Key", "retry-after-1")
            .json(&payload)
    };

    let first = send(payload.clone()).send().await.unwrap();
    assert_eq!(first.status(), reqwest::StatusCode::OK);
    let session_id = first
        .headers()
        .get("x-hermes-session-id")
        .and_then(|value| value.to_str().ok())
        .unwrap()
        .to_owned();
    assert_eq!(first.json::<Value>().await.unwrap()["choices"][0]["message"]["content"], REPLY);
    let calls_after_first = provider.requests.load(Ordering::Relaxed);
    assert!(calls_after_first >= 1);

    // The identical retry replays the settled submission: same session, no
    // second generation, and the seeded pair is not appended again.
    let retry = send(payload.clone()).send().await.unwrap();
    assert_eq!(retry.status(), reqwest::StatusCode::OK);
    assert_eq!(
        retry.headers().get("x-hermes-session-id").and_then(|value| value.to_str().ok()),
        Some(session_id.as_str())
    );
    assert_eq!(retry.json::<Value>().await.unwrap()["choices"][0]["message"]["content"], REPLY);
    assert_eq!(provider.requests.load(Ordering::Relaxed), calls_after_first);

    // Reusing the key for a different complete request conflicts without
    // mutating the transcript or calling the provider: changed history,
    // appended history, and a changed final prompt all fail.
    let changed_history = json!({
        "model": MODEL,
        "messages": [
            {"role": "user", "content": "other question"},
            {"role": "assistant", "content": "other answer"},
            {"role": "user", "content": "second question"},
        ],
    });
    let appended_history = json!({
        "model": MODEL,
        "messages": [
            {"role": "user", "content": "first question"},
            {"role": "assistant", "content": "first answer"},
            {"role": "user", "content": "extra question"},
            {"role": "assistant", "content": "extra answer"},
            {"role": "user", "content": "second question"},
        ],
    });
    let changed_prompt = json!({
        "model": MODEL,
        "messages": [
            {"role": "user", "content": "first question"},
            {"role": "assistant", "content": "first answer"},
            {"role": "user", "content": "different question"},
        ],
    });
    for changed in [changed_history, appended_history, changed_prompt] {
        let refused = send(changed.clone()).send().await.unwrap();
        assert_eq!(refused.status(), reqwest::StatusCode::CONFLICT, "{changed}");
        let body: Value = refused.json().await.unwrap();
        assert_openai_error(&body, "invalid_request_error");
        assert_eq!(body["error"]["code"], "idempotency_key_reused", "{body}");
    }
    assert_eq!(provider.requests.load(Ordering::Relaxed), calls_after_first);

    gateway.shutdown().await.unwrap();
    // One seeded turn and one generated turn, in the original order.
    assert_eq!(
        transcript_prompts(home.path(), &session_id),
        ["first question", "second question"]
    );
}

#[tokio::test]
async fn idempotent_retry_during_generation_waits_for_the_same_turn() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let client = http();
    let url = format!("{}/v1/chat/completions", gateway.http_url());
    let payload = json!({
        "model": MODEL,
        "messages": [
            {"role": "user", "content": "seeded question"},
            {"role": "assistant", "content": "seeded answer"},
            {"role": "user", "content": "hold-sentinel question"},
        ],
    });
    let send = |client: reqwest::Client, url: String, token: String, payload: Value| async move {
        client
            .post(&url)
            .bearer_auth(token)
            .header("Idempotency-Key", "retry-during-1")
            .json(&payload)
            .send()
            .await
    };
    let token = gateway.token().to_owned();
    let first = tokio::spawn(send(
        client.clone(),
        url.clone(),
        token.clone(),
        payload.clone(),
    ));
    // Generation is open at the provider (and so in flight in the session)
    // before the retry arrives.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while provider.requests.load(Ordering::Relaxed) == 0 {
        assert!(std::time::Instant::now() < deadline, "generation never started");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let retry = tokio::spawn(send(client, url, token, payload));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    provider.release.add_permits(1);

    let first = first.await.unwrap().unwrap();
    assert_eq!(first.status(), reqwest::StatusCode::OK);
    let session_id = first
        .headers()
        .get("x-hermes-session-id")
        .and_then(|value| value.to_str().ok())
        .unwrap()
        .to_owned();
    assert_eq!(first.json::<Value>().await.unwrap()["choices"][0]["message"]["content"], REPLY);

    let retry = retry.await.unwrap().unwrap();
    assert_eq!(retry.status(), reqwest::StatusCode::OK);
    assert_eq!(
        retry.headers().get("x-hermes-session-id").and_then(|value| value.to_str().ok()),
        Some(session_id.as_str())
    );
    assert_eq!(retry.json::<Value>().await.unwrap()["choices"][0]["message"]["content"], REPLY);
    assert_eq!(provider.requests.load(Ordering::Relaxed), 1);

    gateway.shutdown().await.unwrap();
    assert_eq!(
        transcript_prompts(home.path(), &session_id),
        ["seeded question", "hold-sentinel question"]
    );
}
