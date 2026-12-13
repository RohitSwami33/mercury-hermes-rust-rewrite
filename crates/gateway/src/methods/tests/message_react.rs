use super::*;

#[tokio::test]
async fn message_react_sets_toggles_and_persists_on_stored_and_live_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let root = dir.path().join("data");
    let library = Library::open(&root).unwrap();
    let parent = library.create_session(None, Some("Reacted parent")).unwrap();
    let mut history = mercury_engine::History::default();
    for prompt in ["first question", "second question"] {
        history.turns.push(mercury_engine::Turn {
            message_times: vec![],
            context: String::new(),
            attachments: vec![],
            prompt: prompt.to_owned(),
            model: "fixture".to_owned(),
            entries: vec![mercury_engine::Entry::Assistant { text: "answer".to_owned(), calls: vec![], continuation: None }],
            status: mercury_engine::Status::Complete,
        });
    }
    mercury_engine::restore_conversation(&parent.directory, serde_json::to_value(&history).unwrap()).unwrap();
    drop(library);

    let gateway = Gateway::start(GatewayConfig::new(&root, config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let sid = parent.id.as_str();
    // Rows: 1 user, 2 assistant, 3 user, 4 assistant.

    // Validation: selector, shapes, and the unknown-session verdict.
    assert_eq!(call("message.react", json!({"emoji":"👍"})).await.unwrap_err().code, -32602);
    assert_eq!(call("message.react", json!({"session_id":"missing-session","row_id":1,"emoji":"👍"})).await.unwrap_err().code, 4004);
    assert!(call("message.react", json!({"session_id":sid,"emoji":"👍"})).await.unwrap_err().message.contains("row_id or newest_role"));
    assert!(call("message.react", json!({"session_id":sid,"row_id":0,"emoji":"👍"})).await.unwrap_err().message.contains("positive integer"));
    assert!(call("message.react", json!({"session_id":sid,"row_id":99,"emoji":"👍"})).await.unwrap_err().message.contains("out of range"));
    assert!(call("message.react", json!({"session_id":sid,"row_id":1,"emoji":"  "})).await.unwrap_err().message.contains("emoji"));
    assert!(call("message.react", json!({"session_id":sid,"row_id":1,"emoji":"\u{1b}👍"})).await.unwrap_err().message.contains("control"));
    assert!(call("message.react", json!({"session_id":sid,"row_id":1,"emoji":"👍","author":"bot"})).await.unwrap_err().message.contains("author"));
    assert!(call("message.react", json!({"session_id":sid,"newest_role":"system","emoji":"👍"})).await.unwrap_err().message.contains("newest_role"));
    assert!(call("message.react", json!({"session_id":sid,"row_id":1,"emoji":"👍","surprise":true})).await.unwrap_err().message.contains("accepts only"));

    // Stored tier: newest_role names the newest assistant row; the reaction
    // persists in the chat store, not only in this reply.
    let reacted = call("message.react", json!({"session_id":sid,"newest_role":"assistant","emoji":"👍"})).await.unwrap();
    assert_eq!(reacted["row_id"], 4);
    assert_eq!(reacted["reactions"][0]["emoji"], "👍");
    assert_eq!(reacted["reactions"][0]["author"], "user");
    assert!(reacted["reactions"][0]["at"].is_number(), "{reacted:?}");
    let saved = mercury_engine::read_history(&parent.directory).unwrap();
    assert_eq!(saved.reactions(4).len(), 1);
    assert_eq!(saved.reactions(4)[0].emoji, "👍");

    // The same emoji again retracts; a different emoji replaces per author.
    let cleared = call("message.react", json!({"session_id":sid,"row_id":4,"emoji":"👍"})).await.unwrap();
    assert_eq!(cleared["reactions"], json!([]));
    call("message.react", json!({"session_id":sid,"row_id":1,"emoji":"👀"})).await.unwrap();
    let both = call("message.react", json!({"session_id":sid,"row_id":1,"emoji":"✅","author":"agent"})).await.unwrap();
    assert_eq!(both["reactions"].as_array().unwrap().len(), 2);
    // Emoji null clears only the named author.
    let user_only = call("message.react", json!({"session_id":sid,"row_id":1,"emoji":null,"author":"agent"})).await.unwrap();
    assert_eq!(user_only["reactions"].as_array().unwrap().len(), 1);
    assert_eq!(user_only["reactions"][0]["author"], "user");

    // Live tier: after resume the reaction lands in the open history, is
    // saved through the writer, and rides its transcript row.
    call("session.resume", json!({"session_id":sid})).await.unwrap();
    let live = call("message.react", json!({"session_id":sid,"row_id":2,"emoji":"🎉"})).await.unwrap();
    assert_eq!(live["row_id"], 2);
    let saved = mercury_engine::read_history(&parent.directory).unwrap();
    assert_eq!(saved.reactions(2).len(), 1);
    assert_eq!(saved.reactions(2)[0].emoji, "🎉");
    assert_eq!(saved.reactions(1).len(), 1, "the stored-tier reaction survives the live open");
    let page = call("session.transcript", json!({"session_id":sid})).await.unwrap();
    assert_eq!(page["messages"][1]["reactions"][0]["emoji"], "🎉");
    assert_eq!(page["messages"][0]["reactions"][0]["emoji"], "👀");
    assert!(page["messages"][3].get("reactions").is_none(), "unreacted rows carry no reactions key: {page:?}");

    // A canonical non-local peer is refused like the stored-session writes,
    // and places nothing.
    let remote = peer(false);
    let refused = shared.dispatch("message.react", &json!({"session_id":sid,"row_id":3,"emoji":"👍"}), &remote).await.unwrap_err();
    assert_eq!(refused.code, 4403, "{refused:?}");
    assert!(mercury_engine::read_history(&parent.directory).unwrap().reactions(3).is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn live_reaction_survives_the_next_turn() {
    use axum::{Router, routing::post};
    use std::time::{Duration, Instant};

    async fn turn_reply(axum::extract::Json(_body): axum::extract::Json<Value>) -> axum::response::Response {
        let chunk = |delta: Value, finish: Value| {
            format!(
                "data: {}\n\n",
                json!({"id":"chatcmpl-turn","object":"chat.completion.chunk","created":0,"model":"fixture",
                    "choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
            )
        };
        let body = format!(
            "{}{}data: [DONE]\n\n",
            chunk(json!({"role":"assistant","content":"next answer"}), Value::Null),
            chunk(json!({}), json!("stop")),
        );
        let mut response = axum::response::Response::new(axum::body::Body::from(body));
        response
            .headers_mut()
            .insert(axum::http::header::CONTENT_TYPE, "text/event-stream".parse().unwrap());
        response
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/v1/chat/completions", post(turn_reply)))
            .await
            .unwrap();
    });

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("data");
    let library = Library::open(&root).unwrap();
    let parent = library.create_session(None, Some("Turn survivor")).unwrap();
    let mut history = mercury_engine::History::default();
    for prompt in ["first question", "second question"] {
        history.turns.push(mercury_engine::Turn {
            message_times: vec![],
            context: String::new(),
            attachments: vec![],
            prompt: prompt.to_owned(),
            model: "fixture".to_owned(),
            entries: vec![mercury_engine::Entry::Assistant { text: "answer".to_owned(), calls: vec![], continuation: None }],
            status: mercury_engine::Status::Complete,
        });
    }
    mercury_engine::restore_conversation(&parent.directory, serde_json::to_value(&history).unwrap()).unwrap();
    drop(library);
    std::fs::write(
        root.join("agent-settings.json"),
        r#"{"approval_mode":"off","mcp_tools":false,"memory_provider":"off"}"#,
    )
    .unwrap();

    let config = Config { base_url: base, model: "fixture".into(), api_key: "fixture".into(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(&root, config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let sid = parent.id.as_str();

    call("session.resume", json!({"session_id":sid})).await.unwrap();
    let reacted = call("message.react", json!({"session_id":sid,"row_id":2,"emoji":"🎉"})).await.unwrap();
    assert_eq!(reacted["reactions"][0]["emoji"], "🎉");

    call("prompt.submit", json!({"session_id":sid,"text":"next question"})).await.unwrap();
    let live = shared.session(sid).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let complete = {
            let view = lock(&live.view);
            view.replay
                .iter()
                .any(|event| event["type"] == "message.complete" && event["payload"]["status"] == "complete")
        };
        if complete {
            break;
        }
        assert!(Instant::now() < deadline, "submitted turn did not complete");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // The reaction is still on its row in the transcript the turn left
    // behind, and its stored row survived the turn's commit.
    let page = call("session.transcript", json!({"session_id":sid})).await.unwrap();
    assert_eq!(page["messages"][1]["reactions"][0]["emoji"], "🎉", "{page:?}");
    let saved = mercury_engine::read_history(&parent.directory).unwrap();
    assert_eq!(saved.turns.len(), 3, "the submitted turn committed");
    assert_eq!(saved.reactions(2).len(), 1);
    assert_eq!(saved.reactions(2)[0].emoji, "🎉");
    gateway.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn two_members_react_in_separate_slots() {
    use reliquary_governance::{
        Assignment, HostAction, MemberId, MembershipSource, Permission, PolicyChange,
        PolicyMutation, RequestId, RoleDefinition, RoleId,
    };
    let home = tempfile::tempdir().unwrap();
    // One stored chat with a single turn (rows 1 user, 2 assistant),
    // seeded before the gateway opens so no live session exists for it.
    let library = Library::open(home.path()).unwrap();
    let parent = library.create_session(None, Some("Member reactions")).unwrap();
    let mut history = mercury_engine::History::default();
    history.turns.push(mercury_engine::Turn {
        message_times: vec![],
        context: String::new(),
        attachments: vec![],
        prompt: "question".to_owned(),
        model: "fixture".to_owned(),
        entries: vec![mercury_engine::Entry::Assistant { text: "answer".to_owned(), calls: vec![], continuation: None }],
        status: mercury_engine::Status::Complete,
    });
    mercury_engine::restore_conversation(&parent.directory, serde_json::to_value(&history).unwrap()).unwrap();
    drop(library);
    std::fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();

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
    let sid = parent.id.as_str();

    let identity_a = auth::mercury::VerifiedIdentity {
        issuer: "https://accounts.google.com".into(),
        subject: "react-member-a".into(),
    };
    let identity_b = auth::mercury::VerifiedIdentity {
        issuer: "https://accounts.google.com".into(),
        subject: "react-member-b".into(),
    };
    let catalog = shared
        .auth
        .teams
        .initialize(
            &identity_a.issuer,
            reliquary_governance::VerifiedIdentity::from_verified_claims(&identity_a.issuer, "owner-fixture"),
        )
        .unwrap();
    let owner = catalog.trusted_recovery_actor().unwrap();
    let scope = teams::general_scope(catalog.profile());
    let role = RoleId::new();
    let member_a = MemberId::new();
    let member_b = MemberId::new();
    catalog
        .apply(
            &owner,
            &PolicyMutation {
                request_id: RequestId::new(),
                expected_revision: catalog.revision().unwrap(),
                changes: vec![
                    PolicyChange::AddMember {
                        member: member_a,
                        source: MembershipSource::Teams,
                        identity: identity_a.policy_binding(),
                    },
                    PolicyChange::AddMember {
                        member: member_b,
                        source: MembershipSource::Teams,
                        identity: identity_b.policy_binding(),
                    },
                    PolicyChange::CreateRole {
                        role,
                        definition: RoleDefinition {
                            name: "Participate".into(),
                            tier: 0,
                            permissions: [
                                Permission::Access,
                                Permission::ViewSession,
                                Permission::UseSession,
                                Permission::Host(HostAction::new("mercury.react_to_message").unwrap()),
                            ]
                            .into(),
                            scopes: [scope].into(),
                        },
                    },
                    PolicyChange::AssignRole(Assignment { member: member_a, role, scope }),
                    PolicyChange::AssignRole(Assignment { member: member_b, role, scope }),
                    PolicyChange::SetTeamsEnabled(true),
                ],
            },
        )
        .unwrap();
    let member_peer = |identity: auth::mercury::VerifiedIdentity| {
        let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
        Peer {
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
        }
    };
    let peer_a = member_peer(identity_a);
    let peer_b = member_peer(identity_b);

    // Each member holds its own reaction slot on the same row.
    let first = shared
        .dispatch("message.react", &json!({"session_id":sid,"row_id":2,"emoji":"🎉"}), &peer_a)
        .await
        .unwrap();
    assert_eq!(first["reactions"].as_array().unwrap().len(), 1);
    assert_eq!(first["reactions"][0]["actor"], member_a.to_string());
    let second = shared
        .dispatch("message.react", &json!({"session_id":sid,"row_id":2,"emoji":"👀"}), &peer_b)
        .await
        .unwrap();
    let reactions = second["reactions"].as_array().unwrap();
    assert_eq!(reactions.len(), 2);
    assert!(
        reactions.iter().any(|r| r["actor"] == member_a.to_string() && r["emoji"] == "🎉"),
        "expected member A reaction"
    );
    assert!(
        reactions.iter().any(|r| r["actor"] == member_b.to_string() && r["emoji"] == "👀"),
        "expected member B reaction"
    );
    // Member B clearing its own reaction leaves member A's standing.
    let cleared = shared
        .dispatch("message.react", &json!({"session_id":sid,"row_id":2,"emoji":null}), &peer_b)
        .await
        .unwrap();
    assert_eq!(cleared["reactions"].as_array().unwrap().len(), 1);
    assert_eq!(cleared["reactions"][0]["actor"], member_a.to_string());
    let saved = mercury_engine::read_history(&parent.directory).unwrap();
    assert_eq!(saved.reactions(2).len(), 1);
    assert_eq!(saved.reactions(2)[0].actor.as_deref(), Some(member_a.to_string().as_str()));
    gateway.shutdown().await.unwrap();
}
