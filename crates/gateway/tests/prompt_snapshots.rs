#[path = "prompt_snapshots/archive.rs"]
mod archive;
mod support;

use axum::{Json, Router, extract::State, http::header, routing::post};
use mercury_engine::settings::ProfileSettings;
use mercury_gateway::client::{ClientMessage, ClientOptions, GatewayClient};
use serde_json::{Value, json};
use std::{
    future::IntoFuture,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, sync::broadcast, time::timeout};

#[path = "prompt_snapshots/prepared.rs"]
mod prepared;

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn launch(root: &Path, base_url: &str) -> Process {
    launch_with_key(root, base_url, None)
}
fn launch_with_key(root: &Path, base_url: &str, key: Option<&str>) -> Process {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"));
    command.env_remove("MERCURY_API_KEY");
    if let Some(key) = key {
        command.env("MERCURY_API_KEY", key);
    }
    Process(
        command
            .args([
                "gateway",
                "run",
                "--ephemeral-token",
                "--port",
                "0",
                "--data-dir",
            ])
            .arg(root)
            .env("MERCURY_BASE_URL", base_url)
            .env("MERCURY_MODEL", "snapshot-fixture")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    )
}

async fn model(
    State(requests): State<Arc<Mutex<Vec<Value>>>>,
    Json(request): Json<Value>,
) -> ([(header::HeaderName, &'static str); 1], String) {
    requests.lock().unwrap().push(request.clone());
    let last = request["messages"].as_array().unwrap().last().unwrap();
    let (delta, finish) = if last["role"] == "user"
        && last["content"]
            .as_str()
            .is_some_and(|s| s.contains("invoke revoked clock"))
    {
        (
            json!({"tool_calls":[{"index":0,"id":"revoked-clock","function":{"name":"get_current_time","arguments":"{}"}}]}),
            "tool_calls",
        )
    } else {
        (json!({"content":"fixture complete"}), "stop")
    };
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
        ),
    )
}

async fn event(events: &mut broadcast::Receiver<ClientMessage>, kind: &str) -> Value {
    timeout(Duration::from_secs(30), async {
        loop {
            if let ClientMessage::Event(event) = events.recv().await.unwrap()
                && event["type"] == kind
            {
                break event;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected {kind}"))
}

async fn turn(client: &GatewayClient, session_id: &str, submission_id: &str, text: &str) {
    let mut events = client.subscribe();
    client
        .request(
            "prompt.submit",
            json!({"session_id":session_id,"submission_id":submission_id,"text":text}),
        )
        .await
        .unwrap();
    let complete = event(&mut events, "message.complete").await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
}

fn stable(request: &Value) -> (Value, Value) {
    (request["messages"][0].clone(), request["tools"].clone())
}
fn has_clock(request: &Value) -> bool {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == "get_current_time")
}

#[tokio::test]
async fn private_owner_pins_provider_prefix_until_explicit_refresh() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("SOUL.md"), "Initial soul canary.").unwrap();
    ProfileSettings::update(
        root.path(),
        json!({"clock_tools":true,"memory_provider":"off","mcp_tools":false,"approval_mode":"manual"})
            .as_object()
            .unwrap(),
    )
    .unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let provider = tokio::spawn(
        axum::serve(
            listener,
            Router::new()
                .route("/v1/chat/completions", post(model))
                .with_state(requests.clone()),
        )
        .into_future(),
    );
    let base_url = format!("http://{address}/v1");
    let mut process = launch(root.path(), &base_url);
    let connection = support::wait_for_owner(root.path(), Duration::from_secs(10)).await;
    let client = GatewayClient::new(ClientOptions::default());
    connection.connect(&client).await.unwrap();
    let session_id = client
        .request("session.create", json!({"source":"gui"}))
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let long_first_turn = format!("first snapshot turn {}", "material ".repeat(250));
    turn(&client, &session_id, "initial", &long_first_turn).await;
    let initial = requests.lock().unwrap()[0].clone();
    assert!(
        initial["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Initial soul canary.")
    );
    assert!(has_clock(&initial));
    let noop = client
        .request("session.compress", json!({"session_id":session_id}))
        .await
        .unwrap();
    assert_eq!(noop["status"], "noop");

    std::fs::write(root.path().join("SOUL.md"), "Updated soul canary.").unwrap();
    let mut events = client.subscribe();
    client
        .request(
            "prompt.submit",
            json!({"session_id":session_id,"submission_id":"revoked","text":"invoke revoked clock"}),
        )
        .await
        .unwrap();
    let approval = event(&mut events, "approval.request").await;
    let busy = client
        .request("session.context.refresh", json!({"session_id":session_id}))
        .await
        .unwrap_err();
    assert_eq!(busy.reason(), Some("session_busy"));
    ProfileSettings::update(
        root.path(),
        json!({"clock_tools":false}).as_object().unwrap(),
    )
    .unwrap();
    client
        .request(
            "approval.respond",
            json!({
                "session_id":session_id,
                "prompt_id":approval["payload"]["prompt_id"],
                "execution_generation":approval["execution_generation"],
                "choice":"once",
            }),
        )
        .await
        .unwrap();
    let complete = event(&mut events, "message.complete").await;
    assert_eq!(complete["payload"]["status"], "complete", "{complete}");
    {
        let seen = requests.lock().unwrap();
        assert_eq!(stable(&seen[1]), stable(&initial));
        assert_eq!(stable(&seen[2]), stable(&initial));
        let result = seen[2]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["tool_call_id"] == "revoked-clock")
            .unwrap();
        let body = result["content"].as_str().unwrap().to_lowercase();
        assert!(
            body.contains("denied") || body.contains("unavailable") || body.contains("disabled"),
            "{result}"
        );
        assert!(!body.contains("\"utc\""), "clock executed: {result}");
    }
    let workspace = root
        .path()
        .join("sessions")
        .join(&session_id)
        .join("workspace");
    std::fs::write(workspace.join("context.txt"), "Turn-only file canary.").unwrap();
    turn(
        &client,
        &session_id,
        "reference",
        "Inspect @file:context.txt",
    )
    .await;
    {
        let seen = requests.lock().unwrap();
        let request = seen.last().unwrap();
        assert_eq!(stable(request), stable(&initial));
        assert!(
            !request["messages"][0]
                .to_string()
                .contains("Turn-only file canary.")
        );
        assert!(
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["role"] == "user"
                    && message.to_string().contains("Turn-only file canary."))
        );
    }
    client.close();
    connection.stop().await.unwrap();
    process.0.wait().unwrap();

    let _restarted_process = launch(root.path(), &base_url);
    let restarted = support::wait_for_owner(root.path(), Duration::from_secs(10)).await;
    let client = GatewayClient::new(ClientOptions::default());
    restarted.connect(&client).await.unwrap();
    assert!(
        client
            .request("session.context.refresh", json!({"session_id":session_id}))
            .await
            .is_err(),
        "unattached session must reject refresh"
    );
    client
        .request("session.resume", json!({"session_id":session_id}))
        .await
        .unwrap();
    turn(&client, &session_id, "restart", "after restart").await;
    assert_eq!(
        stable(requests.lock().unwrap().last().unwrap()),
        stable(&initial)
    );
    let refresh = client
        .request("session.context.refresh", json!({"session_id":session_id}))
        .await
        .unwrap();
    assert_eq!(refresh["status"], "refresh_pending");
    turn(&client, &session_id, "refresh", "after refresh").await;
    let refreshed = requests.lock().unwrap().last().unwrap().clone();
    assert!(
        refreshed["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Updated soul canary.")
    );
    assert!(!has_clock(&refreshed));
    assert_ne!(stable(&refreshed), stable(&initial));
    std::fs::write(root.path().join("SOUL.md"), "Compressed soul canary.").unwrap();
    // The opt-in covers only the signed-in subscription. This endpoint keeps the local summary.
    ProfileSettings::update(
        root.path(),
        json!({"subscription_compaction":true}).as_object().unwrap(),
    )
    .unwrap();
    let compressed = client
        .request("session.compress", json!({"session_id":session_id}))
        .await
        .unwrap();
    assert_eq!(compressed["status"], "compressed", "{compressed}");
    assert_eq!(compressed["checkpoint"], false);
    assert!(
        compressed["summary"]["headline"]
            .as_str()
            .unwrap()
            .starts_with("Summarized ")
    );
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| !request.to_string().contains("compaction_trigger"))
    );
    turn(&client, &session_id, "compressed", "after compression").await;
    let after_compression = requests.lock().unwrap().last().unwrap().clone();
    assert!(
        after_compression["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Compressed soul canary.")
    );
    assert!(!has_clock(&after_compression));
    client
        .request(
            "catalog.session.set",
            json!({"session_id":session_id,"archived":true}),
        )
        .await
        .unwrap();
    assert!(
        client
            .request("session.context.refresh", json!({"session_id":session_id}))
            .await
            .is_err(),
        "archived session must reject refresh"
    );

    client.close();
    restarted.stop().await.unwrap();
    provider.abort();
}
