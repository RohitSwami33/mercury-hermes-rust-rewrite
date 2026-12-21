use super::*;

#[tokio::test]
async fn stored_session_verbs_hide_and_save() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let listed = |rows: &Value| rows["sessions"].as_array().unwrap().iter().map(|row| row["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>();

    // set_hidden: live tier, stored tier, list filtering, and validation.
    let live_sid = call("session.create", json!({"title":"Hidden live"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id":live_sid})).await.unwrap();
    let stored_sid = gateway.shared.library.create_session(None, Some("Hidden stored")).unwrap().id;
    let kept_sid = call("session.create", json!({"title":"Kept visible"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let probe = call("session.set_hidden", json!({"session_id":live_sid})).await.unwrap_err();
    assert!(probe.message.contains("hidden required"));
    assert_eq!(call("session.set_hidden", json!({"session_id":"missing-session","hidden":true})).await.unwrap_err().code, 4004);
    let hidden = call("session.set_hidden", json!({"session_id":live_sid,"hidden":true})).await.unwrap();
    assert_eq!(hidden, json!({"hidden":true,"session_key":live_sid}));
    assert_eq!(call("session.set_hidden", json!({"session_id":stored_sid,"hidden":true})).await.unwrap()["session_key"], stored_sid);
    let visible = listed(&call("session.list", json!({"scope":"stored"})).await.unwrap());
    assert_eq!(visible, [kept_sid.clone()]);
    let everyone = listed(&call("session.list", json!({"scope":"stored","include_hidden":true})).await.unwrap());
    assert!(everyone.contains(&live_sid) && everyone.contains(&stored_sid) && everyone.contains(&kept_sid));
    // The live session's own info advertises the flag, and unhiding restores the list.
    assert_eq!(call("session.info", json!({"session_id":live_sid})).await.unwrap()["stored_session_id"], live_sid);
    assert!(gateway.shared.library.session(&live_sid).unwrap().hidden);
    call("session.set_hidden", json!({"session_id":live_sid,"hidden":false})).await.unwrap();
    assert!(listed(&call("session.list", json!({"scope":"stored"})).await.unwrap()).contains(&live_sid));
    call("session.set_hidden", json!({"session_id":live_sid,"hidden":true})).await.unwrap();

    // Both addresses at once, naming different chats: refused, nothing flips.
    let smuggled_hide = call("session.set_hidden", json!({"session_id":live_sid,"session_key":kept_sid,"hidden":true})).await.unwrap_err();
    assert!(smuggled_hide.message.contains("disagree"));
    assert!(!gateway.shared.library.session(&kept_sid).unwrap().hidden);

    // session.save: the export document lands under sessions/saved.
    let missing = call("session.save", json!({"session_id":"missing-session"})).await.unwrap_err();
    assert_eq!(missing.code, 4004);
    let saved = call("session.save", json!({"session_id":kept_sid})).await.unwrap();
    let file = saved["file"].as_str().unwrap().to_owned();
    assert!(file.ends_with(".json"));
    assert!(std::path::Path::new(&file).starts_with(gateway.shared.library.root().join("sessions").join("saved")));
    let document: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(document["id"], kept_sid);
    assert!(document["messages"].is_array());
    assert_eq!(document["title"], "Kept visible");
    // A second save in the same second keeps a distinct file.
    let again = call("session.save", json!({"session_id":kept_sid})).await.unwrap();
    assert_ne!(again["file"], saved["file"]);

    gateway.shutdown().await.unwrap();
}

#[test]
fn simultaneous_exports_in_the_same_second_preserve_both_documents() {
    use crate::methods::stored_sessions::publish_export;
    use std::sync::Barrier;

    let dir = tempfile::tempdir().unwrap();
    let stamp = "20261214_120000";
    let docs = ["First chat", "Second chat"].map(|id| {
        json!({"id":id,"title":id,"messages":[{"role":"user","content":id}]})
    });
    let barrier = Barrier::new(2);
    let paths = std::thread::scope(|scope| {
        let barrier = &barrier;
        let root = dir.path();
        let writers = docs.each_ref().map(|document| {
            scope.spawn(move || {
                barrier.wait();
                publish_export(root, stamp, document).unwrap()
            })
        });
        writers.map(|writer| writer.join().unwrap())
    });
    assert_ne!(paths[0], paths[1]);
    for (path, document) in paths.iter().zip(&docs) {
        let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(&saved, document);
    }
}

#[tokio::test]
async fn stored_branch_follows_the_stored_parent() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let root = dir.path().join("data");
    let library = Library::open(&root).unwrap();
    let parent = library.create_session(None, Some("Stored parent")).unwrap();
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

    // Validation and the unknown-parent verdict.
    assert_eq!(call("session.branch_stored", json!({})).await.unwrap_err().code, -32602);
    assert_eq!(call("session.branch_stored", json!({"parent_session_id":"missing-session"})).await.unwrap_err().code, 4004);

    // A stored-only parent branches whole, without the transcript crossing the wire.
    let branched = call("session.branch_stored", json!({"parent_session_id":parent.id})).await.unwrap();
    let child = branched["stored_session_id"].as_str().unwrap().to_owned();
    assert_ne!(child, parent.id);
    assert_eq!(branched["parent"], parent.id);
    assert_eq!(branched["messages"], json!([]));
    assert_eq!(branched["messages_omitted"], true);
    assert!(branched["message_count"].as_u64().unwrap() >= 2);

    // An explicit cwd re-homes the child after the copy.
    let folder = dir.path().join("branch-home");
    std::fs::create_dir(&folder).unwrap();
    let request = json!({"parent_session_id":parent.id,"cwd":folder,"idempotency_key":"move-once"});
    let moved = call("session.branch_stored", request.clone()).await.unwrap();
    let moved_child = moved["stored_session_id"].as_str().unwrap().to_owned();
    assert_eq!(shared.library.workspace_for_session(&moved_child).unwrap(), Some(std::fs::canonicalize(&folder).unwrap()));
    assert_eq!(moved["info"]["cwd"], json!(std::fs::canonicalize(&folder).unwrap().to_string_lossy()));

    // A transient settings write failure on a keyed retry must not delete an existing child.
    let settings = shared.library.session_dir(&moved_child).unwrap().join("gateway.json");
    let backup = settings.with_extension("previous");
    std::fs::rename(&settings, &backup).unwrap();
    std::fs::create_dir(&settings).unwrap();
    let failed = call("session.branch_stored", request).await;
    assert!(failed.is_err());
    assert!(shared.library.session(&moved_child).is_ok(), "the original child survives");
    std::fs::remove_dir(&settings).unwrap();
    std::fs::rename(backup, settings).unwrap();

    // A bad cwd is refused before the copy: no orphan child is left behind.
    let catalogued = |library: &Library| library.list_sessions(&mercury_library::SessionQuery { archive: mercury_library::ArchiveFilter::All, include_hidden: true, ..Default::default() }).unwrap().len();
    let other = dir.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let first = shared.library.add_project(&folder).unwrap();
    let second = shared.library.add_project(&other).unwrap();
    shared.library.add_folder(&first.id, &other, None, false).unwrap();
    let pinned = call("session.branch_stored", json!({
        "parent_session_id":parent.id, "cwd":other, "expected_project_id":second.id
    })).await.unwrap();
    let selected = shared.library.session(pinned["stored_session_id"].as_str().unwrap()).unwrap();
    assert_eq!(selected.project_id.as_ref(), Some(&second.id));

    let before = catalogued(&shared.library);
    let stale = call("session.branch_stored", json!({
        "parent_session_id":parent.id, "cwd":folder, "expected_project_id":second.id
    })).await;
    assert!(stale.is_err());
    assert_eq!(catalogued(&shared.library), before);
    let refused = call("session.branch_stored", json!({"parent_session_id":parent.id,"cwd":dir.path().join("missing-folder")})).await.unwrap_err();
    assert!(refused.message.contains("does not exist"));
    assert_eq!(catalogued(&shared.library), before, "a refused cwd move copies nothing");

    call("session.resume", json!({"session_id":parent.id})).await.unwrap();
    assert_eq!(call("session.info", json!({"session_id":parent.id})).await.unwrap()["hidden"], false);

    // A branch of a hidden parent stays hidden instead of resurfacing it.
    call("session.set_hidden", json!({"session_id":parent.id,"hidden":true})).await.unwrap();
    let hidden_branch = call("session.branch_stored", json!({"parent_session_id":parent.id})).await.unwrap();
    let hidden_child = hidden_branch["stored_session_id"].as_str().unwrap().to_owned();
    assert!(shared.library.session(&hidden_child).unwrap().hidden, "the child inherits the parent's hidden flag");
    call("session.set_hidden", json!({"session_id":parent.id,"hidden":false})).await.unwrap();

    // The private stored-session writes refuse a canonical non-local peer,
    // including branching (with or without a cwd move) around the move gate.
    let remote = peer(false);
    let branches_before = shared.library.branches(&parent.id).unwrap().len();
    for (method, params) in [
        ("session.set_hidden", json!({"session_id":parent.id,"hidden":true})),
        ("session.branch_stored", json!({"parent_session_id":parent.id})),
        ("session.branch_stored", json!({"parent_session_id":parent.id,"cwd":folder})),
        ("session.save", json!({"session_id":parent.id})),
    ] {
        let refused = shared.dispatch(method, &params, &remote).await.unwrap_err();
        assert_eq!(refused.code, 4403, "{method}");
    }
    assert_eq!(shared.library.branches(&parent.id).unwrap().len(), branches_before, "a refused remote branch copies nothing");
    // Nothing landed: the chat is still visible and unmoved in the catalog.
    assert!(!shared.library.session(&parent.id).unwrap().hidden);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn branch_stored_cleans_up_the_child_when_the_cwd_move_fails() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let root = dir.path().join("data");
    let library = Library::open(&root).unwrap();
    let parent = library.create_session(None, Some("Slow parent")).unwrap();
    // One very large turn: copying it takes long enough that the test can
    // delete the destination folder after the branch validates the cwd
    // but before the internal move canonicalizes it again.
    let mut history = mercury_engine::History::default();
    history.turns.push(mercury_engine::Turn {
        message_times: vec![],
        context: String::new(),
        attachments: vec![],
        prompt: "x".repeat(48 * 1024 * 1024),
        model: "fixture".to_owned(),
        entries: vec![mercury_engine::Entry::Assistant { text: "answer".to_owned(), calls: vec![], continuation: None }],
        status: mercury_engine::Status::Complete,
    });
    mercury_engine::restore_conversation(&parent.directory, serde_json::to_value(&history).unwrap()).unwrap();
    drop(library);

    let gateway = Gateway::start(GatewayConfig::new(&root, config)).await.unwrap();
    let shared = gateway.shared.clone();
    let folder = dir.path().join("branch-home");
    std::fs::create_dir(&folder).unwrap();
    let sessions_dir = shared.library.root().join("sessions");
    let task = tokio::spawn({
        let shared = shared.clone();
        let local = peer(true);
        let parent_id = parent.id.clone();
        let folder = folder.clone();
        async move {
            shared
                .dispatch("session.branch_stored", &json!({"parent_session_id": parent_id, "cwd": folder}), &local)
                .await
        }
    });
    // The child directory appears before the transcript copy finishes;
    // deleting the destination then guarantees the move (which runs after
    // the copy) fails on a folder that no longer exists.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let child_seen = std::fs::read_dir(&sessions_dir)
            .map(|entries| entries.filter_map(Result::ok).any(|entry| entry.file_name() != parent.id.as_str()))
            .unwrap_or(false);
        if child_seen || task.is_finished() {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the branch child never appeared");
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    std::fs::remove_dir_all(&folder).unwrap();
    let refused = task.await.unwrap().unwrap_err();
    // The loop above only deletes the folder after the branch child
    // exists, so the pre-copy cwd validation has already passed; the
    // failure therefore comes from the move stage either way. Which of
    // the move's two existence checks reports first is a timing race, so
    // accept both messages — the no-orphan assertions below are what
    // prove the cleanup ran.
    assert!(
        refused.message.contains("existing folder")
            || refused.message.contains("working directory does not exist"),
        "the failure must come from the move, not cwd validation: {refused:?}"
    );
    assert_eq!(shared.library.branches(&parent.id).unwrap().len(), 0, "the failed move leaves no orphan child");
    let catalogued = shared
        .library
        .list_sessions(&mercury_library::SessionQuery { archive: mercury_library::ArchiveFilter::All, include_hidden: true, ..Default::default() })
        .unwrap();
    assert_eq!(catalogued.len(), 1, "only the parent remains");
    // The branch opened the parent live on this peer; close it so the
    // gateway shutdown does not wait on the large-history session.
    let local = peer(true);
    let parent_id = parent.id.clone();
    shared
        .dispatch("session.resume", &json!({"session_id": parent_id}), &local)
        .await
        .unwrap();
    shared
        .dispatch("session.close", &json!({"session_id": parent.id}), &local)
        .await
        .unwrap();
    drop(shared);
    gateway.shutdown().await.unwrap();
}
