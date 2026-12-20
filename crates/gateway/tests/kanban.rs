use mercury_engine::Config;
use mercury_gateway::{
    GatewayConfig, GatewayHost,
    client::{ClientOptions, GatewayClient},
    owner::OwnerConnection,
};
use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};

async fn start(config: GatewayConfig) -> (GatewayHost, OwnerConnection) {
    let host = GatewayHost::bind(([127, 0, 0, 1], 0).into()).await.unwrap();
    let owner = host.start_profile(config).await.unwrap();
    (host, owner)
}

async fn owner(gateway: &OwnerConnection) -> GatewayClient {
    let client = GatewayClient::new(ClientOptions {
        heartbeat_interval: Duration::ZERO,
        heartbeat_deadline: Duration::ZERO,
        ..Default::default()
    });
    gateway.connect(&client).await.unwrap();
    client
}

fn enable(root: &Path) {
    let path = root.join("plugin-data/kanban");
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join("enabled"), []).unwrap();
}

async fn advertised(client: &GatewayClient) -> bool {
    client.request("rpc.discover", json!({})).await.unwrap()["methods"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "kanban.run")
}

fn config(root: &Path, base_url: &str) -> GatewayConfig {
    GatewayConfig::new(
        root,
        Config {
            model: "profile-model".into(),
            api_key: "fixture-key".into(),
            base_url: base_url.into(),
            ..Default::default()
        },
    )
}

fn board() -> Value {
    json!({"board":"dev","lanes":{"main":1}})
}

#[tokio::test]
async fn stock_plugin_requires_the_private_profile_opt_in_and_does_not_open_storage_on_discovery() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (host, gateway) = start(config(root, "http://127.0.0.1:1/v1")).await;
    let client = owner(&gateway).await;
    assert!(!advertised(&client).await);
    assert!(
        client
            .request("kanban.board.create", board())
            .await
            .is_err()
    );
    client.request("projects.list", json!({})).await.unwrap();
    assert!(!root.join("plugin-data/kanban").exists());
    enable(root);
    assert!(advertised(&client).await);
    let scoped = GatewayClient::new(ClientOptions::default());
    let created = client
        .request("session.create", json!({"source":"tui"}))
        .await
        .unwrap();
    gateway
        .connect_scoped(
            &scoped,
            mercury_gateway::SessionGrant {
                actor: "reader".into(),
                sessions: [created["session_id"].as_str().unwrap().to_owned()]
                    .into_iter()
                    .collect(),
                operations: [
                    mercury_gateway::SessionOperation::Read,
                    mercury_gateway::SessionOperation::Discover,
                ]
                .into_iter()
                .collect(),
            },
        )
        .await
        .unwrap();
    assert!(!advertised(&scoped).await);
    assert!(
        scoped
            .request("kanban.board.create", board())
            .await
            .is_err()
    );
    scoped.close();
    assert!(!root.join("plugin-data/kanban/boards.sqlite3").exists());
    client
        .request("kanban.board.create", board())
        .await
        .unwrap();
    assert!(root.join("plugin-data/kanban/boards.sqlite3").is_file());
    fs::remove_file(root.join("plugin-data/kanban/enabled")).unwrap();
    assert!(!advertised(&client).await);
    assert!(
        client
            .request("kanban.list", json!({"board":"dev"}))
            .await
            .is_err()
    );
    client.close();
    host.shutdown().await.unwrap();
}

async fn make_claim(client: &GatewayClient, task: &str, extra: Value) -> Value {
    let mut spec = json!({"board":"dev","task_id":task,"title":"Write a short answer","body":"Hello","lane":"main"});
    spec.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    client.request("kanban.card.create", spec).await.unwrap();
    let result = client
        .request(
            "kanban.claim",
            json!({"board":"dev","lane":"main","worker":"local","request_id":task}),
        )
        .await
        .unwrap();
    let mut ticket = result["claim"].clone();
    assert_eq!(ticket["task_id"], task);
    ticket["board"] = json!("dev");
    ticket
}

async fn wait_state(client: &GatewayClient, task: &str, expected: &str) -> Value {
    let started = tokio::time::Instant::now();
    loop {
        let board = client
            .request("kanban.list", json!({"board":"dev"}))
            .await
            .unwrap();
        let card = board["cards"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["card"]["task_id"] == task)
            .unwrap();
        if card["state"] == expected {
            return card.clone();
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "card did not settle: {card}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn serve() -> (
    String,
    tokio::sync::mpsc::UnboundedReceiver<Value>,
    tokio::task::JoinHandle<()>,
) {
    use axum::{Json, Router, extract::State, routing::post};
    use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
    let (tx, rx) = unbounded_channel();
    let app=Router::new().route("/v1/chat/completions",post(
        |State(tx):State<UnboundedSender<Value>>,Json(request):Json<Value>|async move {
            let stall=request["model"]=="wait-on-cancel";
            tx.send(request).unwrap();
            if stall{std::future::pending::<()>().await;}
            ([(axum::http::header::CONTENT_TYPE,"text/event-stream")],concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ))
        }
    )).with_state(tx);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, rx, server)
}

#[tokio::test]
async fn headless_worker_retains_a_pin_retries_a_profile_read_and_never_replays_a_settled_turn() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    enable(root);
    let (url, mut observed, server) = serve().await;
    let (host, gateway) = start(config(root, &url)).await;
    let client = owner(&gateway).await;
    let observer = owner(&gateway).await;
    client
        .request("kanban.board.create", board())
        .await
        .unwrap();
    let ticket = make_claim(
        &client,
        "pinned",
        json!({"model":"pinned-model","attachments":{"notes":"reference text"}}),
    )
    .await;
    let mut foreign = ticket.clone();
    foreign["profile_id"] = json!("wrong");
    assert!(client.request("kanban.run", foreign).await.is_err());
    let file = root.join("agent-settings.json");
    let original = fs::read(&file).ok();
    fs::write(&file, r#"{"max_turns":"401"}"#).unwrap();
    assert!(
        mercury_engine::settings::ProfileSettings::load(root)
            .err()
            .unwrap()
            .to_string()
            .contains("401")
    );
    let transient = client.request("kanban.run", ticket.clone()).await.unwrap();
    assert_eq!(transient["state"], "claimed");
    assert!(transient["session_id"].is_null());
    assert!(
        transient["recovery"]
            .as_str()
            .unwrap()
            .contains("kanban.run")
    );
    assert!(observed.try_recv().is_err());
    if let Some(original) = original {
        fs::write(&file, original).unwrap()
    } else {
        fs::remove_file(&file).unwrap()
    }
    let (one, two) = tokio::join!(
        client.request("kanban.run", ticket.clone()),
        observer.request("kanban.run", ticket.clone())
    );
    assert!(one.is_ok() || two.is_ok(), "{one:?} {two:?}");
    let done = wait_state(&observer, "pinned", "done").await;
    assert_eq!(done["receipt"]["outcome"], "complete");
    let request = observed.try_recv().unwrap();
    assert_eq!(request["model"], "pinned-model");
    assert!(request["messages"].to_string().contains("reference text"));
    assert_eq!(
        client.request("kanban.run", ticket.clone()).await.unwrap(),
        done
    );
    client.close();
    observer.close();
    host.shutdown().await.unwrap();
    let (host, gateway) = start(config(root, &url)).await;
    let client = owner(&gateway).await;
    assert_eq!(client.request("kanban.run", ticket).await.unwrap(), done);
    assert!(observed.try_recv().is_err());
    let unpinned = make_claim(&client, "default", json!({})).await;
    client.request("kanban.run", unpinned).await.unwrap();
    wait_state(&client, "default", "done").await;
    assert_eq!(observed.try_recv().unwrap()["model"], "profile-model");
    assert!(observed.try_recv().is_err());
    client.close();
    host.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn a_missing_saved_endpoint_blocks_the_card_with_its_own_recovery_action() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    enable(root);
    let (host, gateway) = start(config(root, "http://127.0.0.1:1/v1")).await;
    let client = owner(&gateway).await;
    client
        .request("kanban.board.create", board())
        .await
        .unwrap();
    let ticket = make_claim(&client, "change", json!({"provider":"endpoint:missing"})).await;
    let blocked = client.request("kanban.run", ticket).await.unwrap();
    assert_eq!(blocked["state"], "blocked");
    assert!(blocked["session_id"].is_null());
    let help = blocked["recovery"].as_str().unwrap();
    assert!(help.contains("kanban.retry") && help.contains("board dev"));
    let retry =
        json!({"board":"dev","task_id":"change","run_id":blocked["run_id"],"provider":"current"});
    assert_eq!(
        client.request("kanban.retry", retry).await.unwrap()["state"],
        "ready"
    );
    client.close();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_dashboard_connection_does_not_inherit_the_private_worker_plugin() {
    let dir = tempfile::tempdir().unwrap();
    enable(dir.path());
    let gateway = mercury_gateway::Gateway::start(config(dir.path(), "http://127.0.0.1:1/v1"))
        .await
        .unwrap();
    let web = GatewayClient::new(ClientOptions::default());
    web.connect_native(&gateway.http_url(), gateway.token())
        .await
        .unwrap();
    assert!(!advertised(&web).await);
    assert!(web.request("kanban.board.create", board()).await.is_err());
    web.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_explicit_custom_endpoint_overrides_the_profile_without_changing_later_unpinned_cards() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    enable(root);
    let (base, mut normal, normal_server) = serve().await;
    let (custom, mut saved, saved_server) = serve().await;
    let (host, gateway) = start(config(root, &base)).await;
    let client = owner(&gateway).await;
    fs::create_dir_all(root.join("providers")).unwrap();
    fs::write(root.join("providers/.sealed-in-tests"), []).unwrap();
    let store = mercury_engine::credentials::EndpointStore::open(&root.join("providers")).unwrap();
    let endpoint = store
        .save(
            Some("custom"),
            "Custom",
            &Config {
                base_url: custom,
                api_key: "fixture".into(),
                model: "saved-model".into(),
                ..Default::default()
            },
        )
        .unwrap();
    client
        .request("kanban.board.create", board())
        .await
        .unwrap();
    let provider = format!("endpoint:{}", endpoint.id);
    for (task, extra, expected) in [
        ("saved", json!({"provider":provider}), "saved-model"),
        (
            "override",
            json!({"provider":provider,"model":"custom-pin"}),
            "custom-pin",
        ),
    ] {
        let ticket = make_claim(&client, task, extra).await;
        let run = client.request("kanban.run", ticket).await.unwrap();
        assert_ne!(run["state"], "blocked", "{run}");
        wait_state(&client, task, "done").await;
        assert_eq!(saved.try_recv().unwrap()["model"], expected);
        assert!(normal.try_recv().is_err());
    }
    let ticket = make_claim(&client, "configured", json!({})).await;
    client.request("kanban.run", ticket).await.unwrap();
    wait_state(&client, "configured", "done").await;
    assert_eq!(normal.try_recv().unwrap()["model"], "profile-model");
    assert!(saved.try_recv().is_err());
    client.close();
    host.shutdown().await.unwrap();
    normal_server.abort();
    saved_server.abort();
}

#[tokio::test]
async fn cancellation_targets_the_recorded_admission_and_a_new_claim_can_complete_the_dependency() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    enable(root);
    let (url, mut observed, server) = serve().await;
    let (host, gateway) = start(config(root, &url)).await;
    let client = owner(&gateway).await;
    let observer = owner(&gateway).await;
    client
        .request("kanban.board.create", board())
        .await
        .unwrap();
    let first = make_claim(&client, "work", json!({"model":"wait-on-cancel"})).await;
    client.request("kanban.card.create",json!({"board":"dev","task_id":"dependent","lane":"main","title":"Follow up","dependencies":["work"]})).await.unwrap();
    client.request("kanban.run", first.clone()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), observed.recv())
        .await
        .unwrap()
        .unwrap();
    let mut forged = first.clone();
    forged["admission_id"] = json!("other");
    assert!(observer.request("kanban.cancel", forged).await.is_err());
    observer
        .request("kanban.cancel", first.clone())
        .await
        .unwrap();
    let cancelled = wait_state(&client, "work", "cancelled").await;
    let mut pick = json!({"board":"dev","lane":"main","worker":"two","request_id":"two"});
    assert!(
        observer
            .request("kanban.claim", pick.clone())
            .await
            .unwrap()["claim"]
            .is_null()
    );
    observer
        .request(
            "kanban.retry",
            json!({"board":"dev","task_id":"work","run_id":first["run_id"],"model":"fixed"}),
        )
        .await
        .unwrap();
    let mut second = observer
        .request("kanban.claim", pick.clone())
        .await
        .unwrap()["claim"]
        .clone();
    assert_eq!(second["task_id"], "work");
    second["board"] = json!("dev");
    assert!(client.request("kanban.run", first).await.is_err());
    observer.request("kanban.run", second).await.unwrap();
    let done = wait_state(&client, "work", "done").await;
    assert_ne!(done["session_id"], cancelled["session_id"]);
    assert_ne!(
        done["receipt"]["admission_id"],
        cancelled["receipt"]["admission_id"]
    );
    assert_eq!(observed.try_recv().unwrap()["model"], "fixed");
    assert!(observed.try_recv().is_err());
    pick["request_id"] = json!("three");
    assert_eq!(
        observer.request("kanban.claim", pick).await.unwrap()["claim"]["task_id"],
        "dependent"
    );
    observer.close();
    client.close();
    host.shutdown().await.unwrap();
    server.abort();
}
