use super::*;
use crate::messaging::test_support::dispatch;
use mercury_engine::cron::Draft;

#[tokio::test]
async fn import_review_verifies_one_route_then_reopens_with_the_same_next_slot() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "import-review", false);
    let gateway = model
        .gateway(root.path(), vec![push.config(policy())])
        .await;
    push.ready().await;
    let draft = Draft {
        name: "Daily brief".into(),
        prompt: "Produce a digest".into(),
        schedule: "0 8 * * *".into(),
        timezone: "America/New_York".into(),
        deliver: "untrusted".into(),
        ..Default::default()
    };
    let mut jobs = vec![];
    for _ in 0..2 {
        let job = gateway
            .shared
            .scheduler
            .stage_import(draft.clone(), chrono::Utc::now())
            .unwrap();
        assert_eq!(job.deliver, "local");
        assert!(job.import_review_pending() && !job.enabled && job.next_run_at.is_none());
        jobs.push(job);
    }
    let job = &jobs[0];
    assert!(model.requests().is_empty());
    assert!(push.sent.try_recv().is_err());
    let pending = dispatch(&gateway, "cron.manage", &json!({"action":"list"}), true)
        .await
        .unwrap();
    assert_eq!(pending["jobs"][0]["import_review_pending"], true);
    for action in ["resume", "run"] {
        assert!(
            dispatch(
                &gateway,
                "cron.manage",
                &json!({"action":action,"name":job.id}),
                true
            )
            .await
            .is_err()
        );
    }
    let route = push
        .push(dm("route", "destination", "approve this destination"))
        .await
        .route
        .unwrap();
    push.sent().await;
    let before = model.requests().len();
    let deliver = format!("channel:{route}");
    let endpoint = gateway.shared.provider().base_url;
    let request = json!({"action":"activate_import","profile_id":gateway.shared.profile_id, "base_url":endpoint,
        "job_id":job.id, "definition_revision":job.definition_revision,"model":"fixture","deliver":deliver});
    assert!(
        dispatch(&gateway, "cron.manage", &request, true)
            .await
            .is_err()
    );
    dispatch(
        &gateway,
        "provider.set",
        &json!({"base_url":endpoint, "model":"missing-model","api_key":"fixture-only"}),
        true,
    )
    .await
    .unwrap();
    let mut missing = request.clone();
    missing["model"] = json!("missing-model");
    assert!(
        dispatch(&gateway, "cron.manage", &missing, true)
            .await
            .is_err()
    );
    dispatch(
        &gateway,
        "provider.set",
        &json!({"base_url":endpoint, "model":"fixture","api_key":"fixture-only"}),
        true,
    )
    .await
    .unwrap();
    assert_eq!(
        dispatch(&gateway, "cron.manage", &request, false)
            .await
            .unwrap_err(),
        4403
    );
    for (field, invalid) in [
        ("profile_id", json!("other")),
        ("base_url", json!("http://127.0.0.1:1/v1")),
        ("model", json!("second-model")),
        ("definition_revision", json!(job.definition_revision + 1)),
        (
            "deliver",
            json!(format!("channel:route-{}", "c".repeat(64))),
        ),
        ("deliver", Value::Null),
        ("deliver", json!("")),
        ("deliver", json!("external")),
    ] {
        let mut wrong = request.clone();
        wrong[field] = invalid;
        assert!(
            dispatch(&gateway, "cron.manage", &wrong, true)
                .await
                .is_err(),
            "{field}"
        );
    }
    // Save a separate profile default and reselect the direct provider.
    // The scheduler must not claim an occurrence on a different endpoint.
    mercury_engine::models::register_cliproxyapi(&REPORT);
    let home = gateway.shared.library.root();
    let proxy = mercury_engine::Config {
        kind: mercury_engine::ProviderKind::CliProxyApi,
        base_url: "http://127.0.0.1:8317/v1".into(),
        model: "profile-model".into(),
        api_key: "proxy-fixture".into(),
        cliproxyapi: Some(Default::default()),
        ..Default::default()
    };
    let store = mercury_engine::credentials::EndpointStore::open(&home.join("providers")).unwrap();
    store.save(Some("proxy"), "CLIProxyAPI", &proxy).unwrap();
    let saved = store.config("proxy").unwrap();
    let binding =
        crate::provider_catalog::ModelEndpoint::new(Some("proxy".into()), &saved).unwrap();
    gateway
        .shared
        .save_profile_model(crate::provider_catalog::Selection {
            endpoint: Some(binding),
            config: saved,
            group: None,
        })
        .unwrap();
    dispatch(
        &gateway,
        "provider.set",
        &json!({"base_url":endpoint,"model":"fixture","api_key":"fixture-only"}),
        true,
    )
    .await
    .unwrap();
    assert_eq!(
        gateway.shared.profile_model().config.base_url,
        proxy.base_url
    );
    assert_ne!(gateway.shared.provider().base_url, proxy.base_url);
    assert!(
        dispatch(&gateway, "cron.manage", &request, true)
            .await
            .is_err()
    );
    let paused = gateway
        .shared
        .scheduler
        .jobs()
        .unwrap()
        .into_iter()
        .find(|row| row.id == job.id)
        .unwrap();
    assert!(paused.import_review_pending() && !paused.enabled && paused.next_run_at.is_none());
    assert_eq!(paused.definition_revision, job.definition_revision);
    std::fs::remove_file(home.join("default-cpa-model.json")).unwrap();
    let activated = dispatch(&gateway, "cron.manage", &request, true)
        .await
        .unwrap();
    assert!(
        dispatch(&gateway, "cron.manage", &request, true)
            .await
            .is_err()
    );
    let row = &activated["job"];
    assert_eq!(row["deliver"], deliver);
    assert_eq!(row["model"], "fixture");
    assert_eq!(row["provider"], endpoint);
    assert_eq!(row["timezone"], "America/New_York");
    assert_eq!(row["import_review_pending"], false);
    assert!(row["next_run_at"].is_string());
    assert!(!row.to_string().contains("fixture-only"));
    assert_eq!(model.requests().len(), before);
    assert!(push.sent.try_recv().is_err());
    gateway.shutdown().await.unwrap();

    let restarted = model
        .gateway(root.path(), vec![push.config(policy())])
        .await;
    let restored = restarted.shared.scheduler.jobs().unwrap();
    let first = restored.iter().find(|r| r.id == job.id).unwrap();
    assert!(first.enabled && !first.import_review_pending());
    assert_eq!(first.deliver, deliver);
    assert_eq!(first.timezone(), "America/New_York");
    assert_eq!(first.next_run_at.as_deref(), row["next_run_at"].as_str());
    assert_eq!(first.provider.as_deref(), Some(endpoint.as_str()));
    let second = restored.iter().find(|r| r.id == jobs[1].id).unwrap();
    assert!(second.import_review_pending() && !second.enabled && second.next_run_at.is_none());
    assert_eq!(model.requests().len(), before);
    assert!(push.sent.try_recv().is_err());
    restarted.shutdown().await.unwrap();
}
