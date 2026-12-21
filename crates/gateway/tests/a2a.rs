//! Exercise the optional A2A transport across two independently mounted gateway listeners.
#![cfg(feature = "a2a")]

use axum::{Json, Router, extract::State, http::header, response::IntoResponse, routing::post};
use mercury_engine::Config;
use mercury_gateway::{
    GatewayConfig, GatewayHost,
    client::{ClientOptions, GatewayClient},
    owner::OwnerConnection,
};
use reqwest::{Client, StatusCode};
use ring::{digest, rand::SecureRandom};
use serde_json::{Value, json};
use std::{
    fmt::Write as _,
    fs,
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{net::TcpListener, process::Command, sync::Notify, task::JoinHandle, time::timeout};

const CONTEXT: &str = "a2a-context-worker";
const OTHER_CONTEXT: &str = "a2a-context-other";
const CARD: &str = "/.well-known/agent-card.json";

#[derive(Default)]
struct ModelState {
    prompts: Mutex<Vec<String>>,
    held: Notify,
    release: Notify,
}

struct LocalModel {
    address: SocketAddr,
    state: Arc<ModelState>,
    task: JoinHandle<()>,
}

impl LocalModel {
    async fn start() -> Self {
        async fn complete(
            State(state): State<Arc<ModelState>>,
            Json(request): Json<Value>,
        ) -> impl IntoResponse {
            let prompt = request["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap();
            let number = {
                let mut prompts = state.prompts.lock().unwrap();
                prompts.push(prompt.to_owned());
                prompts.len()
            };
            if prompt.contains("hold-a2a-turn") {
                state.held.notify_one();
                state.release.notified().await;
            }
            let chunk = json!({"choices":[{
                "index":0, "delta":{"content":format!("fixture-result-{number}")}, "finish_reason":"stop"
            }]});
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            )
        }

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(ModelState::default());
        let router = Router::new()
            .route("/v1/chat/completions", post(complete))
            .with_state(state.clone());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            address,
            state,
            task,
        }
    }

    fn config(&self, home: &Path) -> GatewayConfig {
        GatewayConfig::new(
            home,
            Config {
                base_url: format!("http://{}/v1", self.address),
                model: "a2a-fixture".into(),
                api_key: String::new(),
                ..Default::default()
            },
        )
    }
}

impl Drop for LocalModel {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(encoded, "{byte:02x}").unwrap();
    }
    encoded
}

fn token() -> String {
    let mut bytes = [0; 32];
    ring::rand::SystemRandom::new().fill(&mut bytes).unwrap();
    hex(&bytes)
}

async fn host() -> GatewayHost {
    GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap()
}

async fn native(owner: &OwnerConnection) -> GatewayClient {
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    client
}

async fn provision(client: &GatewayClient, context: &str, token: &str) -> Value {
    let created = client
        .request("session.create", json!({"title":context,"source":"gui"}))
        .await
        .unwrap();
    let session_id = &created["session_id"];
    let route = client
        .request(
            "session.handoff",
            json!({
                "session_id":session_id, "expected_route_generation":1, "request_id":"to-peer",
                "peer":{"agent":"sender", "tenant":"fixture", "actor":context, "context_id":context}
            }),
        )
        .await
        .unwrap();
    assert_eq!(route["generation"], 2);
    json!({
        "session_id":session_id, "route_generation":2, "hosted_room":false,
        "token_sha256":hex(digest::digest(&digest::SHA256, token.as_bytes()).as_ref())
    })
}

struct Receiver {
    home: TempDir,
    host: GatewayHost,
    owner: OwnerConnection,
    session_id: String,
    token: String,
    other_token: String,
}

impl Receiver {
    async fn start(model: &LocalModel) -> Self {
        let host = host().await;
        let home = TempDir::new().unwrap();
        let owner = host.start_profile(model.config(home.path())).await.unwrap();
        let client = native(&owner).await;
        let (token, other_token) = (token(), token());
        let worker = provision(&client, CONTEXT, &token).await;
        let other = provision(&client, OTHER_CONTEXT, &other_token).await;
        let session_id = worker["session_id"].as_str().unwrap().to_owned();
        drop(client);
        assert!(host.stop_profile(home.path()).await.unwrap());
        fs::write(
            home.path().join("a2a.json"),
            json!({"inbound":[worker,other]}).to_string(),
        )
        .unwrap();
        let owner = host.start_profile(model.config(home.path())).await.unwrap();
        Self {
            home,
            host,
            owner,
            session_id,
            token,
            other_token,
        }
    }

    fn rpc(&self, http: &Client, method: &str, params: Value) -> reqwest::RequestBuilder {
        http.post(format!("{}/a2a", self.owner.api_base_url()))
            .header("A2A-Version", "1.0")
            .json(&json!({"jsonrpc":"2.0", "id":"test-id", "method":method, "params":params}))
    }

    async fn reject(&self, http: &Client, token: &str, method: &str, params: Value, code: i64) {
        let response = self
            .rpc(http, method, params)
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let reply: Value = response.json().await.unwrap();
        assert_eq!(reply["id"], "test-id");
        assert_eq!(reply["error"]["code"], code, "{reply}");
        assert!(reply.get("result").is_none());
    }
}

async fn sender(
    host: &GatewayHost,
    home: &Path,
    model: &LocalModel,
    receiver: &Receiver,
) -> GatewayClient {
    // A restarted hosted profile gets a fresh, unguessable mount, even on the same listener.
    fs::write(
        home.join("a2a.json"),
        json!({"outbound":{"worker":{
            "url":receiver.owner.api_base_url(), "token_file":"worker.token"
        }}})
        .to_string(),
    )
    .unwrap();
    let owner = host.start_profile(model.config(home)).await.unwrap();
    native(&owner).await
}

async fn forward(sender: &GatewayClient, method: &str, params: Value) -> Value {
    timeout(
        Duration::from_secs(15),
        sender.request(
            "a2a.forward",
            json!({"peer":"worker", "method":method, "params":params}),
        ),
    )
    .await
    .expect("A2A forwarding timed out")
    .unwrap()
}

fn message(id: &str, text: &str) -> Value {
    json!({"message":{"role":"ROLE_USER", "messageId":id, "parts":[{"text":text}]}})
}

#[cfg(feature = "openai-server")]
#[tokio::test]
async fn peer_card_and_inbound_models_share_the_single_profile_listener() {
    let model = LocalModel::start().await;
    let receiver = Receiver::start(&model).await;
    let home = receiver.home.path();
    assert!(receiver.host.stop_profile(home).await.unwrap());
    let mut config = model.config(home);
    config.inbound_adapter = Some(mercury_openai_plugin::adapter());
    let gateway = mercury_gateway::Gateway::start(config).await.unwrap();
    let http = Client::builder().no_proxy().build().unwrap();
    let base = gateway.http_url();
    let card: Value = http
        .get(format!("{base}{CARD}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(card["supportedInterfaces"][0]["url"], format!("{base}/a2a"));
    let models: Value = http
        .get(format!("{base}/v1/models"))
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(models["data"][0]["id"], "a2a-fixture");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn inbound_requires_an_enabled_profile_bearer_context_and_supported_skill() {
    let model = LocalModel::start().await;
    let http = Client::builder().no_proxy().build().unwrap();
    let receiver = Receiver::start(&model).await;
    let home = TempDir::new().unwrap();
    let disabled = receiver
        .host
        .start_profile(model.config(home.path()))
        .await
        .unwrap();
    let base = disabled.api_base_url();
    for request in [
        http.get(format!("{base}{CARD}")),
        http.post(format!("{base}/a2a")).json(&json!({})),
    ] {
        assert_eq!(
            request.send().await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }
    assert!(receiver.host.stop_profile(home.path()).await.unwrap());

    let send = || {
        receiver.rpc(
            &http,
            "SendMessage",
            message("unauthorized", "must not run"),
        )
    };
    for request in [send(), send().bearer_auth(token())] {
        assert_eq!(
            request.send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let mut wrong_context = message("wrong-context", "must not run");
    wrong_context["message"]["contextId"] = json!(OTHER_CONTEXT);
    receiver
        .reject(&http, &receiver.token, "SendMessage", wrong_context, -32001)
        .await;
    let mut wrong_skill = message("wrong-skill", "must not run");
    wrong_skill["metadata"] = json!({"skillId":"not-advertised"});
    receiver
        .reject(&http, &receiver.token, "SendMessage", wrong_skill, -32004)
        .await;
    assert!(model.state.prompts.lock().unwrap().is_empty());

    // Optional independent SDK proof. Only this subprocess gets the live fixture credentials;
    // it has its own pristine model, unrelated to the delivery and replay assertions below.
    if let Some(script) = std::env::var_os("A2A_INTEROP_SCRIPT") {
        assert!(
            Path::new(&script).is_absolute(),
            "A2A_INTEROP_SCRIPT must be absolute"
        );
        let status = timeout(
            Duration::from_secs(60),
            Command::new(script)
                .env("A2A_BASE_URL", receiver.owner.api_base_url())
                .env("A2A_TOKEN", &receiver.token)
                .env("A2A_CONTEXT_ID", CONTEXT)
                .kill_on_drop(true)
                .status(),
        )
        .await
        .expect("independent A2A client timed out")
        .unwrap();
        assert!(status.success(), "independent A2A client exited {status}");
    }
    assert!(
        receiver
            .host
            .stop_profile(receiver.home.path())
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn expired_binding_cannot_read_or_submit_after_lease_transfer() {
    let model = LocalModel::start().await;
    let mut receiver = Receiver::start(&model).await;
    let home = receiver.home.path();
    assert!(receiver.host.stop_profile(home).await.unwrap());
    let mut config = model.config(home);
    config.hosted_rooms = true;
    let binding = json!({
        "session_id":receiver.session_id, "route_generation":3, "hosted_room":true,
        "token_sha256":hex(digest::digest(&digest::SHA256, receiver.token.as_bytes()).as_ref())
    });
    fs::write(
        home.join("a2a.json"),
        json!({"inbound":[binding]}).to_string(),
    )
    .unwrap();
    receiver.owner = receiver.host.start_profile(config).await.unwrap();
    let owner = native(&receiver.owner).await;
    let route = owner.request("room.handoff", json!({
        "session_id":receiver.session_id, "expected_route_generation":2,
        "request_id":"lease", "lease_seconds":2,
        "peer":{"agent":"worker", "tenant":"fixture", "actor":"worker", "context_id":CONTEXT}
    })).await.unwrap();
    let http = Client::builder().no_proxy().build().unwrap();
    let sent: Value = receiver
        .rpc(&http, "SendMessage", message("lease-1", "leased turn"))
        .bearer_auth(&receiver.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let task = &sent["result"]["task"];
    assert_eq!(task["status"]["state"], "TASK_STATE_COMPLETED", "{sent}");
    let params = json!({"id":task["id"]});
    let expiry = route["hosted_room"]["expires_at_ms"].as_i64().unwrap();
    let remaining = (expiry - chrono::Utc::now().timestamp_millis()).max(0) as u64;
    tokio::time::sleep(Duration::from_millis(remaining + 1)).await;
    receiver
        .reject(&http, &receiver.token, "GetTask", params.clone(), -32001)
        .await;
    let new_route = owner.request("session.handoff", json!({
        "session_id":receiver.session_id, "expected_route_generation":3, "request_id":"return", "peer":null
    })).await.unwrap();
    assert_eq!(new_route["generation"], 4);
    receiver
        .reject(&http, &receiver.token, "GetTask", params, -32001)
        .await;
    receiver
        .reject(
            &http,
            &receiver.token,
            "SendMessage",
            message("late", "must not run"),
            -32001,
        )
        .await;
    assert_eq!(model.state.prompts.lock().unwrap().len(), 1);
    drop(owner);
    assert!(receiver.host.stop_profile(home).await.unwrap());
}

#[tokio::test]
async fn losing_the_synchronous_response_does_not_resubmit_a_running_task() {
    let model = LocalModel::start().await;
    let receiver = Receiver::start(&model).await;
    let send = message("retry-in-flight", "hold-a2a-turn");
    let first = receiver
        .rpc(
            &Client::builder().no_proxy().build().unwrap(),
            "SendMessage",
            send.clone(),
        )
        .bearer_auth(&receiver.token);
    let observer = tokio::spawn(first.send());
    timeout(Duration::from_secs(5), model.state.held.notified())
        .await
        .unwrap();
    observer.abort();
    assert!(observer.await.unwrap_err().is_cancelled());

    let http = Client::builder().no_proxy().build().unwrap();
    let mut retry = send.clone();
    retry["configuration"] = json!({"returnImmediately":true});
    let accepted: Value = receiver
        .rpc(&http, "SendMessage", retry)
        .bearer_auth(&receiver.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let running = &accepted["result"]["task"];
    assert_eq!(running["status"]["state"], "TASK_STATE_WORKING");
    model.state.release.notify_one();
    let completed: Value = receiver
        .rpc(&http, "SendMessage", send)
        .bearer_auth(&receiver.token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let task = &completed["result"]["task"];
    assert!(task["id"].is_string());
    assert_eq!(task["id"], running["id"]);
    assert_eq!(task["artifacts"][0]["parts"][0]["text"], "fixture-result-1");
    assert_eq!(model.state.prompts.lock().unwrap().len(), 1);
    receiver
        .reject(
            &http,
            &receiver.token,
            "CancelTask",
            json!({"id":task["id"]}),
            -32002,
        )
        .await;
    assert!(
        receiver
            .host
            .stop_profile(receiver.home.path())
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn two_gateways_discover_deliver_recover_cancel_and_fence_tasks() {
    let model = LocalModel::start().await;
    let mut receiver = Receiver::start(&model).await;
    let http = Client::builder().no_proxy().build().unwrap();
    let sender_host = host().await;
    let sender_home = TempDir::new().unwrap();
    let token_path = sender_home.path().join("worker.token");
    fs::write(&token_path, &receiver.token).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let client = sender(&sender_host, sender_home.path(), &model, &receiver).await;
    let base = receiver.owner.api_base_url();
    let card: Value = http
        .get(format!("{base}{CARD}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(forward(&client, "Discover", json!({})).await, card);
    let interface = &card["supportedInterfaces"][0];
    assert_eq!(interface["url"], format!("{base}/a2a"));
    assert_eq!(interface["protocolBinding"], "JSONRPC");
    assert_eq!(interface["protocolVersion"], "1.0");
    assert_eq!(card["skills"].as_array().unwrap().len(), 1);
    assert_eq!(card["skills"][0]["id"], "chat");
    assert_eq!(
        card["securitySchemes"]["bearer"]["httpAuthSecurityScheme"]["scheme"],
        "bearer"
    );
    assert!(!card.to_string().contains(&receiver.session_id));

    let mut delivery = message("stable-message", "deliver exactly once");
    delivery["message"]["contextId"] = json!(CONTEXT);
    delivery["metadata"] = json!({"skillId":"chat"});
    let first = forward(&client, "SendMessage", delivery.clone()).await;
    let task = &first["task"];
    assert_eq!(task["contextId"], CONTEXT);
    assert_eq!(task["status"]["state"], "TASK_STATE_COMPLETED");
    assert_eq!(task["artifacts"][0]["parts"][0]["text"], "fixture-result-1");
    let task_id = json!({"id":task["id"].as_str().unwrap()});
    receiver
        .reject(
            &http,
            &receiver.other_token,
            "GetTask",
            task_id.clone(),
            -32001,
        )
        .await;

    drop(client);
    assert!(sender_host.stop_profile(sender_home.path()).await.unwrap());
    assert!(
        receiver
            .host
            .stop_profile(receiver.home.path())
            .await
            .unwrap()
    );
    receiver.owner = receiver
        .host
        .start_profile(model.config(receiver.home.path()))
        .await
        .unwrap();
    // A temporary writer lock is not evidence that a durable task went missing.
    let directory = mercury_library::Library::open(receiver.home.path())
        .unwrap()
        .session(&receiver.session_id)
        .unwrap()
        .directory;
    let (writer, _) = mercury_engine::ConversationWriter::open(&directory).unwrap();
    receiver
        .reject(&http, &receiver.token, "GetTask", task_id.clone(), -32603)
        .await;
    receiver
        .reject(
            &http,
            &receiver.token,
            "SendMessage",
            delivery.clone(),
            -32603,
        )
        .await;
    drop(writer);
    let client = sender(&sender_host, sender_home.path(), &model, &receiver).await;
    let recovered = forward(&client, "GetTask", task_id.clone()).await;
    assert_eq!(recovered["id"], task["id"]);
    assert_eq!(recovered["status"]["state"], "TASK_STATE_COMPLETED");
    assert_eq!(recovered["artifacts"], task["artifacts"]);
    let replay = forward(&client, "SendMessage", delivery.clone()).await;
    assert_eq!(replay["task"]["id"], task["id"]);
    assert_eq!(replay["task"]["artifacts"], task["artifacts"]);
    delivery["message"]["parts"][0]["text"] = json!("conflicting retry");
    receiver
        .reject(&http, &receiver.token, "SendMessage", delivery, -32602)
        .await;
    {
        let prompts = model.state.prompts.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("deliver exactly once"));
    }

    // The model cannot produce a successful reply until after CancelTask returns.
    let mut held = message("cancel-message", "hold-a2a-turn");
    held["configuration"] = json!({"returnImmediately":true});
    let active = forward(&client, "SendMessage", held).await;
    let active_id = json!({"id":active["task"]["id"].as_str().unwrap()});
    assert_ne!(active_id, task_id);
    assert_eq!(active["task"]["contextId"], CONTEXT);
    timeout(Duration::from_secs(5), model.state.held.notified())
        .await
        .expect("turn never reached model");
    receiver
        .reject(
            &http,
            &receiver.other_token,
            "CancelTask",
            active_id.clone(),
            -32001,
        )
        .await;
    let canceled = forward(&client, "CancelTask", active_id.clone()).await;
    model.state.release.notify_one();
    assert_eq!(canceled["id"], active_id["id"]);
    assert_eq!(canceled["status"]["state"], "TASK_STATE_CANCELED");
    let terminal = forward(&client, "GetTask", active_id).await;
    assert_eq!(terminal["status"]["state"], "TASK_STATE_CANCELED");

    let owner = native(&receiver.owner).await;
    owner
        .request("session.resume", json!({"session_id":receiver.session_id}))
        .await
        .unwrap();
    let route = owner
        .request(
            "session.handoff",
            json!({
                "session_id":receiver.session_id, "expected_route_generation":2,
                "request_id":"back-to-native", "peer":null
            }),
        )
        .await
        .unwrap();
    assert_eq!(route["generation"], 3);
    receiver
        .reject(&http, &receiver.token, "GetTask", task_id, -32001)
        .await;
    receiver
        .reject(
            &http,
            &receiver.token,
            "SendMessage",
            message("stale", "must not run"),
            -32001,
        )
        .await;
    assert_eq!(model.state.prompts.lock().unwrap().len(), 2);
    drop(owner);
    drop(client);
    assert!(sender_host.stop_profile(sender_home.path()).await.unwrap());
    assert!(
        receiver
            .host
            .stop_profile(receiver.home.path())
            .await
            .unwrap()
    );
}
