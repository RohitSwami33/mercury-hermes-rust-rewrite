use super::*;

#[cfg(unix)]
#[tokio::test]
async fn queued_worker_operations_refuse_a_stale_generation_after_a_new_prompt() {
    use fs2::FileExt as _;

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
    let sid = call("session.create", json!({"title":"Original Title"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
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
    let mut register_params = scope("compute-race");
    register_params["kind"] = json!("compute");
    call("worker.register", register_params.clone()).await.unwrap();
    call("worker.adopt", scope("compute-race")).await.unwrap();

    // Hold the registry file lock: the persist call blocks inside the
    // registry before it may read the session generation, exactly like a
    // persist queued behind another registry writer.
    let lock_path = dir.path().join("workers").join("executions.json.lock");
    let registry_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    registry_lock.lock_exclusive().unwrap();

    let dispatch = |method: &'static str, params: Value| {
        let shared = gateway.shared.clone();
        tokio::spawn(async move { shared.dispatch(method, &params, &peer(true)).await })
    };
    let register = dispatch("worker.register", register_params);
    let adopt = dispatch("worker.adopt", scope("compute-race"));
    let mut persist_params = scope("compute-race");
    persist_params["epoch"] = json!(epoch);
    persist_params["sequence"] = json!(1);
    persist_params["operation"] = json!("session.title");
    persist_params["payload"] = json!({"title":"Stale Title","source":"user"});
    let blocked = dispatch("worker.persist", persist_params);
    // Give the blocked persist time to reach the registry lock, then admit
    // a new prompt: claiming it advances the session generation.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!blocked.is_finished(), "persist finished before the prompt");
    call(
        "prompt.submit",
        json!({"session_id":sid,"request_id":"race-prompt","text":"advance the generation"}),
    )
    .await
    .unwrap();
    let resumed = call("session.resume", json!({"session_id":sid})).await.unwrap();
    let advanced = resumed["execution_generation"].as_u64().unwrap();
    assert!(advanced > generation, "prompt must advance the generation ({generation} -> {advanced})");

    registry_lock.unlock().unwrap();
    drop(registry_lock);
    for job in [register, adopt, blocked] {
        let refused = job.await.unwrap().unwrap_err();
        assert_eq!(refused.data["reason"], "stale_generation", "{refused:?}");
    }
    assert_eq!(gateway.shared.library.session(&sid).unwrap().title, "Original Title");
    // No receipt was committed for the refused sequence.
    let registry_file: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("workers").join("executions.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(registry_file["receipts"], json!([]), "{registry_file}");

    child.kill().unwrap();
    child.wait().unwrap();
    gateway.shutdown().await.unwrap();
}
