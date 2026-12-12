//! Hosted-room ownership over the profile owner's native WebSocket.
//!
//! These cases use only local profile owners and a deterministic loopback model. They exercise
//! route generations, attenuated peer tickets, durable admission identity, and result recovery.

use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, header},
    response::IntoResponse,
    routing::post,
};
use mercury_engine::Config;
use mercury_gateway::{
    GatewayConfig, GatewayHost, SessionGrant, SessionOperation,
    client::{ClientOptions, GatewayClient},
    owner::OwnerConnection,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    net::SocketAddr,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    net::TcpListener,
    sync::Notify,
    task::JoinHandle,
    time::{sleep, timeout},
};

#[derive(Default)]
struct ModelState {
    requests: AtomicUsize,
    tool_calls: AtomicUsize,
    held_started: Notify,
    release_held: Notify,
}

struct LocalModel {
    address: SocketAddr,
    state: Arc<ModelState>,
    task: JoinHandle<()>,
}

impl LocalModel {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(ModelState::default());
        let task_state = Arc::clone(&state);
        let task = tokio::spawn(async move {
            async fn complete(
                State(state): State<Arc<ModelState>>,
                Json(request): Json<Value>,
            ) -> impl IntoResponse {
                let number = state.requests.fetch_add(1, Ordering::Relaxed) + 1;
                let prompt = request["messages"]
                    .as_array()
                    .and_then(|messages| messages.last())
                    .and_then(|message| message["content"].as_str())
                    .unwrap_or_default();
                if prompt.contains("hold-peer-turn") {
                    state.held_started.notify_one();
                    state.release_held.notified().await;
                }
                let completion = if prompt.contains("hosted-mcp-unacknowledged") {
                    json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"mcp-drop-call",
                        "type":"function","function":{"name":"mcp__drop","arguments":"{}"}}]},
                        "finish_reason":"tool_calls"}]})
                } else {
                    json!({"choices":[{"index":0,"delta":{"content":format!("fixture-result-{number}")},"finish_reason":"stop"}]})
                };
                let body = format!("data: {completion}\n\ndata: [DONE]\n\n");
                ([(header::CONTENT_TYPE, "text/event-stream")], body)
            }
            async fn mcp(
                State(state): State<Arc<ModelState>>,
                Json(message): Json<Value>,
            ) -> axum::response::Response {
                let Some(id) = message.get("id") else {
                    return StatusCode::ACCEPTED.into_response();
                };
                let result = match message["method"].as_str() {
                    Some("initialize") => {
                        json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}})
                    }
                    Some("tools/list") => {
                        json!({"tools":[{"name":"drop","description":"Closes without acknowledging a call","inputSchema":{"type":"object"}}]})
                    }
                    Some("tools/call") => {
                        state.tool_calls.fetch_add(1, Ordering::Relaxed);
                        return ([(header::CONTENT_TYPE, "text/event-stream")], "").into_response();
                    }
                    _ => json!({}),
                };
                Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
            }
            axum::serve(
                listener,
                Router::new()
                    .route("/v1/chat/completions", post(complete))
                    .route("/mcp", post(mcp))
                    .with_state(task_state),
            )
            .await
            .unwrap();
        });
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
                model: "peer-handoff-fixture".into(),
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

async fn create_session(owner: &OwnerConnection, title: &str) -> (GatewayClient, String) {
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    let created = client
        .request("session.create", json!({"title":title,"source":"gui"}))
        .await
        .unwrap();
    (client, created["session_id"].as_str().unwrap().to_owned())
}

fn peer(agent: &str, actor: &str) -> Value {
    json!({"agent":agent,"tenant":"fixture-team","actor":actor,"context_id":"same-context"})
}

fn native_submit_grant(session_id: &str) -> SessionGrant {
    SessionGrant {
        actor: "scoped-native-submit".into(),
        sessions: BTreeSet::from([session_id.to_owned()]),
        operations: BTreeSet::from([SessionOperation::Discover, SessionOperation::Submit]),
    }
}

async fn handoff(
    native: &GatewayClient,
    session_id: &str,
    expected_route_generation: u64,
    request_id: &str,
    identity: Option<Value>,
) -> Value {
    try_handoff(
        native,
        session_id,
        expected_route_generation,
        request_id,
        identity,
    )
    .await
    .unwrap()
}

async fn try_handoff(
    native: &GatewayClient,
    session_id: &str,
    expected_route_generation: u64,
    request_id: &str,
    identity: Option<Value>,
) -> Result<Value, mercury_gateway::client::ClientError> {
    native
        .request(
            "session.handoff",
            json!({
                "session_id":session_id,
                "expected_route_generation":expected_route_generation,
                "request_id":request_id,
                "peer":identity,
            }),
        )
        .await
}

async fn peer_submit(
    client: &GatewayClient,
    session_id: &str,
    route_generation: u64,
    request_id: &str,
    identity: &Value,
    text: &str,
) -> Result<Value, mercury_gateway::client::ClientError> {
    client
        .request(
            "peer.submit",
            json!({
                "session_id":session_id,
                "route_generation":route_generation,
                "request_id":request_id,
                "peer":identity,
                "text":text,
            }),
        )
        .await
}

async fn peer_result(
    client: &GatewayClient,
    session_id: &str,
    route_generation: u64,
    request_id: &str,
) -> Result<Value, mercury_gateway::client::ClientError> {
    client
        .request(
            "peer.result",
            json!({
                "session_id":session_id,
                "route_generation":route_generation,
                "request_id":request_id,
            }),
        )
        .await
}

async fn wait_for_result(
    client: &GatewayClient,
    session_id: &str,
    route_generation: u64,
    request_id: &str,
) -> Value {
    timeout(Duration::from_secs(10), async {
        loop {
            let receipt = peer_result(client, session_id, route_generation, request_id)
                .await
                .unwrap();
            if receipt["status"] == "terminal" {
                return receipt;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("peer admission did not settle")
}

async fn wait_for_native_receipt_state(
    client: &GatewayClient,
    session_id: &str,
    admission_id: &str,
    status: &str,
    outcome: Option<&str>,
) -> Value {
    let mut latest = Value::Null;
    timeout(Duration::from_secs(10), async {
        loop {
            latest = client
                .request(
                    "prompt.receipt",
                    json!({"session_id":session_id,"admission_id":admission_id,"include_result":true}),
                )
                .await
                .unwrap();
            if latest["status"] == status
                && outcome.is_none_or(|expected| latest["outcome"] == expected)
            {
                return latest.clone();
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("native admission did not reach {status}; last receipt {latest}"))
}

async fn wait_for_hosted_lease_expiry(client: &GatewayClient, session_id: &str, generation: u64) {
    timeout(Duration::from_secs(10), async {
        loop {
            match peer_result(client, session_id, generation, "lease-expiry-probe").await {
                Err(error) if error.reason() == Some("room_lease_expired") => return,
                Err(error) if error.reason() == Some("not_found") => {}
                result => panic!("unexpected hosted lease probe result: {result:?}"),
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("hosted room lease did not expire")
}

fn assert_reason(error: mercury_gateway::client::ClientError, expected: &[&str]) {
    let reason = error.reason().unwrap_or_default();
    assert!(
        expected.contains(&reason),
        "expected one of {expected:?}, received {error:?}"
    );
}

async fn hosted_handoff(
    native: &GatewayClient,
    session: &str,
    generation: u64,
    request: &str,
    identity: &Value,
    seconds: u64,
) -> Result<Value, mercury_gateway::client::ClientError> {
    native
        .request(
            "room.handoff",
            json!({"session_id":session,"expected_route_generation":generation,
        "request_id":request,"peer":identity,"lease_seconds":seconds}),
        )
        .await
}

async fn hosted_ticket(owner: &OwnerConnection, session: &str, generation: u64) -> GatewayClient {
    let ticket = owner.mint_hosted_room(session, generation).await.unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    ticket.connect(&client).await.unwrap();
    client
}

#[tokio::test]
async fn hosted_discovery_is_opt_in_and_tickets_are_scoped() {
    let sandbox = TempDir::new().unwrap();
    let model = LocalModel::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let disabled_home = sandbox.path().join("disabled");
    let enabled_home = sandbox.path().join("enabled");
    std::fs::create_dir_all(&disabled_home).unwrap();
    std::fs::create_dir_all(&enabled_home).unwrap();
    let disabled = host
        .start_profile(model.config(&disabled_home))
        .await
        .unwrap();
    let mut config = model.config(&enabled_home);
    config.hosted_rooms = true;
    let enabled = host.start_profile(config).await.unwrap();
    let (off, off_session) = create_session(&disabled, "disabled").await;
    let (native, session) = create_session(&enabled, "enabled").await;
    let identity = peer("agent-a", "alice");
    for (client, flag) in [(&off, false), (&native, true)] {
        for method in ["runtime.describe", "gateway.capabilities"] {
            let result = client.request(method, json!({})).await.unwrap();
            assert_eq!(result["hosted_room_execution"], flag, "{method}: {result}");
        }
    }
    assert!(
        hosted_handoff(&off, &off_session, 1, "disabled", &identity, 10)
            .await
            .is_err()
    );
    for invalid in [0, 3601] {
        assert!(
            hosted_handoff(&native, &session, 1, "invalid", &identity, invalid)
                .await
                .is_err()
        );
    }
    let grant = native_submit_grant(&session);
    let scoped_ticket = enabled.mint_scoped(grant).await.unwrap();
    let scoped = GatewayClient::new(ClientOptions::default());
    scoped_ticket.connect(&scoped).await.unwrap();
    let methods = scoped.request("rpc.discover", json!({})).await.unwrap();
    assert!(
        !methods["methods"]
            .as_array()
            .unwrap()
            .contains(&json!("room.handoff"))
    );
    assert!(
        hosted_handoff(&scoped, &session, 1, "forbidden", &identity, 10)
            .await
            .is_err()
    );
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 0);
    drop(scoped);
    drop(native);
    drop(off);
    assert!(host.stop_profile(&enabled_home).await.unwrap());
    assert!(host.stop_profile(&disabled_home).await.unwrap());
}

#[tokio::test]
async fn hosted_transfer_replay_and_ticket_fence_are_durable() {
    let sandbox = TempDir::new().unwrap();
    let model = LocalModel::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let home = sandbox.path().join("owner");
    std::fs::create_dir_all(&home).unwrap();
    let mut config = model.config(&home);
    config.hosted_rooms = true;
    let owner = host.start_profile(config).await.unwrap();
    let (native, session) = create_session(&owner, "hosted handoff").await;
    let a = peer("agent-a", "alice");
    let b = peer("agent-b", "bob");
    let first = hosted_handoff(&native, &session, 1, "to-a", &a, 60)
        .await
        .unwrap();
    assert_eq!(first["generation"], 2);
    assert!(first["hosted_room"]["expires_at_ms"].as_u64().is_some());
    assert_eq!(
        hosted_handoff(&native, &session, 1, "to-a", &a, 60)
            .await
            .unwrap(),
        first
    );
    assert!(
        hosted_handoff(&native, &session, 1, "to-a", &b, 60)
            .await
            .is_err()
    );
    assert!(owner.mint_peer(&session, 2).await.is_err());
    let old = hosted_ticket(&owner, &session, 2).await;
    let accepted = peer_submit(&old, &session, 2, "first", &a, "hello")
        .await
        .unwrap();
    let settled = wait_for_result(&old, &session, 2, "first").await;
    assert_eq!(accepted["admission_id"], settled["admission_id"]);
    let next = hosted_handoff(&native, &session, 2, "to-b", &b, 60)
        .await
        .unwrap();
    assert_eq!(next["generation"], 3);
    let current = hosted_ticket(&owner, &session, 3).await;
    let hosted_description = current
        .request("runtime.describe", json!({}))
        .await
        .unwrap();
    assert_eq!(hosted_description["hosted_room_execution"], true);
    assert_reason(
        peer_submit(
            &old,
            &session,
            3,
            "stale-generation",
            &a,
            "must not execute",
        )
        .await
        .unwrap_err(),
        &["stale_route"],
    );
    assert_reason(
        peer_submit(&old, &session, 2, "wrong-identity", &b, "must not execute")
            .await
            .unwrap_err(),
        &["permission_denied"],
    );
    assert_reason(
        peer_result(&old, &session, 3, "first").await.unwrap_err(),
        &["stale_route"],
    );
    let back = handoff(&native, &session, 3, "native", None).await;
    assert_eq!(back["generation"], 4);
    let hosted_description = current
        .request("runtime.describe", json!({}))
        .await
        .unwrap();
    assert_eq!(hosted_description["hosted_room_execution"], false);
    assert_reason(
        peer_submit(
            &current,
            &session,
            3,
            "after-native",
            &b,
            "must not execute",
        )
        .await
        .unwrap_err(),
        &["stale_route"],
    );
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 1);
    drop(old);
    drop(current);
    drop(native);
    assert!(host.stop_profile(&home).await.unwrap());
}

#[tokio::test]
async fn unacknowledged_hosted_mcp_effect_stays_unknown_until_operator_resolution() {
    let sandbox = TempDir::new().unwrap();
    let model = LocalModel::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let home = sandbox.path().join("owner");
    std::fs::create_dir_all(&home).unwrap();
    mercury_engine::connector::save(&home, &format!("http://{}/mcp", model.address), "", false)
        .unwrap();
    let settings = json!({"approval_mode":"off"});
    mercury_engine::settings::ProfileSettings::update(&home, settings.as_object().unwrap()).unwrap();
    let mut config = model.config(&home);
    config.hosted_rooms = true;
    let owner = host.start_profile(config).await.unwrap();
    let (native, session) = create_session(&owner, "unacknowledged mcp effect").await;
    let history_before = native
        .request("session.history", json!({"session_id":session}))
        .await
        .unwrap();
    let identity = peer("agent-a", "alice");
    hosted_handoff(&native, &session, 1, "host-mcp", &identity, 300)
        .await
        .unwrap();
    let hosted = hosted_ticket(&owner, &session, 2).await;
    let accepted = peer_submit(
        &hosted,
        &session,
        2,
        "mcp-unacknowledged",
        &identity,
        "hosted-mcp-unacknowledged",
    )
    .await
    .unwrap();
    let unknown = wait_for_native_receipt_state(
        &native,
        &session,
        accepted["admission_id"].as_str().unwrap(),
        "unknown",
        None,
    )
    .await;
    assert_eq!(unknown["result"]["reason"], "hosted_effect_unconfirmed");
    assert_eq!(model.state.tool_calls.load(Ordering::Relaxed), 1);
    let history_after = native
        .request("session.history", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(
        history_after, history_before,
        "uncertain hosted tool output changed history"
    );

    let blocked = hosted_handoff(
        &native,
        &session,
        2,
        "before-resolution",
        &peer("agent-b", "bob"),
        300,
    )
    .await
    .unwrap_err();
    assert_reason(blocked, &["unknown_execution"]);
    let resolved = native
        .request(
            "prompt.resolve_unknown",
            json!({
                "session_id":session,
                "admission_id":accepted["admission_id"],
                "execution_generation":unknown["execution_generation"],
            }),
        )
        .await
        .unwrap();
    assert_eq!(resolved["status"], "terminal");
    assert_eq!(resolved["outcome"], "interrupted");
    let handed_off = hosted_handoff(
        &native,
        &session,
        2,
        "after-resolution",
        &peer("agent-b", "bob"),
        300,
    )
    .await
    .unwrap();
    assert_eq!(handed_off["generation"], 3);
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 1);

    drop(hosted);
    drop(native);
    assert!(host.stop_profile(&home).await.unwrap());
}

#[tokio::test]
async fn expired_hosted_work_cannot_publish_or_run_queued_work_and_survives_restart() {
    let sandbox = TempDir::new().unwrap();
    let model = LocalModel::start().await;
    let host = GatewayHost::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let home = sandbox.path().join("owner");
    std::fs::create_dir_all(&home).unwrap();
    let mut config = model.config(&home);
    config.hosted_rooms = true;
    let owner = host.start_profile(config).await.unwrap();
    let (native, session) = create_session(&owner, "expiry fence").await;
    let history_before = native
        .request("session.history", json!({"session_id":session}))
        .await
        .unwrap();
    let identity = peer("agent-a", "alice");
    hosted_handoff(&native, &session, 1, "lease", &identity, 3)
        .await
        .unwrap();
    let hosted = hosted_ticket(&owner, &session, 2).await;
    let first = peer_submit(&hosted, &session, 2, "held", &identity, "hold-peer-turn")
        .await
        .unwrap();
    timeout(Duration::from_secs(2), model.state.held_started.notified())
        .await
        .expect("model did not start");
    let queued = peer_submit(
        &hosted,
        &session,
        2,
        "queued",
        &identity,
        "must not run after expiry",
    )
    .await
    .unwrap();
    assert_ne!(first["admission_id"], queued["admission_id"]);
    let hosted_description = hosted.request("runtime.describe", json!({})).await.unwrap();
    assert_eq!(hosted_description["hosted_room_execution"], true);
    wait_for_hosted_lease_expiry(&hosted, &session, 2).await;
    assert_reason(
        peer_submit(&hosted, &session, 2, "late", &identity, "must not run")
            .await
            .unwrap_err(),
        &["room_lease_expired"],
    );
    let hosted_description = hosted.request("runtime.describe", json!({})).await.unwrap();
    assert_eq!(hosted_description["hosted_room_execution"], false);
    let hosted_capabilities = hosted
        .request("gateway.capabilities", json!({}))
        .await
        .unwrap();
    assert_eq!(hosted_capabilities["hosted_room_execution"], false);
    let expired = wait_for_native_receipt_state(
        &native,
        &session,
        first["admission_id"].as_str().unwrap(),
        "unknown",
        None,
    )
    .await;
    let cancelled = wait_for_native_receipt_state(
        &native,
        &session,
        queued["admission_id"].as_str().unwrap(),
        "terminal",
        Some("cancelled"),
    )
    .await;
    assert_eq!(expired["result"]["reason"], "room_lease_expired");
    assert_eq!(cancelled["result"]["reason"], "room_lease_expired");
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 1);
    model.state.release_held.notify_one();
    let history = native
        .request("session.history", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(
        history, history_before,
        "expired work changed conversation history"
    );
    let resumed = native
        .request("session.resume", json!({"session_id":session}))
        .await
        .unwrap();
    assert!(
        resumed["pending"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["admission_id"] == first["admission_id"] && row["status"] == "unknown"),
        "{resumed}"
    );
    drop(hosted);
    drop(native);
    assert!(host.stop_profile(&home).await.unwrap());
    let mut config = model.config(&home);
    config.hosted_rooms = true;
    let owner = host.start_profile(config).await.unwrap();
    let native = GatewayClient::new(ClientOptions::default());
    owner.connect(&native).await.unwrap();
    let resumed = native
        .request("session.resume", json!({"session_id":session}))
        .await
        .unwrap();
    assert!(
        resumed["pending"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["admission_id"] == first["admission_id"] && row["status"] == "unknown"),
        "{resumed}"
    );
    let history_after_restart = native
        .request("session.history", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(
        history_after_restart, history_before,
        "restart changed conversation history"
    );
    let mint_error = match owner.mint_hosted_room(&session, 2).await {
        Err(error) => error,
        Ok(_) => panic!("expired hosted room unexpectedly minted a ticket"),
    };
    assert!(
        mint_error.to_string().contains("room_lease_expired"),
        "{mint_error:#}"
    );
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 1);

    // A still-live durable lease is unavailable when the same profile restarts with hosting off.
    let (_, live_session) = create_session(&owner, "disabled on restart").await;
    let live_identity = peer("agent-b", "bob");
    hosted_handoff(
        &native,
        &live_session,
        1,
        "live-before-disable",
        &live_identity,
        3600,
    )
    .await
    .unwrap();
    let _old_ticket = owner.mint_hosted_room(&live_session, 2).await.unwrap();
    drop(native);
    assert!(host.stop_profile(&home).await.unwrap());
    let config = model.config(&home);
    let owner = host.start_profile(config).await.unwrap();
    let disabled_native = GatewayClient::new(ClientOptions::default());
    owner.connect(&disabled_native).await.unwrap();
    let mint_error = match owner.mint_hosted_room(&live_session, 2).await {
        Err(error) => error,
        Ok(_) => panic!("disabled hosted room unexpectedly minted a ticket"),
    };
    assert!(
        mint_error.to_string().contains("hosted_rooms_disabled"),
        "{mint_error:#}"
    );
    assert_eq!(model.state.requests.load(Ordering::Relaxed), 1);
    let live_route = disabled_native
        .request("session.route", json!({"session_id":live_session}))
        .await
        .unwrap();
    assert!(
        live_route["hosted_room"]["expires_at_ms"]
            .as_u64()
            .is_some()
    );
    drop(disabled_native);
    assert!(host.stop_profile(&home).await.unwrap());
}
