use super::*;
use axum::Json;

/// Fake chat-completions endpoint answering one streamed chunk, capturing
/// the last request body so tests can prove the snapshot reached the model.
async fn btw_model(
    axum::extract::State(captured): axum::extract::State<Arc<std::sync::Mutex<Value>>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    *captured.lock().unwrap() = body;
    let chunk = |delta: Value, finish: Value| {
        format!(
            "data: {}\n\n",
            json!({"id":"chatcmpl-btw","object":"chat.completion.chunk","created":0,"model":"fixture",
                "choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
        )
    };
    let body = format!(
        "{}{}data: [DONE]\n\n",
        chunk(json!({"role":"assistant","content":"side answer"}), Value::Null),
        chunk(json!({}), json!("stop")),
    );
    let mut response = axum::response::Response::new(axum::body::Body::from(body));
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        "text/event-stream".parse().unwrap(),
    );
    response
}

#[tokio::test]
async fn btw_answers_from_snapshot_without_touching_history() {
    use axum::{Router, routing::post};
    use tokio::net::TcpListener;

    let dir = tempfile::tempdir().unwrap();
    let captured = Arc::new(std::sync::Mutex::new(Value::Null));
    let server_captured = captured.clone();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/v1/chat/completions", post(btw_model))
                .with_state(server_captured),
        )
        .await
        .unwrap();
    });
    let config = Config { base_url: base, model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let sid = shared
        .dispatch("session.create", &json!({"title":"Btw"}), &local)
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    shared.dispatch("session.resume", &json!({"session_id":sid}), &local).await.unwrap();

    // Seed one completed turn directly in the live view.
    let live = shared.session(&sid).await.unwrap();
    lock(&live.view).history.turns.push(mercury_engine::Turn {
        message_times: vec![],
        context: String::new(),
        attachments: vec![],
        prompt: "original question".to_owned(),
        model: "fixture".to_owned(),
        entries: vec![mercury_engine::Entry::Assistant {
            text: "original answer".to_owned(),
            calls: vec![],
            continuation: None,
        }],
        status: mercury_engine::Status::Complete,
    });
    let turns_before = lock(&live.view).history.turns.clone();
    let history_before = shared.dispatch("session.history", &json!({"session_id":sid}), &local).await.unwrap();

    let answer = shared
        .dispatch("prompt.btw", &json!({"session_id":sid,"text":"what did I ask?"}), &local)
        .await
        .unwrap();
    assert_eq!(answer["session_id"], sid);
    assert_eq!(answer["question"], "what did I ask?");
    assert_eq!(answer["text"], "side answer");

    // The exchange is nowhere in history: turns and transcript unchanged.
    assert_eq!(lock(&live.view).history.turns, turns_before);
    let history_after = shared.dispatch("session.history", &json!({"session_id":sid}), &local).await.unwrap();
    assert_eq!(history_after, history_before);
    assert!(!lock(&live.view).running);

    // The model saw the snapshot and the side question, tool-free.
    let sent = captured.lock().unwrap().clone();
    let messages = sent["messages"].as_array().unwrap();
    assert!(messages[0]["content"].as_str().unwrap().contains("SIDE question"));
    assert!(messages[1]["content"].as_str().unwrap().contains("USER: original question"));
    assert!(messages[1]["content"].as_str().unwrap().contains("ASSISTANT: original answer"));
    assert!(messages[1]["content"].as_str().unwrap().contains("Side question: what did I ask?"));
    assert!(sent.get("tools").is_none_or(|tools| tools.as_array().is_some_and(|t| t.is_empty())));

    gateway.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn btw_refuses_unknown_session_and_empty_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);

    let missing = shared
        .dispatch("prompt.btw", &json!({"session_id":"missing-session","text":"hi"}), &local)
        .await
        .unwrap_err();
    assert_eq!(missing.code, 4004, "{missing:?}");
    assert_eq!(missing.data["reason"], "not_found");

    let sid = shared.dispatch("session.create", &json!({"title":"Btw"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    shared.dispatch("session.resume", &json!({"session_id":sid}), &local).await.unwrap();
    for params in [
        json!({"session_id":sid,"text":"   "}),
        json!({"session_id":sid,"text":""}),
        json!({"session_id":sid}),
    ] {
        let refused = shared.dispatch("prompt.btw", &params, &local).await.unwrap_err();
        assert_eq!(refused.code, -32602, "{params} -> {refused:?}");
        assert_eq!(refused.data["reason"], "invalid_params");
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn btw_refuses_a_member_without_use_session() {
    use reliquary_governance::{
        Assignment, MemberId, MembershipSource, PolicyChange, PolicyMutation,
        RequestId, RoleDefinition, RoleId,
    };
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
    let mut config = GatewayConfig::new(
        home.path(),
        Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: "fixture".into(),
            ..Default::default()
        },
    );
    config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
    let gateway = Gateway::start(config).await.unwrap();
    let shared = &gateway.shared;
    let identity = auth::mercury::VerifiedIdentity {
        issuer: "https://accounts.google.com".into(),
        subject: "btw-member-fixture".into(),
    };
    let catalog = shared
        .auth
        .teams
        .initialize(
            &identity.issuer,
            reliquary_governance::VerifiedIdentity::from_verified_claims(&identity.issuer, "owner-fixture"),
        )
        .unwrap();
    let owner = catalog.trusted_recovery_actor().unwrap();
    let scope = teams::general_scope(catalog.profile());
    let assignment = Assignment { member: MemberId::new(), role: RoleId::new(), scope };
    catalog
        .apply(
            &owner,
            &PolicyMutation {
                request_id: RequestId::new(),
                expected_revision: catalog.revision().unwrap(),
                changes: vec![
                    PolicyChange::AddMember {
                        member: assignment.member,
                        source: MembershipSource::Teams,
                        identity: identity.policy_binding(),
                    },
                    PolicyChange::CreateRole {
                        role: assignment.role,
                        definition: RoleDefinition {
                            name: "Participate".into(),
                            tier: 0,
                            permissions: [].into(),
                            scopes: [scope].into(),
                        },
                    },
                    PolicyChange::AssignRole(assignment),
                    PolicyChange::SetTeamsEnabled(true),
                ],
            },
        )
        .unwrap();
    let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
    let member = Peer {
        id: new_id(),
        events: Arc::default(),
        stop: CancellationToken::new(),
        canonical: true,
        local_native: false,
        provider_admin: false,
        verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity)),
        member: Some(actor),
        principal: None,
        allow_unattached: false,
    };
    let local = peer(true);
    let sid = shared.dispatch("session.create", &json!({"title":"Btw"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    // No permissions on the member's role: the side question is refused
    // like `prompt.submit` would be, before any model call.
    let refused = shared
        .dispatch("prompt.btw", &json!({"session_id":sid,"text":"aside?"}), &member)
        .await
        .unwrap_err();
    assert_eq!(refused.code, 4403, "{refused:?}");
    gateway.shutdown().await.unwrap();
}
