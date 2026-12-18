use super::*;

/// A saved endpoint whose model is the default an omitted `model` resolves to.
fn save_endpoint(home: &Path, model: &str) {
    let directory = home.join("providers");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join(".sealed-in-tests"), []).unwrap();
    let config = Config {
        kind: mercury_engine::ProviderKind::OpenCodeGo,
        base_url: "http://127.0.0.1:1/v1".into(),
        model: model.into(),
        api_key: "fixture-key".into(),
        ..Default::default()
    };
    mercury_engine::credentials::EndpointStore::open(&directory)
        .unwrap()
        .save(Some("fixture"), "Fixture", &config)
        .unwrap();
}

#[tokio::test]
async fn a_create_retry_judges_an_omitted_model_by_the_committed_session_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    save_endpoint(dir.path(), "default-a");
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config.clone())).await.unwrap();
    let peer = super::peer(true);
    let create = json!({"request_id":"create-once","title":"Named fields","provider":"fixture"});
    let session = gateway.shared.dispatch("session.create", &create, &peer).await.unwrap();
    let sid = session["session_id"].as_str().unwrap().to_owned();
    assert_eq!(session["info"]["model"], "default-a");
    assert_eq!(
        gateway.shared.dispatch("session.create", &create, &peer).await.unwrap()["session_id"],
        sid
    );
    // The user switches the session itself to B. That is not the creation
    // request, so the receipt must keep A.
    let before = gateway
        .shared
        .dispatch("session.resume", &json!({"session_id":sid}), &peer)
        .await
        .unwrap();
    gateway
        .shared
        .dispatch(
            "session.mutate",
            &json!({
                "session_id": sid, "operation": "model", "request_id": "switch-to-b",
                "expected_revision": before["revision"],
                "expected_generation": before["execution_generation"],
                "payload": {"model":"default-b"}
            }),
            &peer,
        )
        .await
        .unwrap();
    gateway.shutdown().await.unwrap();

    // The endpoint's default model moves to B; its scope (base URL, kind, key) stays the same.
    save_endpoint(dir.path(), "default-b");
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let peer = super::peer(true);
    let info = gateway
        .shared
        .dispatch("session.info", &json!({"session_id":sid}), &peer)
        .await
        .unwrap();
    assert_eq!(info["model"], "default-b", "the user's switch is kept");

    let retry = |model: &str| {
        json!({"request_id":"create-once","title":"Named fields","provider":"fixture","model":model})
    };
    // B is a different request than the committed A...
    let refused = gateway
        .shared
        .dispatch("session.create", &retry("default-b"), &peer)
        .await
        .unwrap_err();
    assert_eq!(refused.data["reason"], "request_conflict");
    assert_eq!(refused.data["fields"], json!(["model"]));
    // ...while the committed model and the unchanged omission both replay.
    for request in [retry("default-a"), create] {
        assert_eq!(
            gateway.shared.dispatch("session.create", &request, &peer).await.unwrap()["session_id"],
            sid
        );
    }
    // Order does not change the answer: the refusal and the replays left the evidence alone.
    let refused = gateway
        .shared
        .dispatch("session.create", &retry("default-b"), &peer)
        .await
        .unwrap_err();
    assert_eq!(refused.data["fields"], json!(["model"]));
    gateway.shutdown().await.unwrap();
}
