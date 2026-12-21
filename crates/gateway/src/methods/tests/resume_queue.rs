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
async fn resume_queue_releases_the_parked_fifo() {
    let dir = tempfile::tempdir().unwrap();
    let local = peer(true);
    let sid = {
        let gateway = start_gateway(&dir).await;
        assert!(crate::METHODS.contains(&"prompt.resume_queue"));
        let created = gateway
            .shared
            .dispatch("session.create", &json!({"title":"Queued"}), &local)
            .await
            .unwrap();
        let sid = created["session_id"].as_str().unwrap().to_owned();
        let session_dir = gateway.shared.library.session_dir(&sid).unwrap();
        gateway.shutdown().await.unwrap();
        // Seed the legacy queue the stored-session open imports as parked.
        std::fs::write(
            session_dir.join("queued-prompts.json"),
            serde_json::to_vec(&json!({"entries":[
                {"id":1,"text":"first parked","attachments":[]},
                {"id":2,"text":"second parked","attachments":[]},
            ]}))
            .unwrap(),
        )
        .unwrap();
        sid
    };

    let gateway = start_gateway(&dir).await;
    // A fresh socket after the restart: the first boot's peer carries a
    // live lane from the stopped gateway that would skip subscribing.
    let local = peer(true);
    let call = async |method: &str, params: Value| {
        gateway.shared.dispatch(method, &params, &local).await
    };
    call("session.resume", json!({"session_id":sid})).await.unwrap();
    {
        let session = gateway.shared.session(&sid).await.unwrap();
        let view = lock(&session.view);
        let statuses: Vec<&str> = view
            .authority
            .receipts
            .iter()
            .map(|receipt| receipt.status.as_str())
            .collect();
        assert_eq!(statuses, vec!["parked", "parked"]);
    }

    // A valid head cannot authorize release of a stale later receipt.
    let live = gateway.shared.session(&sid).await.unwrap();
    {
        let mut view = lock(&live.view);
        view.authority.receipts[1].route_generation += 1;
    }
    let stale = call("prompt.resume_queue", json!({"session_id":sid})).await.unwrap_err();
    assert_eq!(stale.data["reason"], "stale_route");
    {
        let mut view = lock(&live.view);
        assert!(view.authority.receipts.iter().all(|receipt| receipt.status == "parked"));
        view.authority.receipts[1].route_generation -= 1;
    }
    drop(live);

    // Let the release commit, then fail the independent queue claim write.
    let db = rusqlite::Connection::open(dir.path().join("mercury.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_resumed_claim BEFORE UPDATE OF body ON receipts
         WHEN json_extract(OLD.body, '$.status') = 'queued'
           AND json_extract(NEW.body, '$.status') = 'started'
         BEGIN SELECT RAISE(ABORT, 'fixture rejected resumed claim'); END;",
    ).unwrap();
    assert!(call("prompt.resume_queue", json!({"session_id":sid})).await.is_err());
    let (failed_generation, failure) = {
        let session = gateway.shared.session(&sid).await.unwrap();
        let view = lock(&session.view);
        assert!(view.authority.receipts.iter().all(|receipt| receipt.status == "queued"));
        (view.generation, view.queued_claim_failure().unwrap().clone())
    };
    db.execute_batch("DROP TRIGGER reject_resumed_claim;").unwrap();

    let mut other = peer(false);
    other.principal = Some(Principal::scoped(gateway.shared.profile_id.clone(), SessionGrant {
        actor: "other".into(), sessions: [sid.clone()].into(), operations: [SessionOperation::Submit, SessionOperation::Control].into(),
    }));
    let live = gateway.shared.session(&sid).await.unwrap();
    other.subscribe(&live, &sid);
    let error = gateway.shared.resume_queue(&json!({"session_id":sid}), &other).await.unwrap_err();
    assert_eq!(error.data["reason"], "permission_denied");
    // A replacement naming an ended turn must not move ahead of the failed head
    // and hide the controller's retry. Ordinary submissions can still wait behind it.
    let replacement = json!({
        "session_id":sid,"text":"replacement","interrupt_admission_id":"finished"
    });
    let busy = gateway.shared.dispatch("prompt.submit", &replacement, &other).await.unwrap_err();
    assert_eq!(busy.data["reason"], "session_busy");
    let follower = gateway.shared.dispatch("prompt.submit", &json!({
        "session_id":sid,"text":"another actor","queued":true,"submission_id":"follower"
    }), &other).await.unwrap();
    assert_eq!(follower["status"], "queued");
    gateway.shared.start_next(live.clone()).unwrap();
    gateway.shared.start_next_for(live.clone(), Some(&other)).unwrap();
    {
        let view = lock(&live.view);
        assert_eq!(view.generation, failed_generation);
        assert_eq!(view.queued_claim_failure(), Some(&failure));
        assert_eq!(view.authority.receipts.len(), 3);
        assert_eq!(failure["admission_id"], view.authority.receipts[0].id);
    }
    drop(live);

    let handle = call("prompt.resume_queue", json!({"session_id":sid})).await.unwrap();
    assert_eq!(handle["ref"]["session_id"], sid.as_str());
    assert_eq!(handle["ref"]["profile_id"], gateway.shared.profile_id.as_str());
    assert_eq!(handle["instance_id"], gateway.shared.instance_id.as_str());
    assert_eq!(handle["authority_epoch"], gateway.shared.authority_epoch);
    assert!(handle["execution_generation"].as_u64().unwrap() > failed_generation);
    assert!(matches!(
        handle["execution_state"].as_str(),
        Some("running" | "waiting" | "idle")
    ));
    assert_eq!(handle.as_object().unwrap().len(), 6);
    {
        let session = gateway.shared.session(&sid).await.unwrap();
        let view = lock(&session.view);
        assert!(view.queued_claim_failure().is_none());
        assert_eq!(view.authority.receipts[0].generation, failed_generation + 1);
        assert!(
            view.authority.receipts.iter().all(|receipt| receipt.status != "parked"),
            "no receipt stays parked after the queue resumes"
        );
    }

    // A second release has nothing held: same handle shape, no error.
    let again = call("prompt.resume_queue", json!({"session_id":sid})).await.unwrap();
    assert_eq!(again["ref"]["session_id"], sid.as_str());
    assert!(again["execution_state"].is_string());

    assert!(call("prompt.resume_queue", json!({})).await.is_err(), "session_id is required");
    assert!(
        call("prompt.resume_queue", json!({"session_id":"no-such-session"})).await.is_err(),
        "unknown sessions refuse"
    );
    let mut legacy = peer(true);
    legacy.canonical = false;
    assert!(
        gateway
            .shared
            .dispatch("prompt.resume_queue", &json!({"session_id":sid}), &legacy)
            .await
            .is_err(),
        "a native session is required"
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn resume_queue_noops_when_nothing_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(&dir).await;
    let local = peer(true);
    let call = async |method: &str, params: Value| {
        gateway.shared.dispatch(method, &params, &local).await
    };
    let sid = call("session.create", json!({"title":"Clear"})).await.unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    call("session.resume", json!({"session_id":sid})).await.unwrap();
    let before = call("session.info", json!({"session_id":sid})).await.unwrap();
    let handle = call("prompt.resume_queue", json!({"session_id":sid})).await.unwrap();
    assert_eq!(handle["execution_state"], "idle");
    assert_eq!(handle["revision"], before["revision"]);
    assert_eq!(handle["execution_generation"], before["execution_generation"]);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn resume_queue_expands_legacy_group_rounds_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let first = library.create_bot("Ada", "", "", "").unwrap();
    let second = library.create_bot("Bo", "", "", "").unwrap();
    let group = library.create_group("Team", &[first.name.clone(), second.name.clone()]).unwrap();
    let chat = library.group_chat(&group.id).unwrap();
    std::fs::write(
        chat.directory.join("queued-prompts.json"),
        br#"{"entries":[{"id":1,"text":"first round","attachments":[]},{"id":2,"text":"second round","attachments":[]}]}"#,
    ).unwrap();
    let gateway = start_gateway(&dir).await;
    let local = peer(true);
    let params = json!({"session_id":chat.id});
    gateway.shared.dispatch("session.resume", &params, &local).await.unwrap();
    gateway.shared.dispatch("prompt.resume_queue", &params, &local).await.unwrap();
    {
        let session = gateway.shared.session(&chat.id).await.unwrap();
        let view = lock(&session.view);
        let members: Vec<_> = view.authority.receipts.iter()
            .map(|receipt| receipt.group.as_ref().expect("group member"))
            .collect();
        assert_eq!(members.len(), 4);
        assert_eq!(members.iter().map(|member| member.name.as_str()).collect::<Vec<_>>(),
            vec![first.name.as_str(), second.name.as_str(), first.name.as_str(), second.name.as_str()]);
        let first_id = library.bot_registration(&first.name).unwrap();
        let second_id = library.bot_registration(&second.name).unwrap();
        assert_eq!(members[0].registration_id.as_ref(), Some(&first_id));
        assert_eq!(members[1].registration_id.as_ref(), Some(&second_id));
        assert_eq!(members[0].registration_id, members[2].registration_id);
        assert_eq!(members[1].registration_id, members[3].registration_id);
        assert_eq!(members[0].round, members[1].round);
        assert_eq!(members[2].round, members[3].round);
        assert_ne!(members[0].round, members[2].round);
    }
    gateway.shutdown().await.unwrap();
}
