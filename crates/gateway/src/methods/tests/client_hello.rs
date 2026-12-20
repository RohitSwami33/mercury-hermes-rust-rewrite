use super::*;

async fn start_gateway(dir: &tempfile::TempDir) -> RunningGateway {
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap()
}

#[tokio::test]
async fn client_hello_replays_live_watermarks_and_marks_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(&dir).await;
    assert!(crate::METHODS.contains(&"client.hello"));
    let local = peer(true);
    let call = async |method: &str, params: Value| {
        gateway.shared.dispatch(method, &params, &local).await
    };

    let sid = call("session.create", json!({"title":"Hello"})).await.unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let session = gateway.shared.session(&sid).await.unwrap();
    gateway.shared.emit(&session, "message.delta", json!({"text":"hi"}));
    gateway.shared.emit(&session, "message.done", json!({"text":"done"}));
    let (sequence, replay_epoch) = {
        let view = lock(&session.view);
        (view.sequence, view.replay_epoch.clone())
    };
    drop(session);
    let gateway_epoch = gateway.shared.epoch.clone();

    let hello = call(
        "client.hello",
        json!({
            "capabilities": {
                "server_requests": true,
                "client": {"name":"desktop","version":"1.0","kind":"desktop"},
            },
            "replay_epoch": gateway_epoch,
            "watermarks": {sid.clone(): 0, "no-such-session": 0},
            "session_epochs": {sid.clone(): replay_epoch.clone()},
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        hello["capabilities_result"],
        json!({"server_requests":[],"declines_not_shown":false,"canonical_clarify_batch":false})
    );
    assert_eq!(hello["skin_etag"], "");
    // No server-to-client request producer exists, so the union is
    // omitted rather than claimed empty.
    assert!(hello.get("open_requests").is_none());
    let rows = hello["per_session_replay"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let live = rows.iter().find(|row| row["session_id"] == sid.as_str()).unwrap();
    assert_eq!(live["count"], 2);
    assert_eq!(live["events"].as_array().unwrap().len(), 2);
    assert_eq!(live["latest_seq"], sequence);
    assert_eq!(live["last_sequence"], sequence);
    assert_eq!(live["epoch"], gateway_epoch.as_str());
    assert_eq!(live["replay_epoch"], replay_epoch.as_str());
    assert_eq!(live["truncated"], false);
    assert_eq!(live["snapshot_required"], false);
    assert_eq!(live["open_requests"], Value::Null);
    assert_eq!(live["error"], Value::Null);
    let missing = rows
        .iter()
        .find(|row| row["session_id"] == "no-such-session")
        .unwrap();
    assert_eq!(missing["snapshot_required"], true);
    assert_eq!(missing["truncated"], true);
    assert_eq!(missing["count"], 0);
    assert_eq!(missing["latest_seq"], 0);
    assert_eq!(missing["replay_epoch"], gateway_epoch.as_str());

    // A stale per-session epoch, a cursor without its epoch, a foreign
    // profile claim, and a stale gateway epoch each force a snapshot.
    for params in [
        json!({"watermarks":{sid.clone():0},"session_epochs":{sid.clone():"stale"}}),
        json!({"watermarks":{sid.clone():1}}),
        json!({"watermarks":{sid.clone():0},"session_epochs":{sid.clone():replay_epoch.clone()},"session_profiles":{sid.clone():"other-profile"}}),
        json!({"replay_epoch":"stale-gateway","watermarks":{sid.clone():0},"session_epochs":{sid.clone():replay_epoch.clone()}}),
    ] {
        let stale = call("client.hello", params).await.unwrap();
        let row = &stale["per_session_replay"][0];
        assert_eq!(row["snapshot_required"], true);
        assert_eq!(row["count"], 0);
        assert_eq!(row["events"].as_array().unwrap().len(), 0);
        assert_eq!(row["latest_seq"], sequence);
    }

    let empty = call("client.hello", json!({})).await.unwrap();
    assert_eq!(empty["per_session_replay"].as_array().unwrap().len(), 0);
    assert!(empty.get("open_requests").is_none());

    for params in [
        json!({"watermarks":{sid.clone():"zero"}}),
        json!({"watermarks":{sid.clone():-1}}),
        json!({"session_epochs":{sid.clone():3}}),
        json!({"replay_epoch":3}),
        json!({"replay_epoch":"x".repeat(257)}),
        json!({"watermarks":{"x".repeat(257):0}}),
        json!({"session_epochs":{sid.clone():"x".repeat(257)}}),
        json!({"capabilities":{"server_requests":"yes"}}),
        json!({"capabilities":{"bogus":true}}),
        json!({"capabilities":{"client":{"name":3}}}),
        json!({"capabilities":{"device":"mine"}}),
        json!({"nope":{}}),
    ] {
        assert!(call("client.hello", params).await.is_err(), "mistyped hello params refuse");
    }
    let oversized: std::collections::BTreeMap<String, u64> =
        (0..257).map(|index| (format!("session-{index}"), 0)).collect();
    assert!(
        call("client.hello", json!({"watermarks":oversized})).await.is_err(),
        "oversized watermarks refuse"
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn client_hello_caps_combined_replay_without_partial_windows() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(&dir).await;
    let local = peer(true);
    let mut watermarks = std::collections::BTreeMap::new();
    let payload = "x".repeat(450_000);
    for _ in 0..5 {
        let created = gateway.shared.dispatch("session.create", &json!({"title":"Window"}), &local).await.unwrap();
        let sid = created["session_id"].as_str().unwrap();
        let session = gateway.shared.session(sid).await.unwrap();
        gateway.shared.emit(&session, "message.delta", json!({"text":payload}));
        watermarks.insert(sid.to_owned(), 0);
    }
    let reply = gateway.shared.dispatch(
        "client.hello", &json!({"watermarks":watermarks}), &local,
    ).await.unwrap();
    let rows = reply["per_session_replay"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    assert_eq!(rows.iter().filter(|row| row["count"] == 1).count(), 4);
    let last = &rows[4];
    assert_eq!(last["count"], 0);
    assert_eq!(last["events"], json!([]));
    assert_eq!(last["snapshot_required"], true);
    assert_eq!(last["truncated"], true);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn discovery_matches_the_connection_and_preserves_dispatch_errors() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(&dir).await;
    let local = peer(true);
    let remote = peer(false);
    let legacy = Peer {
        canonical: false,
        ..peer(false)
    };
    for client in [&local, &remote, &legacy] {
        let call = async |method: &str| gateway.shared.dispatch(method, &json!({}), client).await;
        let discovery = call("rpc.discover").await.unwrap();
        let names = discovery["methods"].as_array().unwrap();
        for method in [
            "session.create",
            "session.resume",
            "prompt.submit",
            "session.history",
            "approval.respond",
            "gateway.ping",
            "setup.runtime_check",
            "setup.status",
            "onboarding.state",
        ] {
            assert!(names.contains(&json!(method)), "missing {method}");
        }
        for method in [
            "terminal.resize",
            "config.set",
            "cron.submit",
            "cron.cancel",
            "image.attach",
            "messaging.status",
            "telegram.status",
            "provider.set",
            "model.save_key",
            "model.disconnect",
            "shell.exec",
            "memory.notes",
            "memory.providers",
            "memory.provider.set",
            "plugins.memory.sync",
        ] {
            assert_eq!(
                names.contains(&json!(method)),
                client.local_native,
                "{method}"
            );
        }
        for method in [
            "session.search",
            "cron.chat",
            "cron.trigger",
            "cron.manage",
            "plugins.manage",
            "session.undo",
            "skills.reload",
            "prompt.resume_queue",
            "prompt.resume_parked",
            "prompt.resolve_unknown",
        ] {
            assert_eq!(names.contains(&json!(method)), client.canonical, "{method}");
        }
        let features = call("gateway.capabilities").await.unwrap();
        assert_eq!(features["per_session_exclusive_submit"], true);
        assert_eq!(
            call("client.capabilities").await.unwrap()["server_requests"],
            json!([])
        );
        assert_eq!(call("gateway.ping").await.unwrap()["ok"], true);
        assert!(!names.contains(&json!("fixture.unsupported")));
        let absent = call("fixture.unsupported").await.unwrap_err();
        assert_eq!(absent.code, -32601);
        assert_eq!(absent.data["reason"], "method_not_found");
    }
    let admin = Peer {
        provider_admin: true,
        ..peer(false)
    };
    assert!(admin.advertises("provider.set"));
    assert!(!admin.advertises("config.set"));
    assert!(!admin.advertises("messaging.profile.discord.list"));
    let local_user = Peer {
        provider_admin: false,
        ..peer(true)
    };
    assert!(!local_user.advertises("model.save_key"));
    assert!(local_user.advertises("terminal.resize"));
    for (caller, code, reason) in [
        (&legacy, 4001, "unsupported_control"),
        (&remote, 4403, "permission_denied"),
    ] {
        let denied = gateway
            .shared
            .dispatch("config.set", &json!({}), caller)
            .await
            .unwrap_err();
        assert_eq!(denied.code, code);
        assert_eq!(denied.data["reason"], reason);
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn owner_restart_requires_a_snapshot_and_reuses_the_original_create_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let request = json!({"source":"gui","title":"Restart","request_id":"stable-create"});
    let first = start_gateway(&dir).await;
    let created = first
        .shared
        .dispatch("session.create", &request, &peer(true))
        .await
        .unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();
    let epoch = first.shared.epoch.clone();
    let session = first.shared.session(&sid).await.unwrap();
    let stream = lock(&session.view).replay_epoch.clone();
    drop(session);
    first.shutdown().await.unwrap();

    let second = start_gateway(&dir).await;
    let caller = peer(true);
    let call =
        async |method: &str, params: Value| second.shared.dispatch(method, &params, &caller).await;
    let hello = call(
        "client.hello",
        json!({
            "replay_epoch":epoch,
            "watermarks":{sid.clone():0},
            "session_epochs":{sid.clone():stream},
        }),
    )
    .await
    .unwrap();
    let replay = &hello["per_session_replay"][0];
    assert_eq!(replay["session_id"], sid);
    assert_eq!(replay["snapshot_required"], true);
    assert_eq!(replay["count"], 0);
    let snapshot = call("session.resume", json!({"session_id":sid}))
        .await
        .unwrap();
    assert_eq!(snapshot["session_id"], sid);
    assert_eq!(snapshot["running"], false);
    assert_eq!(
        call("session.create", request).await.unwrap()["session_id"],
        sid
    );
    second.shutdown().await.unwrap();
}
