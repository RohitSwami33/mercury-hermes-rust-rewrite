use super::*;

async fn groups_gateway() -> (tempfile::TempDir, RunningGateway) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config))
        .await
        .unwrap();
    (dir, gateway)
}

#[tokio::test]
async fn groups_capabilities_describe_the_local_gateway_honestly() {
    let (_dir, gateway) = groups_gateway().await;
    let local = peer(true);
    let caps = gateway
        .shared
        .dispatch("groups.capabilities", &json!({}), &local)
        .await
        .unwrap();
    assert_eq!(caps["protocol_version"], 0);
    assert_eq!(caps["driver"], false);
    assert_eq!(caps["persistent_process"], false);
    assert_eq!(
        caps["authority_gateway_id"],
        gateway.shared.profile_id.as_str()
    );
    assert_eq!(caps["room_link"]["enabled"], false);
    assert_eq!(caps["features"], json!([]));
    let methods: Vec<&str> = caps["methods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|method| method.as_str().unwrap())
        .collect();
    assert!(methods.contains(&"groups.capabilities"));
    assert!(!methods.contains(&"groups.send"));
    assert_eq!(caps["max_log_limit"], 0);
    assert_eq!(caps["seatable_profiles"], Value::Null);

    // The hosted-room verbs stay refused: no room log, authority or task
    // substrate exists behind the local group registry.
    for method in [
        "groups.send",
        "groups.state",
        "groups.context",
        "groups.log",
        "groups.stop",
        "groups.continue",
        "groups.retry",
        "groups.rename",
        "groups.disband",
        "groups.approve",
        "groups.promote",
        "groups.demote",
        "groups.discard",
        "groups.replicate",
        "groups.replica_state",
    ] {
        let error = gateway
            .shared
            .dispatch(method, &json!({"room_id": "room-1"}), &local)
            .await
            .unwrap_err();
        assert_eq!(error.code, -32601, "{method}: {error:?}");
    }
}

async fn round_model(
    axum::extract::State(gate): axum::extract::State<Arc<tokio::sync::Semaphore>>,
    axum::Json(body): axum::Json<Value>,
) -> impl axum::response::IntoResponse {
    let last = body["messages"].as_array().unwrap().last().unwrap();
    let choice = if last["role"] == "tool" {
        json!({"index":0,"delta":{"content":"Review complete"},"finish_reason":"stop"})
    } else {
        gate.acquire().await.unwrap().forget();
        json!({"index":0,"delta":{"tool_calls":[{"index":0,"id":"inspect","type":"function",
            "function":{"name":"list_directory","arguments":r#"{"path":"."}"#}}]},"finish_reason":"tool_calls"})
    };
    (
        [("content-type", "text/event-stream")],
        format!("data: {}\n\ndata: [DONE]\n\n", json!({"choices":[choice]})),
    )
}

async fn read_round(gateway: &RunningGateway, client: &Peer, sid: &str, round: &str) -> Value {
    gateway
        .shared
        .dispatch(
            "session.resume",
            &json!({
                "session_id":sid,"group_round_id":round
            }),
            client,
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn group_round_members_and_tool_authors_survive_a_replacement_and_reconnect() {
    let root = tempfile::tempdir().unwrap();
    let library = Library::open(root.path()).unwrap();
    let ada = library.create_bot("Ada", "", "", "").unwrap();
    let bo = library.create_bot("Bo", "", "", "").unwrap();
    let ada_id = library.bot_registration(&ada.name).unwrap();
    let bo_id = library.bot_registration(&bo.name).unwrap();
    let group = library
        .create_registered_group("Review", &[ada_id.clone(), bo_id.clone()])
        .unwrap();
    let chat = library.group_chat(&group.id).unwrap();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config {
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let app = axum::Router::new()
        .route("/v1/chat/completions", axum::routing::post(round_model))
        .with_state(gate.clone());
    let provider = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let gateway = Gateway::start(GatewayConfig::new(root.path(), config.clone()))
        .await
        .unwrap();
    let local = peer(true);
    gateway
        .shared
        .dispatch("session.resume", &json!({"session_id":chat.id}), &local)
        .await
        .unwrap();
    let admitted = gateway
        .shared
        .dispatch(
            "prompt.submit",
            &json!({
                "session_id":chat.id,"submission_id":"review","text":"Review this"
            }),
            &local,
        )
        .await
        .unwrap();
    let round = admitted["admission_id"].as_str().unwrap();
    let before = read_round(&gateway, &local, &chat.id, round).await;
    assert_eq!(before["group_round"]["group_round_id"], round);
    let members = &before["group_round_members"];
    assert_eq!(members.as_array().unwrap().len(), 2);
    assert_eq!(members[0]["group_member"]["id"], ada_id);
    assert_eq!(members[1]["group_member"]["id"], bo_id);
    assert_eq!(members[0]["group_member"]["first"], true);
    assert_eq!(members[1]["group_member"]["first"], false);
    assert_eq!(members[0]["status"], "pending");
    assert_eq!(members[1]["status"], "pending");
    assert!(
        gateway
            .shared
            .dispatch(
                "groups.update",
                &json!({
                    "group_id":group.id,"members":[bo_id,ada_id],"name":"Reordered"
                }),
                &local
            )
            .await
            .is_err()
    );
    gate.add_permits(2);
    let settled = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let current = read_round(&gateway, &local, &chat.id, round).await;
            if current["group_round"]["status"] != "pending" {
                break current;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        settled["group_round"]["status"], "complete",
        "{}",
        settled["group_round"]
    );
    let original = {
        let session = gateway.shared.session(&chat.id).await.unwrap();
        let view = lock(&session.view);
        let receipt = view
            .authority
            .receipts
            .iter()
            .find(|r| r.id == round)
            .unwrap();
        receipt.group.clone().unwrap()
    };
    assert!(original.check_owner(&library, Some("group:other")).is_err());
    assert!(original.check_owner(&library, chat.bot.as_deref()).is_ok());
    gateway.shutdown().await.unwrap();
    library.update_bot(&bo.name, "Renamed", "", "").unwrap();
    library.delete_bot(&ada.name).unwrap();
    let replacement = library.create_bot("Ada", "", "", "").unwrap();
    assert_eq!(replacement.name, ada.name);
    let new_id = library.bot_registration(&replacement.name).unwrap();
    assert_ne!(new_id, ada_id);
    library
        .update_registered_group(&group.id, "Review", &[bo_id.clone(), new_id.clone()])
        .unwrap();
    assert!(original.check_owner(&library, chat.bot.as_deref()).is_err());

    let gateway = Gateway::start(GatewayConfig::new(root.path(), config))
        .await
        .unwrap();
    let remote = peer(false);
    let snapshot = read_round(&gateway, &remote, &chat.id, round).await;
    assert_eq!(
        snapshot["group_round_members"],
        settled["group_round_members"]
    );
    let rows = snapshot["messages"].as_array().unwrap();
    for (i, (id, display)) in [(&ada_id, "Ada"), (&bo_id, "Bo")].into_iter().enumerate() {
        let admission = &members[i]["admission_id"];
        let authored = rows
            .iter()
            .filter(|row| row["turn_id"] == *admission)
            .collect::<Vec<_>>();
        assert!(authored.iter().any(|row| row["role"] == "assistant"));
        assert!(authored.iter().any(|row| row["role"] == "tool"));
        for row in authored {
            if row["role"] == "user" {
                assert!(row.get("group_member").is_none());
            } else {
                assert_eq!(row["group_round_id"], round);
                assert_eq!(row["group_member"]["id"], *id);
                assert_eq!(row["group_member"]["display_name"], display);
                assert!(row["group_member"].get("name").is_none());
            }
        }
    }
    assert!(
        read_round(&gateway, &remote, &chat.id, "other")
            .await
            .get("group_round_members")
            .is_none()
    );
    // Reading the round never grants permission to inspect the live registry.
    let query = json!({"group_id":group.id});
    let denied = gateway
        .shared
        .dispatch("groups.get", &query, &remote)
        .await
        .unwrap_err();
    assert_eq!(denied.data["reason"], "permission_denied");
    let current = gateway
        .shared
        .dispatch("groups.get", &query, &peer(true))
        .await
        .unwrap();
    assert_eq!(current["group"]["members"][0]["display_name"], "Renamed");
    assert_eq!(current["group"]["members"][1]["id"], new_id);
    gateway.shutdown().await.unwrap();
    provider.abort();
}

async fn hosted_peer(
    gateway: &RunningGateway,
    sid: &str,
    generation: u64,
) -> crate::client::GatewayClient {
    let route = gateway
        .shared
        .peer_route_grant(sid, generation, true)
        .await
        .unwrap();
    let principal = crate::permissions::Principal::peer(gateway.shared.profile_id.clone(), route);
    let ticket = gateway.shared.tickets.issue_scoped(principal).unwrap();
    let client = crate::client::GatewayClient::default();
    client
        .connect_scoped_grant(&gateway.http_url(), &ticket)
        .await
        .unwrap();
    client
}

#[tokio::test]
async fn a_peer_finishes_without_another_push_and_a_reconnect_recovers_one_result() {
    use crate::client::bot_delivery::PendingBotTurn;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::{Duration, timeout};
    let root = tempfile::tempdir().unwrap();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model = Config {
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let handler = {
        let gate = gate.clone();
        let calls = calls.clone();
        let started = started.clone();
        move || async move {
            calls.fetch_add(1, Ordering::SeqCst);
            started.notify_one();
            gate.acquire().await.unwrap().forget();
            (
                [("content-type", "text/event-stream")],
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Peer finished\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            )
        }
    };
    let app = axum::Router::new().route("/v1/chat/completions", axum::routing::post(handler));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut config = GatewayConfig::new(root.path(), model);
    config.hosted_rooms = true;
    let gateway = Gateway::start(config).await.unwrap();
    let owner = peer(true);
    let session = gateway
        .shared
        .dispatch("session.create", &json!({"title":"Bot target"}), &owner)
        .await
        .unwrap();
    let sid = session["session_id"].as_str().unwrap();
    let identity = crate::PeerIdentity {
        agent: "reviewer".into(),
        tenant: "team".into(),
        actor: "origin".into(),
        context_id: "room-a".into(),
    };
    let handoff = gateway
        .shared
        .dispatch(
            "room.handoff",
            &json!({
                "session_id":sid, "expected_route_generation":1, "peer":identity,
                "lease_seconds":60, "request_id":"invite"
            }),
            &owner,
        )
        .await
        .unwrap();
    assert_eq!(handoff["generation"], 2);
    let mut client = hosted_peer(&gateway, sid, 2).await;
    let text = "review saved evidence";
    let mut turn = PendingBotTurn::new(
        &gateway.shared.profile_id,
        sid,
        2,
        identity.clone(),
        text,
        chrono::Utc::now().timestamp_millis() + 30000,
    )
    .unwrap();
    let durable = serde_json::to_string(&turn).unwrap();
    assert!(!durable.contains(text));
    let cancel = CancellationToken::new();
    // Drop the first exchange without a response. Only the target knows the outcome.
    tokio::select! {
        result = turn.deliver(&mut client, text, &cancel) => panic!("premature completion: {result:?}"),
        observed = timeout(Duration::from_secs(10), started.notified()) => observed.unwrap(),
    }
    client.close();
    let mut retry: PendingBotTurn = serde_json::from_str(&durable).unwrap();
    let mut client = hosted_peer(&gateway, sid, 2).await;
    assert!(
        retry
            .deliver(&mut client, "different", &cancel)
            .await
            .is_err()
    );
    gate.add_permits(1);
    let receipt = retry.deliver(&mut client, text, &cancel).await.unwrap();
    assert_eq!(receipt["request_id"], turn.request_id());
    assert_eq!(receipt["status"], "terminal");
    assert_eq!(receipt["outcome"], "complete", "{receipt}");
    assert!(receipt["result"].to_string().contains("Peer finished"));
    assert_eq!(
        retry.deliver(&mut client, text, &cancel).await.unwrap(),
        receipt
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let other = crate::PeerIdentity {
        context_id: "room-b".into(),
        ..identity
    };
    gateway
        .shared
        .dispatch(
            "room.handoff",
            &json!({
                "session_id":sid, "expected_route_generation":2, "peer":other,
                "lease_seconds":60, "request_id":"replace"
            }),
            &owner,
        )
        .await
        .unwrap();
    assert!(retry.deliver(&mut client, text, &cancel).await.is_err());
    let mut next = hosted_peer(&gateway, sid, 3).await;
    assert!(retry.deliver(&mut next, text, &cancel).await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    client.close();
    next.close();
    gateway.shutdown().await.unwrap();
    server.abort();
}
