mod support;

use axum::{
    Json, Router, body::Body, extract::State, http::header, response::Response, routing::post,
};
use hermes_engine::Config;
use hermes_gateway::{
    client::{ClientOptions, GatewayClient},
    owner::OwnerConnection,
};
use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    net::TcpListener,
    sync::Notify,
    time::{sleep, timeout},
};

#[derive(Default)]
struct Model {
    requests: Mutex<Vec<Value>>,
    holding: AtomicBool,
    release: Notify,
}
async fn answer(State(model): State<Arc<Model>>, Json(request): Json<Value>) -> Response {
    let text = request["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    model.requests.lock().unwrap().push(request);
    if text == "hold user turn" {
        model.holding.store(true, Ordering::SeqCst);
        model.release.notified().await;
    }
    let content = if let Some(input) = text.strip_prefix("Evaluate this session goal.\n") {
        // Echo the revision and find every criterion met, as a judge reading a
        // reply with evidence for all of them would.
        let input: Value = serde_json::from_str(input).unwrap();
        let met: Vec<_> = input["criteria"]
            .as_array()
            .unwrap()
            .iter()
            .map(|criterion| json!({"criterion":criterion["criterion"],"evidence":"fixture output"}))
            .collect();
        json!({"verdict":"complete","revision":input["revision"],"met":met,"reason":"Fixture evidence"})
            .to_string()
            .leak()
    } else if text.starts_with("Evaluate this session loop stop condition.") {
        r#"{"verdict":"complete","reason":"The fixture condition was met"}"#
    } else if text.contains("marker fixture") {
        "Finished.\nLOOP_COMPLETE"
    } else {
        "Fixture reply"
    };
    let frame = json!({"choices":[{"index":0,"delta":{"content":content},"finish_reason":"stop"}]});
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from(format!("data: {frame}\n\ndata: [DONE]\n\n")))
        .unwrap()
}
async fn fixture() -> (Arc<Model>, Config, tokio::task::JoinHandle<()>) {
    let model = Arc::new(Model::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let router = Router::new()
        .route("/v1/chat/completions", post(answer))
        .with_state(model.clone());
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (
        model,
        Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url,
            model: "fixture".into(),
            api_key: String::new(),
        },
        task,
    )
}
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn launch(root: &Path, config: &Config) -> Process {
    Process(
        Command::new(env!("CARGO_BIN_EXE_hermes-gateway"))
            .args([
                "gateway",
                "run",
                "--ephemeral-token",
                "--port",
                "0",
                "--data-dir",
            ])
            .arg(root)
            .env("HERMES_RUST_BASE_URL", &config.base_url)
            .env("HERMES_RUST_MODEL", &config.model)
            .env_remove("HERMES_RUST_API_KEY")
            .env_remove("HERMES_RUST_PROVIDER_KIND")
            .env_remove("HERMES_RUST_CLIPROXYAPI_SETTINGS")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    )
}
async fn connect(owner: &OwnerConnection) -> GatewayClient {
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    client
}
async fn command(client: &GatewayClient, sid: &str, text: &str) -> Value {
    let response = client
        .request("slash.exec", json!({"session_id":sid,"command":text}))
        .await
        .unwrap();
    assert_eq!(response["type"], "exec");
    assert!(response["output"].is_string());
    assert!(response["result"]["output"].is_string());
    response["result"]["loop"].clone()
}
async fn wait_status(client: &GatewayClient, sid: &str, status: &str, runs: u64) -> Value {
    let mut latest = Value::Null;
    timeout(Duration::from_secs(12), async {
        loop {
            latest = command(client, sid, "/loop status").await;
            if latest["status"] == status && latest["runs"] == runs {
                break latest.clone();
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("loop did not reach {status} after {runs} runs: {latest}"))
}

async fn wait_queued_wakeup(client: &GatewayClient, sid: &str, loop_id: &Value) -> Value {
    timeout(Duration::from_secs(12), async {
        loop {
            let info = client
                .request("session.info", json!({"session_id":sid}))
                .await
                .unwrap();
            if let Some(row) = info["pending"].as_array().unwrap().iter().find(|row| {
                row["status"] == "queued" && row["loop_occurrence"]["loop_id"] == *loop_id
            }) {
                break row.clone();
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("loop wakeup was never durably queued")
}
async fn start(root: &TempDir, config: &Config) -> (Process, OwnerConnection) {
    let process = launch(root.path(), config);
    let owner = support::wait_for_owner(root.path(), Duration::from_secs(10)).await;
    (process, owner)
}

#[tokio::test]
async fn interval_tick_waits_for_busy_turn_and_runs_exactly_once_in_session_history() {
    let (model, config, server) = fixture().await;
    let root = TempDir::new().unwrap();
    let (_gateway, owner) = start(&root, &config).await;
    let client = connect(&owner).await;
    let sid = client
        .request("session.create", json!({"source":"tui"}))
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let browser = GatewayClient::new(ClientOptions::default());
    browser
        .connect_native(&owner.origin, &owner.local_token().await.unwrap())
        .await
        .unwrap();
    browser
        .request("session.resume", json!({"session_id":sid}))
        .await
        .unwrap();
    assert!(
        browser
            .request(
                "slash.exec",
                json!({"session_id":sid,"command":"/loop status"})
            )
            .await
            .is_err()
    );
    browser.close();
    client
        .request(
            "prompt.submit",
            json!({"session_id":sid,"text":"hold user turn"}),
        )
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        while !model.holding.load(Ordering::SeqCst) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let state = command(&client, &sid, "/loop 1s loop occurrence --times 1").await;
    assert_eq!(state["status"], "running");
    assert_eq!(state["interval_ms"], 1_000);
    let queued = wait_queued_wakeup(&client, &sid, &state["id"]).await;
    let edit = client
        .request(
            "prompt.replace_queued",
            json!({"session_id":sid,
        "admission_id":queued["admission_id"], "text":"must not replace a loop wakeup"}),
        )
        .await
        .unwrap_err();
    assert_eq!(edit.reason(), Some("loop_managed"));
    assert_eq!(
        model.requests.lock().unwrap().len(),
        1,
        "a tick must not interrupt the held turn"
    );
    model.release.notify_one();
    wait_status(&client, &sid, "completed", 1).await;
    sleep(Duration::from_millis(1200)).await;
    let history = client
        .request("session.history", json!({"session_id":sid}))
        .await
        .unwrap();
    let messages = history["messages"].as_array().unwrap();
    let count = messages
        .iter()
        .filter(|m| {
            m["role"] == "user"
                && m["content"]
                    .as_str()
                    .is_some_and(|s| s.contains("loop occurrence"))
        })
        .count();
    assert_eq!(
        count, 1,
        "the wake belongs to the same session exactly once: {messages:?}"
    );
    client.close();
    owner.stop().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn stopped_or_replaced_queued_tick_cannot_run() {
    for replacement in [false, true] {
        let (model, config, server) = fixture().await;
        let root = TempDir::new().unwrap();
        let (_gateway, owner) = start(&root, &config).await;
        let client = connect(&owner).await;
        let sid = client.request("session.create", json!({})).await.unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        client
            .request(
                "prompt.submit",
                json!({"session_id":sid,"text":"hold user turn"}),
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(5), async {
            while !model.holding.load(Ordering::SeqCst) {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let old = command(&client, &sid, "/loop 1s stale occurrence --times 1").await;
        let queued = wait_queued_wakeup(&client, &sid, &old["id"]).await;
        let changed = if replacement {
            command(&client, &sid, "/loop 1s replacement occurrence --times 1").await
        } else {
            command(&client, &sid, "/loop stop").await
        };
        if replacement {
            assert_ne!(old["id"], changed["id"]);
        } else {
            assert_eq!(changed["status"], "stopped");
        }
        let retired = client
            .request(
                "prompt.receipt",
                json!({"session_id":sid,
            "admission_id":queued["admission_id"], "include_result":true}),
            )
            .await
            .unwrap();
        assert_eq!(retired["status"], "terminal");
        assert_eq!(retired["outcome"], "cancelled");
        model.release.notify_one();
        if replacement {
            wait_status(&client, &sid, "completed", 1).await;
        } else {
            sleep(Duration::from_millis(1500)).await;
        }
        let history = client
            .request("session.history", json!({"session_id":sid}))
            .await
            .unwrap();
        assert!(!history["messages"].to_string().contains("stale occurrence"));
        client.close();
        owner.stop().await.unwrap();
        server.abort();
    }
}

#[tokio::test]
async fn delayed_definition_survives_restart_and_marker_stops_repetition() {
    let (_model, config, server) = fixture().await;
    let root = TempDir::new().unwrap();
    let (_gateway, owner) = start(&root, &config).await;
    let client = connect(&owner).await;
    let sid = client.request("session.create", json!({})).await.unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let params = json!({"session_id":sid,"command":"/loop every 3s marker fixture --later --forever", "request_id":"loop-create-once"});
    let before =
        client.request("slash.exec", params.clone()).await.unwrap()["result"]["loop"].clone();
    assert_eq!(before["runs"], 0);
    assert!(before["next_due_ms"].is_number());
    client.close();
    owner.stop().await.unwrap();
    let (_gateway, owner) = start(&root, &config).await;
    let client = connect(&owner).await;
    client
        .request("session.resume", json!({"session_id":sid}))
        .await
        .unwrap();
    let replay = client.request("slash.exec", params).await.unwrap();
    assert_eq!(before, replay["result"]["loop"]);
    let after = command(&client, &sid, "/loop").await;
    assert_eq!(before["id"], after["id"]);
    let completed = wait_status(&client, &sid, "completed", 1).await;
    assert_eq!(completed["id"], before["id"]);
    sleep(Duration::from_millis(1200)).await;
    assert_eq!(command(&client, &sid, "/loop status").await["runs"], 1);
    client.close();
    owner.stop().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn a_queued_wakeup_reuses_its_admission_after_owner_restart() {
    let (model, config, server) = fixture().await;
    let root = TempDir::new().unwrap();
    let (gateway, owner) = start(&root, &config).await;
    let client = connect(&owner).await;
    let created = client.request("session.create", json!({})).await.unwrap();
    let sid = created["session_id"].as_str().unwrap();
    let user = client
        .request(
            "prompt.submit",
            json!({"session_id":sid,"text":"hold user turn"}),
        )
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        while !model.holding.load(Ordering::SeqCst) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let state = command(&client, sid, "/loop 1s restart occurrence --times 1").await;
    let queued = wait_queued_wakeup(&client, sid, &state["id"]).await;
    client.close();
    owner.stop().await.unwrap();
    drop(gateway);
    model.release.notify_one();

    let (_gateway, owner) = start(&root, &config).await;
    let client = connect(&owner).await;
    client
        .request("session.resume", json!({"session_id":sid}))
        .await
        .unwrap();
    let user = client
        .request(
            "prompt.receipt",
            json!({"session_id":sid,"admission_id":user["admission_id"]}),
        )
        .await
        .unwrap();
    if user["status"] == "unknown" {
        client.request("prompt.resolve_unknown", json!({"session_id":sid,
            "admission_id":user["admission_id"], "execution_generation":user["execution_generation"]})).await.unwrap();
    }
    wait_status(&client, sid, "completed", 1).await;
    let settled = client
        .request(
            "prompt.receipt",
            json!({"session_id":sid,"admission_id":queued["admission_id"]}),
        )
        .await
        .unwrap();
    assert_eq!(settled["outcome"], "complete");
    assert_eq!(settled["loop_occurrence"], queued["loop_occurrence"]);
    assert_eq!(model.requests.lock().unwrap().len(), 2);
    client.close();
    owner.stop().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn an_until_verdict_completes_without_adding_a_judge_turn() {
    let (model, config, server) = fixture().await;
    let root = TempDir::new().unwrap();
    let (_gateway, owner) = start(&root, &config).await;
    let client = connect(&owner).await;
    let created = client.request("session.create", json!({})).await.unwrap();
    let sid = created["session_id"].as_str().unwrap();

    command(
        &client,
        sid,
        "/loop 1s inspect the fixture --until the fixture is ready",
    )
    .await;
    let done = wait_status(&client, sid, "completed", 1).await;
    assert_eq!(done["reason"], "The fixture condition was met");
    assert!(done["next_due_ms"].is_null());
    let history = client
        .request("session.history", json!({"session_id":sid}))
        .await
        .unwrap();
    assert!(
        history["messages"]
            .to_string()
            .contains("inspect the fixture")
    );
    assert!(
        !history["messages"]
            .to_string()
            .contains("Evaluate this session loop stop condition")
    );
    {
        let requests = model.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let judge = requests[1]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(judge.contains("the fixture is ready"), "{judge}");
    }
    client.close();
    owner.stop().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn a_goal_records_evidence_for_each_criterion_and_survives_restart() {
    let (model, config, server) = fixture().await;
    let root = TempDir::new().unwrap();
    let (gateway, owner) = start(&root, &config).await;
    let client = connect(&owner).await;
    let created = client.request("session.create", json!({})).await.unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();
    client
        .request(
            "prompt.submit",
            json!({"session_id":sid,"text":"hold user turn"}),
        )
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        while !model.holding.load(Ordering::SeqCst) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let goal = command(&client, &sid, "/goal ship the fixture").await;
    assert_eq!(goal["goal"]["criteria"][0]["text"], "ship the fixture");
    let revised = command(&client, &sid, "/subgoal the fixture tests pass").await;
    assert_eq!(revised["id"], goal["id"]);
    assert_eq!(revised["goal"]["revision"], 2);

    let other = connect(&owner).await;
    other
        .request("session.resume", json!({"session_id":sid}))
        .await
        .unwrap();
    let seen = command(&other, &sid, "/goal status").await;
    assert_eq!(seen["goal"]["criteria"], revised["goal"]["criteria"]);
    other.close();

    model.release.notify_one();
    let done = wait_status(&client, &sid, "completed", 1).await;
    let criteria = done["goal"]["criteria"].as_array().unwrap();
    assert_eq!(criteria.len(), 2);
    assert!(criteria.iter().all(|criterion| criterion["evidence"]["wakeup"] == 1));
    {
        let requests = model.requests.lock().unwrap();
        let wakeup = requests[1]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(wakeup.contains("2. [open] the fixture tests pass"), "{wakeup}");
    }
    client.close();
    owner.stop().await.unwrap();
    drop(gateway);

    let (_gateway, owner) = start(&root, &config).await;
    let client = connect(&owner).await;
    client
        .request("session.resume", json!({"session_id":sid}))
        .await
        .unwrap();
    let restored = command(&client, &sid, "/goal").await;
    assert_eq!(restored["goal"], done["goal"]);
    assert_eq!(restored["status"], "completed");
    let cleared = command(&client, &sid, "/goal clear").await;
    assert_eq!(cleared["status"], "stopped");
    let refused = client
        .request(
            "slash.exec",
            json!({"session_id":sid,"command":"/subgoal one more"}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.reason(), Some("goal_inactive"));
    client.close();
    owner.stop().await.unwrap();
    server.abort();
}
