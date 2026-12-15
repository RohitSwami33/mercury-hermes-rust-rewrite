use super::*;

#[tokio::test]
async fn terminal_resize_records_the_client_width_on_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    // Reading is independent of permission to persist a client setting.
    let operation = crate::teams::actions::classify("terminal.resize", &json!({"session_id":"s"})).unwrap();
    assert_eq!(operation.target, crate::teams::actions::Target::Session);
    assert_eq!(operation.actions, &["view_session"]);
    let write = crate::teams::actions::classify("terminal.resize", &json!({"session_id":"s","cols":120})).unwrap();
    assert_eq!(write.target, crate::teams::actions::Target::Session);
    assert_eq!(write.actions, &["control_session"]);
    assert!(!crate::static_methods().any(|name| name == "browser.manage"));

    // Shape probes fail on params, never -32601 (the method is registered).
    let probe = call("terminal.resize", json!({})).await.unwrap_err();
    assert_eq!(probe.code, -32602, "{probe:?}");
    assert_ne!(probe.code, -32601);

    // Unknown sessions answer typed not_found, like sibling session verbs.
    let missing = call("terminal.resize", json!({"session_id":"missing-session","cols":120})).await.unwrap_err();
    assert_eq!(missing.code, 4004, "{missing:?}");
    assert_eq!(missing.data["reason"], "not_found");

    let sid = call("session.create", json!({"title":"Resize live"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id":sid})).await.unwrap();
    let session = gateway.shared.session(&sid).await.unwrap();
    let session_dir = gateway.shared.library.session_dir(&sid).unwrap();

    // No width named yet: the default answers and nothing is recorded.
    assert_eq!(call("terminal.resize", json!({"session_id":sid})).await.unwrap(), json!({"cols":80}));
    assert_eq!(lock(&session.settings).cols, None);

    // Rows are not in the contract, and neither is any other extra key.
    let rows = call("terminal.resize", json!({"session_id":sid,"cols":120,"rows":40})).await.unwrap_err();
    assert_eq!(rows.code, -32602, "{rows:?}");
    assert_eq!(lock(&session.settings).cols, None);
    for bad in [
        json!({"session_id":sid,"cols":"wide"}),
        json!({"session_id":sid,"cols":12.5}),
        json!({"session_id":sid,"cols":-5}),
        json!({"session_id":sid,"cols":true}),
        json!({"session_id":"  ","cols":120}),
        json!({"session_id":sid,"profile":7,"cols":120}),
    ] {
        assert_eq!(call("terminal.resize", bad.clone()).await.unwrap_err().code, -32602, "{bad}");
    }
    assert_eq!(lock(&session.settings).cols, None);

    // A foreign profile label refuses at dispatch, before the handler.
    let foreign = call("terminal.resize", json!({"session_id":sid,"profile":"other-profile","cols":120})).await.unwrap_err();
    assert_eq!(foreign.code, 4001, "{foreign:?}");

    // Recording a width lands in the live settings and on disk.
    let recorded = call("terminal.resize", json!({"session_id":sid,"profile":null,"cols":120})).await.unwrap();
    assert_eq!(recorded, json!({"cols":120}));
    assert_eq!(lock(&session.settings).cols, Some(120));
    assert_eq!(Settings::read(&session_dir).unwrap().cols, Some(120));

    // Absent or null cols records nothing new and answers the record.
    assert_eq!(call("terminal.resize", json!({"session_id":sid})).await.unwrap(), json!({"cols":120}));
    assert_eq!(call("terminal.resize", json!({"session_id":sid,"cols":null})).await.unwrap(), json!({"cols":120}));

    // Bounds mirror the host-terminal frame clamp: 1 to 2000 columns.
    assert_eq!(call("terminal.resize", json!({"session_id":sid,"cols":0})).await.unwrap(), json!({"cols":1}));
    assert_eq!(call("terminal.resize", json!({"session_id":sid,"cols":100000})).await.unwrap(), json!({"cols":2000}));
    assert_eq!(lock(&session.settings).cols, Some(2000));

    // Compare-first: re-recording the same width answers without
    // rewriting (or syncing) the settings file again.
    let settings_file = session_dir.join("gateway.json");
    let written_at = std::fs::metadata(&settings_file).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(10));
    assert_eq!(call("terminal.resize", json!({"session_id":sid,"cols":2000})).await.unwrap(), json!({"cols":2000}));
    assert_eq!(std::fs::metadata(&settings_file).unwrap().modified().unwrap(), written_at);

    // Writes need the private local client, like `session.save`.
    let remote = peer(false);
    let refused = gateway.shared.dispatch("terminal.resize", &json!({"session_id":sid,"cols":90}), &remote).await.unwrap_err();
    assert_eq!(refused.code, 4403, "{refused:?}");
    assert_eq!(lock(&session.settings).cols, Some(2000));

    // A stored-only session resolves the same way, default included.
    let stored_sid = call("session.create", json!({"title":"Resize stored"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    assert_eq!(call("terminal.resize", json!({"session_id":stored_sid})).await.unwrap(), json!({"cols":80}));
    assert_eq!(call("terminal.resize", json!({"session_id":stored_sid,"cols":90})).await.unwrap(), json!({"cols":90}));

    // A second session whose width is recorded now, left stored-only
    // across the restart below, exercises the stored compare-first path.
    let untouched_sid = call("session.create", json!({"title":"Resize untouched"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    assert_eq!(call("terminal.resize", json!({"session_id":untouched_sid,"cols":90})).await.unwrap(), json!({"cols":90}));

    // The record survives a gateway restart.
    call("terminal.resize", json!({"session_id":sid,"cols":120})).await.unwrap();
    drop(session);
    gateway.shutdown().await.unwrap();
    let config2 = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway2 = Gateway::start(GatewayConfig::new(dir.path(), config2)).await.unwrap();
    let local2 = peer(true);
    // Compare-first on a stored session: after the restart it is not
    // live; asking for the record or re-naming the recorded width
    // answers from disk without opening it, while a changed width is
    // the path that opens and records.
    assert!(!gateway2.shared.sessions.lock().await.contains_key(&untouched_sid));
    assert_eq!(gateway2.shared.dispatch("terminal.resize", &json!({"session_id":untouched_sid}), &local2).await.unwrap(), json!({"cols":90}));
    assert!(!gateway2.shared.sessions.lock().await.contains_key(&untouched_sid));
    assert_eq!(gateway2.shared.dispatch("terminal.resize", &json!({"session_id":untouched_sid,"cols":90}), &local2).await.unwrap(), json!({"cols":90}));
    assert!(!gateway2.shared.sessions.lock().await.contains_key(&untouched_sid));
    assert_eq!(gateway2.shared.dispatch("terminal.resize", &json!({"session_id":untouched_sid,"cols":91}), &local2).await.unwrap(), json!({"cols":91}));
    assert!(gateway2.shared.sessions.lock().await.contains_key(&untouched_sid));
    gateway2.shared.dispatch("session.resume", &json!({"session_id":sid}), &local2).await.unwrap();
    let restored = gateway2.shared.dispatch("terminal.resize", &json!({"session_id":sid}), &local2).await.unwrap();
    assert_eq!(restored, json!({"cols":120}));
    gateway2.shutdown().await.unwrap();
}
