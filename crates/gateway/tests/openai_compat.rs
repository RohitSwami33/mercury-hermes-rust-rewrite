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
    gate: Arc<tokio::sync::Semaphore>,
    gated: Arc<std::sync::atomic::AtomicBool>,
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
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let observed_gate = Arc::clone(&gate);
        let gated = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed_gated = Arc::clone(&gated);
        let task = tokio::spawn(async move {
            async fn complete(
                axum::extract::State((requests, bodies, gate, gated)): axum::extract::State<(
                    Arc<AtomicUsize>,
                    Arc<Mutex<Vec<Value>>>,
                    Arc<tokio::sync::Semaphore>,
                    Arc<std::sync::atomic::AtomicBool>,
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
                if joined.contains("gate-sentinel") && gated.load(Ordering::Relaxed) {
                    let _permit = gate.acquire().await.unwrap();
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
                    .with_state((observed_requests, observed_bodies, observed_gate, observed_gated)),
            )
            .await
            .unwrap();
        });
        Self {
            address,
            requests,
            bodies,
            gate,
            gated,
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

    /// Hold every `gate-sentinel` completion at the provider until released.
    fn hold_requests(&self) {
        self.gated.store(true, Ordering::Relaxed);
    }

    fn release_requests(&self) {
        self.gated.store(false, Ordering::Relaxed);
        self.gate.add_permits(1);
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
            json!({"stream": true, "messages": [{"role": "user", "content": "hi"}]}),
            reqwest::StatusCode::BAD_REQUEST,
            "stream",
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

#[tokio::test]
async fn idempotency_key_retries_during_and_after_without_duplicating_history() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let client = http();
    let url = format!("{}/v1/chat/completions", gateway.http_url());
    let token = gateway.token().to_owned();
    let payload = json!({
        "model": MODEL,
        "messages": [
            {"role": "user", "content": "first question"},
            {"role": "assistant", "content": "first answer-sentinel"},
            {"role": "user", "content": "gate-sentinel second question"},
        ],
    });
    let send = |payload: Value| {
        let client = client.clone();
        let url = url.clone();
        let token = token.clone();
        async move {
            let response = client
                .post(&url)
                .bearer_auth(&token)
                .header("idempotency-key", "retry-key-1")
                .json(&payload)
                .send()
                .await
                .unwrap();
            let status = response.status();
            let session = response
                .headers()
                .get("x-hermes-session-id")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let body: Value = response.json().await.unwrap();
            (status, session, body)
        }
    };

    // A retry sent while the first attempt is still at the provider must
    // settle under the same submission, not refuse as busy and not seed
    // the past pair a second time.
    provider.hold_requests();
    let first = tokio::spawn(send(payload.clone()));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while provider.requests.load(Ordering::Relaxed) < 1 {
        assert!(std::time::Instant::now() < deadline, "first attempt never reached the provider");
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let retry_during = tokio::spawn(send(payload.clone()));
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    provider.release_requests();
    let (first_status, first_session, first_body) =
        tokio::time::timeout(std::time::Duration::from_secs(30), first)
            .await
            .expect("first attempt settles")
            .unwrap();
    let (retry_status, retry_session, retry_body) =
        tokio::time::timeout(std::time::Duration::from_secs(30), retry_during)
            .await
            .expect("retry during inference settles")
            .unwrap();
    assert_eq!(first_status, reqwest::StatusCode::OK, "{first_body}");
    assert_eq!(retry_status, reqwest::StatusCode::OK, "{retry_body}");
    assert!(first_session.is_some());
    assert_eq!(first_session, retry_session);
    assert_eq!(first_body["choices"][0]["message"]["content"], REPLY);
    assert_eq!(retry_body["choices"][0]["message"]["content"], REPLY);
    assert_eq!(provider.requests.load(Ordering::Relaxed), 1, "the turn ran twice");

    // The identical retry after completion replays the same receipt.
    let (after_status, after_session, after_body) = send(payload.clone()).await;
    assert_eq!(after_status, reqwest::StatusCode::OK, "{after_body}");
    assert_eq!(after_session, first_session);
    assert_eq!(after_body["choices"][0]["message"]["content"], REPLY);
    assert_eq!(provider.requests.load(Ordering::Relaxed), 1, "the after-completion retry re-ran the turn");

    // The same key with a changed seeded history, or a changed prompt,
    // is a different request: it fails without touching the transcript.
    for changed in [
        json!({"model": MODEL, "messages": [
            {"role": "user", "content": "first question"},
            {"role": "assistant", "content": "changed answer"},
            {"role": "user", "content": "gate-sentinel second question"},
        ]}),
        json!({"model": MODEL, "messages": [
            {"role": "user", "content": "first question"},
            {"role": "assistant", "content": "first answer-sentinel"},
            {"role": "user", "content": "gate-sentinel changed question"},
        ]}),
    ] {
        let (status, _session, body) = send(changed.clone()).await;
        assert_eq!(status, reqwest::StatusCode::CONFLICT, "{body}");
        assert_openai_error(&body, "invalid_request_error");
        assert_eq!(body["error"]["code"], "idempotency_conflict", "{body}");
    }
    assert_eq!(provider.requests.load(Ordering::Relaxed), 1);

    let session_id = first_session.unwrap();
    gateway.shutdown().await.unwrap();

    // Exactly the seeded pair plus the answered turn: no retry appended
    // the history again, and no changed request mutated the transcript.
    let library = Library::open(home.path()).unwrap();
    let summary = library.session(&session_id).unwrap();
    let Some((history, _authority)) = mercury_engine::saved_conversation(&summary.directory).unwrap() else {
        panic!("keyed session saved no conversation");
    };
    assert_eq!(history.turns.len(), 2, "transcript now holds {history:?}");
    assert_eq!(history.turns[0].prompt, "first question");
    assert_eq!(history.turns[1].prompt, "gate-sentinel second question");
}
