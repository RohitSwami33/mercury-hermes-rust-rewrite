use axum::{Json, Router, body::Body, http::header, response::Response, routing::post};
use mercury_engine::{Config, settings::ProfileSettings};
use mercury_gateway::{
    Gateway, GatewayConfig, GatewayHost, RunningGateway,
    client::{ClientMessage, ClientOptions, GatewayClient},
    owner::OwnerConnection,
};
use mercury_library::Library;
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    net::TcpListener,
    task::JoinHandle,
    time::{sleep, timeout},
};

#[path = "http_runs/public.rs"]
mod public;

struct Provider {
    address: SocketAddr,
    requests: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Provider {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let observed_count = Arc::clone(&requests);
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let observed_bodies = Arc::clone(&bodies);
        let task = tokio::spawn(async move {
            async fn complete(
                axum::extract::State((requests, bodies)): axum::extract::State<(
                    Arc<AtomicUsize>,
                    Arc<Mutex<Vec<Value>>>,
                )>,
                Json(request): Json<Value>,
            ) -> Response {
                requests.fetch_add(1, Ordering::Relaxed);
                bodies.lock().unwrap().push(request.clone());
                let messages = request["messages"].as_array().unwrap();
                let last = messages.last().unwrap();
                if last["content"].as_str()==Some("provider refusal fixture"){
                    return Response::builder().status(400)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(json!({"error":{"message":"fixture refusal"}}).to_string())).unwrap();
                }
                let body = if last["role"]=="tool" && last["content"].as_str().is_some_and(|s|s.contains("choice-blue")){
                    format!("data: {}\n\ndata: [DONE]\n\n",json!({"choices":[{"index":0,"delta":{"content":"Blue confirmed."},"finish_reason":"stop"}]}))
                }else if last["content"].as_str()==Some("ask my choice"){
                    let call=json!({"index":0,"id":"choose","function":{"name":"clarify","arguments":json!({"question":"Which colour?"}).to_string()}});
                    format!("data: {}\n\ndata: [DONE]\n\n",json!({"choices":[{"index":0,"delta":{"tool_calls":[call]},"finish_reason":"tool_calls"}]}))
                }else if last["role"] == "tool" {
                    let result: Value =
                        serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
                    assert_eq!(result["exit_code"], 0, "terminal failed: {result}");
                    assert!(
                        result.to_string().contains("http-run-fixture"),
                        "echo output missing: {result}"
                    );
                    format!(
                        "data: {}\n\ndata: [DONE]\n\n",
                        json!({
                            "choices":[{"index":0,"delta":{"content":"Approved command completed."},"finish_reason":"stop"}]
                        })
                    )
                } else if last["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("stream sentinel"))
                {
                    let mut body = String::new();
                    for index in 0..520 {
                        let text = if index == 0 {
                            "RUN_SNAPSHOT_SENTINEL_"
                        } else {
                            "x"
                        };
                        body.push_str(&format!("data: {}\n\n", json!({
                            "choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]
                        })));
                    }
                    let call = json!({"index":0,"id":"http_run_echo_after_stream","function":{
                        "name":"terminal","arguments":json!({"command":"echo http-run-fixture"}).to_string()
                    }});
                    body.push_str(&format!("data: {}\n\n", json!({
                        "choices":[{"index":0,"delta":{"tool_calls":[call]},"finish_reason":"tool_calls"}]
                    })));
                    body.push_str("data: [DONE]\n\n");
                    body
                } else {
                    let call = json!({"index":0,"id":"http_run_echo","function":{
                        "name":"terminal","arguments":json!({"command":"echo http-run-fixture"}).to_string()
                    }});
                    format!(
                        "data: {}\n\ndata: [DONE]\n\n",
                        json!({
                            "choices":[{"index":0,"delta":{"tool_calls":[call]},"finish_reason":"tool_calls"}]
                        })
                    )
                };
                Response::builder()
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(body))
                    .unwrap()
            }

            axum::serve(
                listener,
                Router::new()
                    .route("/v1/chat/completions", post(complete))
                    .with_state((observed_count, observed_bodies)),
            )
            .await
            .unwrap();
        });
        Self {
            address,
            requests,
            task,
        }
    }

    fn config(&self) -> Config {
        Config {
            base_url: format!("http://{}/v1", self.address),
            model: "http-runs-fixture".into(),
            api_key: String::new(),
            ..Default::default()
        }
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn new_session(home: &std::path::Path) -> String {
    let library = Library::open(home).unwrap();
    let session = library
        .create_session(None, Some("HTTP run fixture"))
        .unwrap();
    session.id
}

fn manual_approvals(home: &std::path::Path) {
    let changes = json!({"approval_mode":"manual"});
    ProfileSettings::update(&Library::open(home).unwrap(), changes.as_object().unwrap()).unwrap();
}

async fn launch(home: &std::path::Path, provider: &Provider) -> RunningGateway {
    Gateway::start(GatewayConfig::new(home, provider.config()))
        .await
        .unwrap()
}

fn http() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

async fn get_run(
    client: &reqwest::Client,
    gateway: &RunningGateway,
    session: &str,
    admission: &str,
) -> (reqwest::StatusCode, Value) {
    let response = client
        .get(format!(
            "{}/api/sessions/{session}/runs/{admission}",
            gateway.http_url()
        ))
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    let json = serde_json::from_str(&body)
        .unwrap_or_else(|error| panic!("Run returned {status}: {error}, body {body}"));
    (status, json)
}

async fn wait_for_open_request(
    client: &reqwest::Client,
    gateway: &RunningGateway,
    session: &str,
    admission: &str,
) -> Value {
    timeout(Duration::from_secs(10), async {
        loop {
            let (status, value) = get_run(client, gateway, session, admission).await;
            assert_eq!(status, reqwest::StatusCode::OK, "{value}");
            if value["open_requests"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty())
            {
                return value;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("HTTP run did not expose the pending approval")
}

async fn wait_for_terminal(
    client: &reqwest::Client,
    gateway: &RunningGateway,
    session: &str,
    admission: &str,
) -> Value {
    timeout(Duration::from_secs(10), async {
        loop {
            let (status, value) = get_run(client, gateway, session, admission).await;
            assert_eq!(status, reqwest::StatusCode::OK, "{value}");
            if value["receipt"]["status"] == "terminal" {
                return value;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("HTTP run did not settle")
}

async fn hosted_get_run(
    client: &reqwest::Client,
    owner: &OwnerConnection,
    token: &str,
    session: &str,
    admission: &str,
) -> (reqwest::StatusCode, Value) {
    let response = client
        .get(format!(
            "{}/api/sessions/{session}/runs/{admission}",
            owner.api_base_url()
        ))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    let status = response.status();
    (status, response.json().await.unwrap())
}

async fn hosted_wait_for_open_request(
    client: &reqwest::Client,
    owner: &OwnerConnection,
    token: &str,
    session: &str,
    admission: &str,
) -> Value {
    timeout(Duration::from_secs(10), async {
        loop {
            let (status, value) = hosted_get_run(client, owner, token, session, admission).await;
            assert_eq!(status, reqwest::StatusCode::OK, "{value}");
            if value["open_requests"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty())
            {
                return value;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("recovered HTTP run did not expose its pending approval")
}

async fn hosted_wait_for_terminal(
    client: &reqwest::Client,
    owner: &OwnerConnection,
    token: &str,
    session: &str,
    admission: &str,
) -> Value {
    timeout(Duration::from_secs(10), async {
        loop {
            let (status, value) = hosted_get_run(client, owner, token, session, admission).await;
            assert_eq!(status, reqwest::StatusCode::OK, "{value}");
            if value["receipt"]["status"] == "terminal" {
                return value;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("hosted HTTP run did not settle")
}

async fn wait_event(
    events: &mut tokio::sync::broadcast::Receiver<ClientMessage>,
    kind: &str,
) -> Value {
    timeout(Duration::from_secs(10), async {
        loop {
            if let ClientMessage::Event(event) = events.recv().await.unwrap()
                && event["type"] == kind
            {
                return event;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {kind}"))
}

async fn ready(owner: &OwnerConnection) -> Value {
    timeout(Duration::from_secs(10), async {
        loop {
            let readiness = owner.readiness().await.unwrap();
            if readiness["state"] != "degraded" || readiness["reasons"][0]["code"] != "pending" {
                return readiness;
            }
            sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("hosted owner readiness was not sampled")
}

#[tokio::test]
async fn http_run_retries_approval_and_replay_survive_owner_restart() {
    let home = TempDir::new().unwrap();
    manual_approvals(home.path());
    let session = new_session(home.path());
    let provider = Provider::start().await;
    let client = http();

    let gateway = launch(home.path(), &provider).await;
    let submit_url = format!("{}/api/sessions/{session}/runs", gateway.http_url());
    let payload = json!({"text":"Run the echo fixture after approval","submission_id":"echo-once"});
    let first = client
        .post(&submit_url)
        .bearer_auth(gateway.token())
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), reqwest::StatusCode::ACCEPTED);
    let receipt: Value = first.json().await.unwrap();
    assert_eq!(receipt["status"], "started");
    let admission = receipt["admission_id"].as_str().unwrap().to_owned();

    // A different authorized HTTP client can observe the exact approval and generation.
    let pending = wait_for_open_request(&client, &gateway, &session, &admission).await;
    let prompt = pending["open_requests"][0]["prompt_id"].as_str().unwrap();
    let generation = pending["open_requests"][0]["execution_generation"]
        .as_u64()
        .unwrap();
    let approval_url = format!(
        "{}/api/sessions/{session}/runs/{admission}/approvals/{prompt}",
        gateway.http_url()
    );
    let stale = client
        .post(&approval_url)
        .bearer_auth(gateway.token())
        .json(&json!({"choice":"once","execution_generation":generation.saturating_sub(1)}))
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), reqwest::StatusCode::CONFLICT);
    let stale: Value = stale.json().await.unwrap();
    assert_eq!(stale["error"]["data"]["reason"], "stale_generation");

    let accepted = client
        .post(&approval_url)
        .bearer_auth(gateway.token())
        .json(&json!({"choice":"once","execution_generation":generation}))
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), reqwest::StatusCode::OK);
    assert_eq!(
        accepted.json::<Value>().await.unwrap()["status"],
        "resolved"
    );
    let settled = wait_for_terminal(&client, &gateway, &session, &admission).await;
    assert_eq!(settled["receipt"]["outcome"], "complete");
    let events = settled["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "message.complete")
    );
    assert!(
        events
            .iter()
            .all(|event| event["admission_id"] == admission)
    );
    let sequences: Vec<_> = events
        .iter()
        .map(|event| event["seq"].as_u64().unwrap())
        .collect();
    assert!(
        sequences.windows(2).all(|pair| pair[0] < pair[1]),
        "events were not chronological: {sequences:?}"
    );
    let old_epoch = settled["replay_epoch"].as_str().unwrap().to_owned();
    assert_eq!(provider.requests.load(Ordering::Relaxed), 2);
    gateway.shutdown().await.unwrap();

    // The committed admission is the retry key after restart; it must not call the provider again.
    let restarted = launch(home.path(), &provider).await;
    let retry = client
        .post(format!(
            "{}/api/sessions/{session}/runs",
            restarted.http_url()
        ))
        .bearer_auth(restarted.token())
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(retry.status(), reqwest::StatusCode::OK);
    let retry: Value = retry.json().await.unwrap();
    assert_eq!(retry["admission_id"], admission);
    assert_eq!(retry["status"], "terminal");
    assert_eq!(provider.requests.load(Ordering::Relaxed), 2);

    let replay_url = format!(
        "{}/api/sessions/{session}/runs/{admission}?last_sequence=0&replay_epoch={old_epoch}",
        restarted.http_url()
    );
    let replay = client
        .get(replay_url)
        .bearer_auth(restarted.token())
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), reqwest::StatusCode::OK);
    let replay: Value = replay.json().await.unwrap();
    assert_eq!(replay["snapshot_required"], true);
    assert_ne!(replay["replay_epoch"], old_epoch);

    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn http_run_auth_and_profile_scope_do_not_confuse_sessions_or_receipts() {
    let alpha_home = TempDir::new().unwrap();
    let beta_home = TempDir::new().unwrap();
    let alpha_session = new_session(alpha_home.path());
    let beta_session = new_session(beta_home.path());
    let provider = Provider::start().await;
    let alpha = launch(alpha_home.path(), &provider).await;
    let beta = launch(beta_home.path(), &provider).await;
    let client = http();

    let unauthorized = client
        .post(format!(
            "{}/api/sessions/{alpha_session}/runs",
            alpha.http_url()
        ))
        .json(&json!({"text":"unauthorized","submission_id":"no-token"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), reqwest::StatusCode::UNAUTHORIZED);

    let wrong_profile_token = client
        .post(format!(
            "{}/api/sessions/{alpha_session}/runs",
            alpha.http_url()
        ))
        .bearer_auth(beta.token())
        .json(&json!({"text":"wrong profile token","submission_id":"wrong-profile"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        wrong_profile_token.status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    // A valid token for another profile cannot see this profile's session or admission.
    let foreign = client
        .get(format!(
            "{}/api/sessions/{alpha_session}/runs/not-a-run",
            beta.http_url()
        ))
        .bearer_auth(beta.token())
        .send()
        .await
        .unwrap();
    assert_eq!(foreign.status(), reqwest::StatusCode::NOT_FOUND);
    let own_missing = client
        .get(format!(
            "{}/api/sessions/{beta_session}/runs/not-a-run",
            beta.http_url()
        ))
        .bearer_auth(beta.token())
        .send()
        .await
        .unwrap();
    assert_eq!(own_missing.status(), reqwest::StatusCode::NOT_FOUND);
    assert_eq!(provider.requests.load(Ordering::Relaxed), 0);

    alpha.shutdown().await.unwrap();
    beta.shutdown().await.unwrap();
}

#[tokio::test]
async fn hosted_native_approval_and_queued_http_run_survive_drain_without_cross_leaks() {
    let sandbox = TempDir::new().unwrap();
    let profiles = Library::open(sandbox.path().join("data")).unwrap();
    let home = profiles.create_profile("mixed-transport").unwrap().path;
    manual_approvals(&home);
    let provider = Provider::start().await;
    let host = GatewayHost::bind(([127, 0, 0, 1], 0).into()).await.unwrap();
    let owner = host
        .start_profile(GatewayConfig::new(&home, provider.config()))
        .await
        .unwrap();
    assert_eq!(ready(&owner).await["state"], "ready");

    let native = GatewayClient::new(ClientOptions::default());
    owner.connect(&native).await.unwrap();
    let mut events = native.subscribe();
    let session = native
        .request(
            "session.create",
            json!({"title":"mixed transport","source":"gui"}),
        )
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let native_payload = json!({
        "session_id":session,
        "submission_id":"native-a",
        "text":"Run the approved echo command"
    });
    let native_receipt = native
        .request("prompt.submit", native_payload.clone())
        .await
        .unwrap();
    assert_eq!(native_receipt["status"], "started");
    let prompt = wait_event(&mut events, "approval.request").await;
    let prompt_id = prompt["payload"]["prompt_id"].as_str().unwrap().to_owned();
    let generation = prompt["execution_generation"].as_u64().unwrap();
    let admission_a = native_receipt["admission_id"].as_str().unwrap().to_owned();

    let http = http();
    let token = owner.local_token().await.unwrap();
    let session_runs = format!("{}/api/sessions/{session}/runs", owner.api_base_url());
    let queued_payload = json!({
        "text":"Run the queued follow-up",
        "submission_id":"http-b",
        "queued":true
    });
    let queued = http
        .post(&session_runs)
        .bearer_auth(&token)
        .json(&queued_payload)
        .send()
        .await
        .unwrap();
    assert_eq!(queued.status(), reqwest::StatusCode::ACCEPTED);
    let queued: Value = queued.json().await.unwrap();
    assert_eq!(queued["status"], "queued");
    let admission_b = queued["admission_id"].as_str().unwrap().to_owned();

    let retry_a = native
        .request("prompt.submit", native_payload.clone())
        .await
        .unwrap();
    assert_eq!(retry_a["admission_id"], admission_a);
    let retry_b = http
        .post(&session_runs)
        .bearer_auth(&token)
        .json(&queued_payload)
        .send()
        .await
        .unwrap();
    assert_eq!(retry_b.status(), reqwest::StatusCode::ACCEPTED);
    assert_eq!(
        retry_b.json::<Value>().await.unwrap()["admission_id"],
        admission_b
    );

    let a_view = hosted_wait_for_open_request(&http, &owner, &token, &session, &admission_a).await;
    assert_eq!(a_view["open_requests"].as_array().unwrap().len(), 1);
    assert_eq!(a_view["open_requests"][0]["prompt_id"], prompt_id);
    assert!(!a_view.to_string().contains(&admission_b));
    assert!(!a_view.to_string().contains("Run the queued follow-up"));
    assert!(
        a_view["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|event| event["admission_id"] == admission_a)
    );

    owner.begin_drain(Duration::from_secs(5)).await.unwrap();
    let refused = http
        .post(&session_runs)
        .bearer_auth(&token)
        .json(&json!({"text":"new work after drain","submission_id":"http-c"}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let refused: Value = refused.json().await.unwrap();
    assert_eq!(refused["error"]["data"]["reason"], "owner_draining");

    // Admission A came through native WebSocket; its staged approval settles through HTTP.
    let approval_url = format!(
        "{}/api/sessions/{session}/runs/{admission_a}/approvals/{prompt_id}",
        owner.api_base_url()
    );
    let approval = http
        .post(approval_url)
        .bearer_auth(&token)
        .json(&json!({"choice":"once","execution_generation":generation}))
        .send()
        .await
        .unwrap();
    assert_eq!(approval.status(), reqwest::StatusCode::OK);
    assert_eq!(
        approval.json::<Value>().await.unwrap()["status"],
        "resolved"
    );
    // The drain fences admission before B is claimed. Its durable identity survives re-open;
    // startup recovery may already have changed its queued status to started by observation time.
    owner.drain(Duration::from_secs(5)).await.unwrap();
    assert_eq!(provider.requests.load(Ordering::Relaxed), 2);
    native.close();
    let reopened = host
        .start_profile(GatewayConfig::new(&home, provider.config()))
        .await
        .unwrap();
    assert_eq!(ready(&reopened).await["state"], "ready");
    let reopened_token = reopened.local_token().await.unwrap();
    let a_terminal =
        hosted_wait_for_terminal(&http, &reopened, &reopened_token, &session, &admission_a).await;
    assert_eq!(a_terminal["receipt"]["outcome"], "complete");
    assert!(
        a_terminal["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|event| event["admission_id"] == admission_a)
    );
    let b_view =
        hosted_wait_for_open_request(&http, &reopened, &reopened_token, &session, &admission_b)
            .await;
    assert_eq!(b_view["receipt"]["admission_id"], admission_b);
    let prompt_b = b_view["open_requests"][0]["prompt_id"].as_str().unwrap();
    let generation_b = b_view["open_requests"][0]["execution_generation"]
        .as_u64()
        .unwrap();
    let approval_b = http
        .post(format!(
            "{}/api/sessions/{session}/runs/{admission_b}/approvals/{prompt_b}",
            reopened.api_base_url()
        ))
        .bearer_auth(&reopened_token)
        .json(&json!({"choice":"once","execution_generation":generation_b}))
        .send()
        .await
        .unwrap();
    assert_eq!(approval_b.status(), reqwest::StatusCode::OK);
    let b_terminal =
        hosted_wait_for_terminal(&http, &reopened, &reopened_token, &session, &admission_b).await;
    assert_eq!(b_terminal["receipt"]["admission_id"], admission_b);
    assert_eq!(b_terminal["receipt"]["outcome"], "complete");
    assert_eq!(provider.requests.load(Ordering::Relaxed), 4);

    reopened.drain(Duration::from_secs(5)).await.unwrap();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn evicted_active_run_replay_returns_its_native_transcript_snapshot() {
    let home = TempDir::new().unwrap();
    manual_approvals(home.path());
    let session = new_session(home.path());
    let provider = Provider::start().await;
    let gateway = launch(home.path(), &provider).await;
    let client = http();

    let submit = client
        .post(format!("{}/api/sessions/{session}/runs", gateway.http_url()))
        .bearer_auth(gateway.token())
        .json(&json!({"text":"emit a stream sentinel before approval","submission_id":"sentinel-stream"}))
        .send()
        .await
        .unwrap();
    assert_eq!(submit.status(), reqwest::StatusCode::ACCEPTED);
    let receipt: Value = submit.json().await.unwrap();
    let admission = receipt["admission_id"].as_str().unwrap();

    // The provider emitted more than the replay ring retains. The approval keeps the
    // exact run active while the GET has to fall back to its canonical transcript.
    let recovered = wait_for_open_request(&client, &gateway, &session, admission).await;
    assert_eq!(recovered["snapshot_required"], true);
    let events = format!("{}/api/sessions/{session}/runs/{admission}/events", gateway.http_url());
    let (_, snapshot) = public::frame(client.get(events).bearer_auth(gateway.token()), "run.snapshot").await;
    assert_eq!(snapshot["receipt"], recovered["receipt"]);
    assert_eq!(snapshot["messages"], recovered["messages"]);
    assert_eq!(snapshot["pending_controls"], recovered["open_requests"]);
    assert!(
        recovered["messages"].as_array().is_some_and(|messages| {
            messages.iter().any(|message| {
                message["role"] == "assistant"
                    && message["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("RUN_SNAPSHOT_SENTINEL_"))
            })
        }),
        "snapshot did not include the streamed assistant transcript: {recovered}"
    );
    assert_eq!(provider.requests.load(Ordering::Relaxed), 1);

    gateway.shutdown().await.unwrap();
}
