use super::*;

#[cfg(unix)]
#[tokio::test]
async fn worker_persist_blocked_behind_registry_lock_refuses_after_new_prompt() {
    use fs2::FileExt;

    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    let birth = crate::worker_executions::live_birth(pid).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Worker chat"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let resumed = call("session.resume", json!({"session_id":sid})).await.unwrap();
    let generation = resumed["execution_generation"].as_u64().unwrap();
    let profile_id = gateway.shared.profile_id.clone();
    let epoch = gateway.shared.authority_epoch;
    let secret = "w".repeat(32);
    let scope = |execution_id: &str| {
        json!({
            "profile_id": profile_id,
            "session_id": sid,
            "execution_id": execution_id,
            "generation": generation,
            "pid": pid,
            "birth": birth,
            "secret": secret,
        })
    };
    let mut register_params = scope("compute-fixture");
    register_params["kind"] = json!("compute");
    call("worker.register", register_params).await.unwrap();
    call("worker.adopt", scope("compute-fixture")).await.unwrap();

    // Hold the registry lock so the persist spawned below blocks inside its
    // claim check, before it can snapshot the session generation.
    let lock_path = dir.path().join("workers").join("executions.json.lock");
    let registry_lock = std::fs::OpenOptions::new().read(true).write(true).open(&lock_path).unwrap();
    registry_lock.lock_exclusive().unwrap();

    let mut persist_params = scope("compute-fixture");
    persist_params["epoch"] = json!(epoch);
    persist_params["sequence"] = json!(1);
    persist_params["operation"] = json!("session.title");
    persist_params["payload"] = json!({"title":"Blocked Title","source":"user"});
    let shared = gateway.shared.clone();
    let blocked_persist = tokio::spawn(async move {
        let claim_peer = peer(true);
        shared.dispatch("worker.persist", &persist_params, &claim_peer).await
    });
    // Give the spawned persist time to reach the registry lock.
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!blocked_persist.is_finished(), "persist finished before the registry lock was released");
    }

    // A new prompt advances the session generation while the persist waits.
    call("prompt.submit", json!({"session_id":sid,"request_id":"advance-generation","text":"new prompt"})).await.unwrap();
    let advanced = {
        let session = gateway.shared.session(&sid).await.unwrap();
        lock(&session.view).generation
    };
    assert!(advanced > generation, "prompt did not advance the generation");

    registry_lock.unlock().unwrap();
    drop(registry_lock);
    let refused = blocked_persist.await.unwrap().unwrap_err();
    assert_eq!(refused.data["reason"], "stale_generation", "{refused:?}");
    // No receipt was committed and the title write never landed.
    let registry_file: Value = serde_json::from_str(&std::fs::read_to_string(dir.path().join("workers").join("executions.json")).unwrap()).unwrap();
    assert_eq!(registry_file["receipts"].as_array().unwrap().len(), 0, "{registry_file}");
    assert_eq!(gateway.shared.library.session(&sid).unwrap().title, "Worker chat");

    child.kill().unwrap();
    child.wait().unwrap();
    gateway.shutdown().await.unwrap();
}
