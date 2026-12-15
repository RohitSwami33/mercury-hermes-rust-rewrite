use super::*;

#[tokio::test]
async fn cron_manage_protects_scheduled_tickets_and_recovers_the_owners_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now();
    let store = cron::Store::open_gateway(dir.path()).unwrap();
    let job = store
        .create(
            cron::Draft {
                prompt: "report".into(),
                schedule: "in 1m".into(),
                deliver: "inbox".into(),
                ..Default::default()
            },
            now - chrono::Duration::seconds(65),
        )
        .unwrap();
    let ticket = store.arm_external("default", &job.id, now).unwrap();
    let mut call = json!(ticket);
    call["action"] = json!("fire");
    let first = store.fire_external(&ticket.fire, now, true).unwrap();
    let claim = store.gateway_claims().unwrap().pop().unwrap();
    store.begin(&claim, now).unwrap();
    store
        .finish_gateway_inbox(&claim, "ready".into(), now)
        .unwrap();
    drop(store);

    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config))
        .await
        .unwrap();
    let local = peer(true);
    let rpc = async |params: &Value| gateway.shared.dispatch("cron.manage", params, &local).await;
    let other = gateway
        .shared
        .scheduler
        .create(
            cron::Draft {
                prompt: "later".into(),
                schedule: "in 15m".into(),
                ..Default::default()
            },
            now,
        )
        .unwrap();
    let arm = json!({"action":"arm","profile_id":"default","job_id":other.id});
    for params in [&arm, &call] {
        assert_eq!(
            gateway
                .shared
                .dispatch("cron.manage", params, &peer(false))
                .await
                .unwrap_err()
                .code,
            4403
        );
        let mut wrong = params.clone();
        wrong["profile_id"] = json!("other");
        assert!(rpc(&wrong).await.is_err());
    }
    let mut early = rpc(&arm).await.unwrap();
    assert_eq!(early["fire_at"], other.next_run_at.unwrap());
    assert!(
        !rpc(&json!({}))
            .await
            .unwrap()
            .to_string()
            .contains(early["token"].as_str().unwrap())
    );
    early["action"] = json!("fire");
    assert!(rpc(&early).await.is_err());
    let mut bad = call.clone();
    bad["token"] = json!("invalid");
    assert!(rpc(&bad).await.is_err());
    let receipt = rpc(&call).await.unwrap();
    assert_eq!(receipt["status"], "duplicate");
    assert_eq!(receipt["run_id"], first.run_id);
    gateway.shared.admission_paused.cancel();
    for params in [&arm, &call] {
        assert_eq!(rpc(params).await.unwrap_err().code, 4001);
    }
    assert_eq!(gateway.shared.scheduler.all_runs().unwrap().len(), 1);
    assert_eq!(gateway.shared.scheduler.inbox_items(10).unwrap().0.len(), 1);
    gateway.shutdown().await.unwrap();
}
