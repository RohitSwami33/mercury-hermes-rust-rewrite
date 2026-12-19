use super::*;

#[tokio::test]
async fn session_prune_modes_never_delete_live_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    // An ended (archived, closed) chat and a running live one.
    let old = call("session.create", json!({"title":"Old"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.close", json!({"session_id":old})).await.unwrap();
    call("catalog.session.set", json!({"session_id":old,"archived":true})).await.unwrap();
    let running = call("session.create", json!({"title":"Running"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let live = shared.session(&running).await.unwrap();
    lock(&live.view).running = true;
    call("catalog.session.set", json!({"session_id":running,"archived":true})).await.unwrap();
    // Dry run counts the ended chat without deleting anything.
    let dry = call("session.prune", json!({"filters":{"older_than_days":0},"dry_run":true})).await.unwrap();
    assert_eq!(dry["deleted"], 1, "{dry}");
    assert_eq!(dry["skipped"], 1, "{dry}");
    assert_eq!(dry["dry_run"], true);
    assert!(shared.library.session(&old).is_ok());
    // The real prune deletes only the ended chat; the running one survives.
    let pruned = call("session.prune", json!({"filters":{"older_than_days":0}})).await.unwrap();
    assert_eq!(pruned["deleted"], 1, "{pruned}");
    assert_eq!(pruned["skipped"], 1, "{pruned}");
    assert!(shared.library.session(&old).is_err());
    assert!(shared.library.session(&running).is_ok());
    lock(&live.view).running = false;
    // Named ids: the live and the unknown session are skipped, in order.
    let named = call("session.prune", json!({"ids":[running,"missing"]})).await.unwrap();
    assert_eq!(named["deleted"], 0, "{named}");
    assert_eq!(named["skipped_ids"], json!([running,"missing"]));
    // Exactly one mode is required.
    assert!(call("session.prune", json!({})).await.is_err());
    assert!(call("session.prune", json!({"ids":[],"empty":true})).await.is_err());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_prune_that_stops_partway_reports_what_it_deleted_and_restores_the_failed_chat() {
    use fs2::FileExt as _;
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let mut closed = Vec::new();
    for title in ["First", "Second", "Third", "Archived"] {
        let id = call("session.create", json!({"title":title})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        call("session.close", json!({"session_id":id})).await.unwrap();
        closed.push(id);
    }
    let [first, second, third, archived] = closed.try_into().unwrap();
    call("catalog.session.set", json!({"session_id":archived,"archived":true})).await.unwrap();
    // The library never deletes its active session, so a later chat holds that marker.
    call("session.create", json!({"title":"Active"})).await.unwrap();
    let hold = |id: &str| {
        let lock = std::fs::File::open(shared.library.session_dir(id).unwrap().join("session.lock")).unwrap();
        lock.try_lock_exclusive().unwrap();
        lock
    };
    let is_archived = |id: &str| shared.library.session(id).unwrap().archived;

    // The second deletion fails after its chat was archived for it.
    let held = hold(&second);
    let stopped = call("session.prune", json!({"ids":[first, second, third]})).await.unwrap_err().value();
    assert_eq!(stopped["code"], -32603, "{stopped}");
    assert_eq!(stopped["data"]["reason"], "internal_error");
    assert_eq!(stopped["data"]["prune"], json!({
        "deleted":1,"deleted_ids":[first],"skipped_ids":[],"failed_id":second,"left_archived":false,"not_attempted":1,
    }));
    let message = stopped["message"].as_str().unwrap();
    assert!(message.starts_with(&format!("Session prune stopped at {second}: ")), "{message}");
    assert!(shared.library.session(&first).is_err(), "the first deletion stays committed");
    assert!(!is_archived(&second), "the failed chat is not left archived");
    assert!(!is_archived(&third), "the chat after the failure is untouched");
    drop(held);

    // A chat that was already archived keeps its flag when its deletion fails.
    let held = hold(&archived);
    let stopped = call("session.prune", json!({"ids":[archived]})).await.unwrap_err().value();
    assert_eq!(stopped["data"]["prune"], json!({
        "deleted":0,"deleted_ids":[],"skipped_ids":[],"failed_id":archived,"left_archived":false,"not_attempted":0,
    }));
    assert!(is_archived(&archived));
    drop(held);

    // The retry rechecks every chat and finishes the rest.
    let retried = call("session.prune", json!({"ids":[first, second, third, archived]})).await.unwrap();
    assert_eq!(retried, json!({"deleted":3,"skipped_ids":[first]}));
    for id in [&second, &third, &archived] {
        assert!(shared.library.session(id).is_err());
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_prune_whose_memory_fence_fails_reports_the_chat_it_left_archived() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config.clone())).await.unwrap();
    let local = peer(true);
    let mut closed = Vec::new();
    for title in ["First", "Second", "Third"] {
        let id = gateway.shared.dispatch("session.create", &json!({"title":title}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        gateway.shared.dispatch("session.close", &json!({"session_id":id}), &local).await.unwrap();
        closed.push(id);
    }
    let [first, second, third] = closed.try_into().unwrap();
    gateway.shared.dispatch("session.create", &json!({"title":"Active"}), &local).await.unwrap();
    // A cut-off fence record: the memory step fails after the archive flag commits.
    let fences = dir.path().join("python-memory").join("terminal");
    std::fs::create_dir_all(&fences).unwrap();
    let fence = fences.join(format!("{second}.json"));
    std::fs::write(&fence, "{").unwrap();

    let stopped = gateway.shared.dispatch("session.prune", &json!({"ids":[first, second, third]}), &local).await.unwrap_err().value();
    assert_eq!(stopped["data"]["prune"], json!({
        "deleted":1,"deleted_ids":[first],"skipped_ids":[],"failed_id":second,"left_archived":true,"not_attempted":1,
    }), "{stopped}");
    let library = &gateway.shared.library;
    assert!(library.session(&first).is_err(), "the first deletion stays committed");
    assert!(library.session(&second).unwrap().archived, "the report matches the stored flag");
    assert!(!library.session(&third).unwrap().archived, "the chat after the failure is untouched");
    // Restoring by hand meets the same fence, so the chat stays archived until it is repaired.
    assert!(gateway.shared.dispatch("catalog.session.set", &json!({"session_id":second,"archived":false}), &local).await.is_err());
    assert!(library.session(&second).unwrap().archived);
    gateway.shutdown().await.unwrap();

    // With the record repaired, a reopened profile finishes the same request.
    std::fs::remove_file(&fence).unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    assert!(gateway.shared.library.session(&second).unwrap().archived);
    let retried = gateway.shared.dispatch("session.prune", &json!({"ids":[first, second, third]}), &local).await.unwrap();
    assert_eq!(retried, json!({"deleted":2,"skipped_ids":[first]}));
    for id in [&second, &third] {
        assert!(gateway.shared.library.session(id).is_err());
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_prune_spares_a_chat_selected_or_pinned_after_it_was_listed() {
    use super::dispatch::PruneMode;
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let mut closed = Vec::new();
    for title in ["Named", "Selected", "Draft", "Pinned", "Reopened"] {
        let id = call("session.create", json!({"title":title})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        call("session.close", json!({"session_id":id})).await.unwrap();
        closed.push(id);
    }
    let [named, selected, draft, pinned, reopened] = closed.try_into().unwrap();
    call("session.create", json!({"title":"Active"})).await.unwrap();

    // The lists below were taken before the user's change, as a prune's are
    // while an earlier deletion is still running.
    shared.library.select_session(&selected).unwrap();
    let pruned = shared.prune_each(&[named.clone(), selected.clone()], PruneMode::Named, &local).await.unwrap();
    assert_eq!((pruned.deleted, pruned.spared), (vec![named.clone()], vec![selected.clone()]));
    let kept = shared.library.session(&selected).unwrap();
    assert!(!kept.archived, "a chat prune did not delete keeps its flag");
    assert_eq!(shared.library.active_session().unwrap().map(|summary| summary.id), Some(selected.clone()), "and its active marker");

    call("catalog.session.set", json!({"session_id":pinned,"pinned":true})).await.unwrap();
    let live = shared.session(&reopened).await.unwrap();
    let pruned = shared.prune_each(&[draft.clone(), pinned.clone(), reopened.clone()], PruneMode::Empty, &local).await.unwrap();
    assert_eq!((pruned.deleted, pruned.spared), (vec![draft.clone()], vec![pinned.clone(), reopened.clone()]));
    let kept = shared.library.session(&pinned).unwrap();
    assert!(kept.pinned && !kept.archived);
    assert!(!shared.library.session(&reopened).unwrap().archived);
    drop(live);

    // The whole request reports the spared chats the same way.
    let swept = call("session.prune", json!({"ids":[named, selected, pinned]})).await.unwrap();
    assert_eq!(swept, json!({"deleted":1,"skipped_ids":[named, selected]}));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_prune_stops_when_the_catalog_cannot_be_read() {
    use super::dispatch::PruneMode;
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let mut closed = Vec::new();
    for title in ["First", "Second", "Third"] {
        let id = call("session.create", json!({"title":title})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        call("session.close", json!({"session_id":id})).await.unwrap();
        closed.push(id);
    }
    call("session.create", json!({"title":"Active"})).await.unwrap();
    let pruned = shared.prune_each(&closed[..1], PruneMode::Named, &local).await.unwrap();
    assert_eq!(pruned.deleted, closed[..1]);

    // The catalog lock cannot be opened: whether a chat is still eligible is unknown.
    // Opening the lock creates it, so a reader this test does not wait for can put the file back.
    let catalog_lock = dir.path().join("library.lock");
    while std::fs::create_dir(&catalog_lock).is_err() {
        std::fs::remove_file(&catalog_lock).unwrap();
    }
    let stopped = shared.prune_each(&closed[1..], PruneMode::Named, &local).await.map(|_| ()).unwrap_err().value();
    assert_eq!(stopped["data"]["prune"], json!({
        "deleted":0,"deleted_ids":[],"skipped_ids":[],"failed_id":closed[1],"left_archived":false,"not_attempted":1,
    }), "{stopped}");
    assert!(call("session.prune", json!({"ids":closed})).await.is_err(), "an unreadable catalog is not an empty one");
    std::fs::remove_dir(&catalog_lock).unwrap();

    for id in &closed[1..] {
        assert!(!shared.library.session(id).unwrap().archived, "nothing was archived for a deletion that never ran");
    }
    let retried = call("session.prune", json!({"ids":closed})).await.unwrap();
    assert_eq!(retried, json!({"deleted":2,"skipped_ids":[closed[0]]}));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_prune_never_counts_a_chat_whose_folder_went_missing_as_deleted() {
    use super::dispatch::PruneMode;
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let mut closed = Vec::new();
    for title in ["Vanishing", "Missing"] {
        let id = call("session.create", json!({"title":title})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        call("session.close", json!({"session_id":id})).await.unwrap();
        closed.push(id);
    }
    let [vanishing, missing] = closed.try_into().unwrap();
    call("session.create", json!({"title":"Active"})).await.unwrap();
    let aside = dir.path().join("aside");

    // The folder goes away between the archive write's check and the deletion.
    let folder = shared.library.session_dir(&vanishing).unwrap();
    let (from, to) = (folder.clone(), aside.clone());
    let moved = std::sync::atomic::AtomicBool::new(false);
    let eligible: Arc<mercury_library::DeletionGuard> = Arc::new(move |_| {
        if !moved.swap(true, std::sync::atomic::Ordering::SeqCst) {
            std::fs::rename(&from, &to).unwrap();
        }
        true
    });
    let failure = shared.delete_if(&vanishing, eligible, &local).await.err().expect("an unreadable chat is not a deleted one");
    assert!(!failure.committed, "{}", failure.error.message);
    assert!(failure.left_archived, "the flag this call set could not be put back");
    std::fs::rename(&aside, &folder).unwrap();
    assert!(shared.library.session(&vanishing).unwrap().archived, "the row is still stored, as the report said");

    // A chat whose folder was already gone stops the prune before anything is written.
    let folder = shared.library.session_dir(&missing).unwrap();
    std::fs::rename(&folder, &aside).unwrap();
    let stopped = shared.prune_each(&[missing.clone(), vanishing.clone()], PruneMode::Named, &local).await.map(|_| ()).unwrap_err().value();
    assert_eq!(stopped["data"]["prune"], json!({
        "deleted":0,"deleted_ids":[],"skipped_ids":[],"failed_id":missing,"left_archived":false,"not_attempted":1,
    }), "{stopped}");
    std::fs::rename(&aside, &folder).unwrap();
    assert!(!shared.library.session(&missing).unwrap().archived);

    let retried = call("session.prune", json!({"ids":[vanishing, missing]})).await.unwrap();
    assert_eq!(retried, json!({"deleted":2,"skipped_ids":[]}));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_prune_empty_and_never_active_sweeps() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let draft = call("session.create", json!({"title":"Draft"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.close", json!({"session_id":draft})).await.unwrap();
    // Creating the next chat moves the catalog's active marker off the draft
    // (the library never deletes its active session).
    call("session.create", json!({"title":"Next"})).await.unwrap();
    let swept = call("session.prune", json!({"empty":true})).await.unwrap();
    assert_eq!(swept["deleted"], 1, "{swept}");
    assert!(shared.library.session(&draft).is_err());
    let idle = call("session.create", json!({"title":"Idle"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.close", json!({"session_id":idle})).await.unwrap();
    let keeper = call("session.create", json!({"title":"Keeper"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.close", json!({"session_id":keeper})).await.unwrap();
    // Keep detached writers for both the candidate and the active chat.
    let held = shared.session(&idle).await.unwrap();
    let busy = call("session.prune", json!({"ids":[idle],"dry_run":true})).await.unwrap();
    assert_eq!(busy["skipped_ids"], json!([idle]));
    drop(held);
    drop(shared.session(&keeper).await.unwrap());
    assert!(call("session.prune", json!({"ids":false})).await.is_err());
    assert!(shared.sessions.lock().await.contains_key(&keeper));
    let dry = call("session.prune", json!({"never_active_days":0,"dry_run":true})).await.unwrap();
    assert_eq!(dry["routing_deleted"], 1, "{dry}");
    assert!(shared.sessions.lock().await.contains_key(&idle));
    let swept = call("session.prune", json!({"never_active_days":0})).await.unwrap();
    assert!(shared.sessions.lock().await.contains_key(&keeper));
    assert_eq!(swept["deleted"], 1, "{swept}");
    assert_eq!(swept["routing_deleted"], 1, "{swept}");
    assert!(swept["skipped"].is_number());
    assert!(shared.library.session(&idle).is_err());
    gateway.shutdown().await.unwrap();
}
