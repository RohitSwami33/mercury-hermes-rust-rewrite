use super::*;

#[tokio::test]
async fn stored_session_verbs_hide_move_and_save() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let listed = |rows: &Value| rows["sessions"].as_array().unwrap().iter().map(|row| row["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>();

    // set_hidden: live tier, stored tier, list filtering, and validation.
    let live_sid = call("session.create", json!({"title":"Hidden live"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id":live_sid})).await.unwrap();
    let stored_sid = call("session.create", json!({"title":"Hidden stored"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let kept_sid = call("session.create", json!({"title":"Kept visible"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let probe = call("session.set_hidden", json!({"session_id":live_sid})).await.unwrap_err();
    assert!(probe.message.contains("hidden required"), "{probe:?}");
    assert_eq!(call("session.set_hidden", json!({"session_id":"missing-session","hidden":true})).await.unwrap_err().code, 4004);
    let hidden = call("session.set_hidden", json!({"session_id":live_sid,"hidden":true})).await.unwrap();
    assert_eq!(hidden, json!({"hidden":true,"session_key":live_sid}));
    assert_eq!(call("session.set_hidden", json!({"session_id":stored_sid,"hidden":true})).await.unwrap()["session_key"], stored_sid);
    let visible = listed(&call("session.list", json!({"scope":"stored"})).await.unwrap());
    assert_eq!(visible, [kept_sid.clone()]);
    let everyone = listed(&call("session.list", json!({"scope":"stored","include_hidden":true})).await.unwrap());
    assert!(everyone.contains(&live_sid) && everyone.contains(&stored_sid) && everyone.contains(&kept_sid), "{everyone:?}");
    // The live session's own info advertises the flag, and unhiding restores the list.
    assert_eq!(call("session.info", json!({"session_id":live_sid})).await.unwrap()["stored_session_id"], live_sid);
    assert!(gateway.shared.library.session(&live_sid).unwrap().hidden);
    call("session.set_hidden", json!({"session_id":live_sid,"hidden":false})).await.unwrap();
    assert!(listed(&call("session.list", json!({"scope":"stored"})).await.unwrap()).contains(&live_sid));
    call("session.set_hidden", json!({"session_id":live_sid,"hidden":true})).await.unwrap();

    // workspace.move: stored re-home, live follow, and validation.
    let folder = dir.path().join("moved-workspace");
    std::fs::create_dir(&folder).unwrap();
    let canonical = std::fs::canonicalize(&folder).unwrap();
    assert!(call("session.workspace.move", json!({"cwd":folder})).await.unwrap_err().message.contains("session_key required"));
    assert!(call("session.workspace.move", json!({"session_key":kept_sid})).await.unwrap_err().message.contains("cwd"), "cwd is required");
    assert!(call("session.workspace.move", json!({"session_key":kept_sid,"cwd":dir.path().join("missing")})).await.unwrap_err().message.contains("does not exist"));
    assert_eq!(call("session.workspace.move", json!({"session_key":"missing-session","cwd":folder})).await.unwrap_err().code, 4004);
    // Both addresses at once, naming different chats: refused, nothing moves or flips.
    let smuggled = call("session.workspace.move", json!({"session_id":kept_sid,"session_key":live_sid,"cwd":folder})).await.unwrap_err();
    assert!(smuggled.message.contains("disagree"), "{smuggled:?}");
    assert_eq!(gateway.shared.library.workspace_for_session(&kept_sid).unwrap(), None);
    assert_eq!(gateway.shared.library.workspace_for_session(&live_sid).unwrap(), None);
    let smuggled_hide = call("session.set_hidden", json!({"session_id":live_sid,"session_key":kept_sid,"hidden":true})).await.unwrap_err();
    assert!(smuggled_hide.message.contains("disagree"), "{smuggled_hide:?}");
    assert!(!gateway.shared.library.session(&kept_sid).unwrap().hidden);
    let moved = call("session.workspace.move", json!({"session_key":kept_sid,"cwd":folder})).await.unwrap();
    assert_eq!(moved["cwd"], json!(canonical));
    assert_eq!(moved["branch"], Value::Null, "a plain folder has no git branch: {moved:?}");
    assert_eq!(gateway.shared.library.workspace_for_session(&kept_sid).unwrap(), Some(canonical.clone()));
    // A live session follows the move in its own info view.
    let live_moved = call("session.workspace.move", json!({"session_key":live_sid,"cwd":folder})).await.unwrap();
    assert_eq!(live_moved["cwd"], json!(canonical));
    let info = call("session.info", json!({"session_id":live_sid})).await.unwrap();
    assert_eq!(info["cwd"], json!(canonical.to_string_lossy()));
    assert_eq!(info["project_id"], json!(gateway.shared.library.session(&live_sid).unwrap().project_id));

    // session.save: the export document lands under sessions/saved.
    let missing = call("session.save", json!({"session_id":"missing-session"})).await.unwrap_err();
    assert_eq!(missing.code, 4004, "{missing:?}");
    let saved = call("session.save", json!({"session_id":kept_sid})).await.unwrap();
    let file = saved["file"].as_str().unwrap().to_owned();
    assert!(file.ends_with(".json"), "{file}");
    assert!(std::path::Path::new(&file).starts_with(gateway.shared.library.root().join("sessions").join("saved")), "{file}");
    let document: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(document["id"], kept_sid);
    assert!(document["messages"].is_array(), "{document}");
    assert_eq!(document["title"], "Kept visible");
    // A second save in the same second keeps a distinct file.
    let again = call("session.save", json!({"session_id":kept_sid})).await.unwrap();
    assert_ne!(again["file"], saved["file"]);

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn stored_branch_and_undo_follow_the_stored_parent() {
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
    assert!(call("session.undo", json!({"session_id":parent.id,"intent":"sideways"})).await.unwrap_err().message.contains("intent"));

    // A stored-only parent branches whole, without the transcript crossing the wire.
    let branched = call("session.branch_stored", json!({"parent_session_id":parent.id})).await.unwrap();
    let child = branched["stored_session_id"].as_str().unwrap().to_owned();
    assert_ne!(child, parent.id);
    assert_eq!(branched["parent"], parent.id);
    assert_eq!(branched["messages"], json!([]));
    assert_eq!(branched["messages_omitted"], true);
    assert!(branched["message_count"].as_u64().unwrap() >= 2, "{branched}");

    // An explicit cwd re-homes the child after the copy.
    let folder = dir.path().join("branch-home");
    std::fs::create_dir(&folder).unwrap();
    let moved = call("session.branch_stored", json!({"parent_session_id":parent.id,"cwd":folder})).await.unwrap();
    let moved_child = moved["stored_session_id"].as_str().unwrap().to_owned();
    assert_eq!(shared.library.workspace_for_session(&moved_child).unwrap(), Some(std::fs::canonicalize(&folder).unwrap()));
    assert_eq!(moved["info"]["cwd"], json!(std::fs::canonicalize(&folder).unwrap().to_string_lossy()));

    // A bad cwd is refused before the copy: no orphan child is left behind.
    let catalogued = |library: &Library| library.list_sessions(&mercury_library::SessionQuery { archive: mercury_library::ArchiveFilter::All, include_hidden: true, ..Default::default() }).unwrap().len();
    let before = catalogued(&shared.library);
    let refused = call("session.branch_stored", json!({"parent_session_id":parent.id,"cwd":dir.path().join("missing-folder")})).await.unwrap_err();
    assert!(refused.message.contains("does not exist"), "{refused:?}");
    assert_eq!(catalogued(&shared.library), before, "a refused cwd move copies nothing");

    // Undo needs this socket attached; a fresh peer is refused before any rewind.
    let stranger = peer(true);
    let unattached = shared.dispatch("session.undo", &json!({"session_id":parent.id}), &stranger).await.unwrap_err();
    assert_eq!(unattached.code, 4001, "{unattached:?}");
    assert!(unattached.message.contains("not_attached") || unattached.message.contains("Resume"), "{unattached:?}");

    // Attached undo drops the last turn and reports the transcript rows removed.
    call("session.resume", json!({"session_id":parent.id})).await.unwrap();
    assert_eq!(call("session.info", json!({"session_id":parent.id})).await.unwrap()["hidden"], false);
    let undone = call("session.undo", json!({"session_id":parent.id})).await.unwrap();
    assert!(undone["removed"].as_u64().unwrap() >= 1, "{undone}");
    assert_eq!(undone["undo_hint"], Value::Null);
    let parent_dir = shared.library.session_dir(&parent.id).unwrap();
    assert_eq!(mercury_engine::conversation_turns(&parent_dir).unwrap(), 1);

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
        ("session.workspace.move", json!({"session_key":parent.id,"cwd":folder})),
        ("session.branch_stored", json!({"parent_session_id":parent.id})),
        ("session.branch_stored", json!({"parent_session_id":parent.id,"cwd":folder})),
        ("session.save", json!({"session_id":parent.id})),
    ] {
        let refused = shared.dispatch(method, &params, &remote).await.unwrap_err();
        assert_eq!(refused.code, 4403, "{method}: {refused:?}");
    }
    assert_eq!(shared.library.branches(&parent.id).unwrap().len(), branches_before, "a refused remote branch copies nothing");
    // Nothing landed: the chat is still visible and unmoved in the catalog.
    assert!(!shared.library.session(&parent.id).unwrap().hidden);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn message_react_sets_toggles_and_persists_on_stored_and_live_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let root = dir.path().join("data");
    let library = Library::open(&root).unwrap();
    let parent = library.create_session(None, Some("Reacted parent")).unwrap();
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
    let sid = parent.id.as_str();
    // Rows: 1 user, 2 assistant, 3 user, 4 assistant.

    // Validation: selector, shapes, and the unknown-session verdict.
    assert_eq!(call("message.react", json!({"emoji":"👍"})).await.unwrap_err().code, -32602);
    assert_eq!(call("message.react", json!({"session_id":"missing-session","row_id":1,"emoji":"👍"})).await.unwrap_err().code, 4004);
    assert!(call("message.react", json!({"session_id":sid,"emoji":"👍"})).await.unwrap_err().message.contains("row_id or newest_role"));
    assert!(call("message.react", json!({"session_id":sid,"row_id":0,"emoji":"👍"})).await.unwrap_err().message.contains("positive integer"));
    assert!(call("message.react", json!({"session_id":sid,"row_id":99,"emoji":"👍"})).await.unwrap_err().message.contains("out of range"));
    assert!(call("message.react", json!({"session_id":sid,"row_id":1,"emoji":"  "})).await.unwrap_err().message.contains("emoji"));
    assert!(call("message.react", json!({"session_id":sid,"row_id":1,"emoji":"\u{1b}👍"})).await.unwrap_err().message.contains("control"));
    assert!(call("message.react", json!({"session_id":sid,"row_id":1,"emoji":"👍","author":"bot"})).await.unwrap_err().message.contains("author"));
    assert!(call("message.react", json!({"session_id":sid,"newest_role":"system","emoji":"👍"})).await.unwrap_err().message.contains("newest_role"));
    assert!(call("message.react", json!({"session_id":sid,"row_id":1,"emoji":"👍","surprise":true})).await.unwrap_err().message.contains("accepts only"));

    // Stored tier: newest_role names the newest assistant row; the reaction
    // persists in the chat store, not only in this reply.
    let reacted = call("message.react", json!({"session_id":sid,"newest_role":"assistant","emoji":"👍"})).await.unwrap();
    assert_eq!(reacted["row_id"], 4);
    assert_eq!(reacted["reactions"][0]["emoji"], "👍");
    assert_eq!(reacted["reactions"][0]["author"], "user");
    assert!(reacted["reactions"][0]["at"].is_number(), "{reacted:?}");
    let saved = mercury_engine::read_history(&parent.directory).unwrap();
    assert_eq!(saved.reactions(4).len(), 1);
    assert_eq!(saved.reactions(4)[0].emoji, "👍");

    // The same emoji again retracts; a different emoji replaces per author.
    let cleared = call("message.react", json!({"session_id":sid,"row_id":4,"emoji":"👍"})).await.unwrap();
    assert_eq!(cleared["reactions"], json!([]));
    call("message.react", json!({"session_id":sid,"row_id":1,"emoji":"👀"})).await.unwrap();
    let both = call("message.react", json!({"session_id":sid,"row_id":1,"emoji":"✅","author":"agent"})).await.unwrap();
    assert_eq!(both["reactions"].as_array().unwrap().len(), 2);
    // Emoji null clears only the named author.
    let user_only = call("message.react", json!({"session_id":sid,"row_id":1,"emoji":null,"author":"agent"})).await.unwrap();
    assert_eq!(user_only["reactions"].as_array().unwrap().len(), 1);
    assert_eq!(user_only["reactions"][0]["author"], "user");

    // Live tier: after resume the reaction lands in the open history, is
    // saved through the writer, and rides its transcript row.
    call("session.resume", json!({"session_id":sid})).await.unwrap();
    let live = call("message.react", json!({"session_id":sid,"row_id":2,"emoji":"🎉"})).await.unwrap();
    assert_eq!(live["row_id"], 2);
    let saved = mercury_engine::read_history(&parent.directory).unwrap();
    assert_eq!(saved.reactions(2).len(), 1);
    assert_eq!(saved.reactions(2)[0].emoji, "🎉");
    assert_eq!(saved.reactions(1).len(), 1, "the stored-tier reaction survives the live open");
    let page = call("session.transcript", json!({"session_id":sid})).await.unwrap();
    assert_eq!(page["messages"][1]["reactions"][0]["emoji"], "🎉");
    assert_eq!(page["messages"][0]["reactions"][0]["emoji"], "👀");
    assert!(page["messages"][3].get("reactions").is_none(), "unreacted rows carry no reactions key: {page:?}");

    // A canonical non-local peer is refused like the stored-session writes,
    // and places nothing.
    let remote = peer(false);
    let refused = shared.dispatch("message.react", &json!({"session_id":sid,"row_id":3,"emoji":"👍"}), &remote).await.unwrap_err();
    assert_eq!(refused.code, 4403, "{refused:?}");
    assert!(mercury_engine::read_history(&parent.directory).unwrap().reactions(3).is_empty());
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
    assert_eq!(catalogued.len(), 1, "only the parent remains: {catalogued:?}");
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

#[tokio::test]
async fn live_reaction_survives_the_next_turn() {
    use axum::{Router, routing::post};
    use std::time::{Duration, Instant};

    async fn turn_reply(axum::extract::Json(_body): axum::extract::Json<Value>) -> axum::response::Response {
        let chunk = |delta: Value, finish: Value| {
            format!(
                "data: {}\n\n",
                json!({"id":"chatcmpl-turn","object":"chat.completion.chunk","created":0,"model":"fixture",
                    "choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
            )
        };
        let body = format!(
            "{}{}data: [DONE]\n\n",
            chunk(json!({"role":"assistant","content":"next answer"}), Value::Null),
            chunk(json!({}), json!("stop")),
        );
        let mut response = axum::response::Response::new(axum::body::Body::from(body));
        response
            .headers_mut()
            .insert(axum::http::header::CONTENT_TYPE, "text/event-stream".parse().unwrap());
        response
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/v1/chat/completions", post(turn_reply)))
            .await
            .unwrap();
    });

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("data");
    let library = Library::open(&root).unwrap();
    let parent = library.create_session(None, Some("Turn survivor")).unwrap();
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
    std::fs::write(
        root.join("agent-settings.json"),
        r#"{"approval_mode":"off","mcp_tools":false,"memory_provider":"off"}"#,
    )
    .unwrap();

    let config = Config { base_url: base, model: "fixture".into(), api_key: "fixture".into(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(&root, config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let sid = parent.id.as_str();

    call("session.resume", json!({"session_id":sid})).await.unwrap();
    let reacted = call("message.react", json!({"session_id":sid,"row_id":2,"emoji":"🎉"})).await.unwrap();
    assert_eq!(reacted["reactions"][0]["emoji"], "🎉");

    call("prompt.submit", json!({"session_id":sid,"text":"next question"})).await.unwrap();
    let live = shared.session(sid).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let complete = {
            let view = lock(&live.view);
            view.replay
                .iter()
                .any(|event| event["type"] == "message.complete" && event["payload"]["status"] == "complete")
        };
        if complete {
            break;
        }
        assert!(Instant::now() < deadline, "submitted turn did not complete");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // The reaction is still on its row in the transcript the turn left
    // behind, and its stored row survived the turn's commit.
    let page = call("session.transcript", json!({"session_id":sid})).await.unwrap();
    assert_eq!(page["messages"][1]["reactions"][0]["emoji"], "🎉", "{page:?}");
    let saved = mercury_engine::read_history(&parent.directory).unwrap();
    assert_eq!(saved.turns.len(), 3, "the submitted turn committed");
    assert_eq!(saved.reactions(2).len(), 1);
    assert_eq!(saved.reactions(2)[0].emoji, "🎉");
    gateway.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn two_members_react_in_separate_slots() {
    use reliquary_governance::{
        Assignment, HostAction, MemberId, MembershipSource, Permission, PolicyChange,
        PolicyMutation, RequestId, RoleDefinition, RoleId,
    };
    let home = tempfile::tempdir().unwrap();
    // One stored chat with a single turn (rows 1 user, 2 assistant),
    // seeded before the gateway opens so no live session exists for it.
    let library = Library::open(home.path()).unwrap();
    let parent = library.create_session(None, Some("Member reactions")).unwrap();
    let mut history = mercury_engine::History::default();
    history.turns.push(mercury_engine::Turn {
        message_times: vec![],
        context: String::new(),
        attachments: vec![],
        prompt: "question".to_owned(),
        model: "fixture".to_owned(),
        entries: vec![mercury_engine::Entry::Assistant { text: "answer".to_owned(), calls: vec![], continuation: None }],
        status: mercury_engine::Status::Complete,
    });
    mercury_engine::restore_conversation(&parent.directory, serde_json::to_value(&history).unwrap()).unwrap();
    drop(library);
    std::fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();

    let mut config = GatewayConfig::new(
        home.path(),
        Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: "fixture".into(),
            ..Default::default()
        },
    );
    config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
    let gateway = Gateway::start(config).await.unwrap();
    let shared = &gateway.shared;
    let sid = parent.id.as_str();

    let identity_a = auth::mercury::VerifiedIdentity {
        issuer: "https://accounts.google.com".into(),
        subject: "react-member-a".into(),
    };
    let identity_b = auth::mercury::VerifiedIdentity {
        issuer: "https://accounts.google.com".into(),
        subject: "react-member-b".into(),
    };
    let catalog = shared
        .auth
        .teams
        .initialize(
            &identity_a.issuer,
            reliquary_governance::VerifiedIdentity::from_verified_claims(&identity_a.issuer, "owner-fixture"),
        )
        .unwrap();
    let owner = catalog.trusted_recovery_actor().unwrap();
    let scope = teams::general_scope(catalog.profile());
    let role = RoleId::new();
    let member_a = MemberId::new();
    let member_b = MemberId::new();
    catalog
        .apply(
            &owner,
            &PolicyMutation {
                request_id: RequestId::new(),
                expected_revision: catalog.revision().unwrap(),
                changes: vec![
                    PolicyChange::AddMember {
                        member: member_a,
                        source: MembershipSource::Teams,
                        identity: identity_a.policy_binding(),
                    },
                    PolicyChange::AddMember {
                        member: member_b,
                        source: MembershipSource::Teams,
                        identity: identity_b.policy_binding(),
                    },
                    PolicyChange::CreateRole {
                        role,
                        definition: RoleDefinition {
                            name: "Participate".into(),
                            tier: 0,
                            permissions: [
                                Permission::Access,
                                Permission::ViewSession,
                                Permission::UseSession,
                                Permission::Host(HostAction::new("mercury.react_to_message").unwrap()),
                            ]
                            .into(),
                            scopes: [scope].into(),
                        },
                    },
                    PolicyChange::AssignRole(Assignment { member: member_a, role, scope }),
                    PolicyChange::AssignRole(Assignment { member: member_b, role, scope }),
                    PolicyChange::SetTeamsEnabled(true),
                ],
            },
        )
        .unwrap();
    let member_peer = |identity: auth::mercury::VerifiedIdentity| {
        let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
        Peer {
            id: new_id(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: false,
            provider_admin: false,
            verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity)),
            member: Some(actor),
            principal: None,
            allow_unattached: false,
        }
    };
    let peer_a = member_peer(identity_a);
    let peer_b = member_peer(identity_b);

    // Each member holds its own reaction slot on the same row.
    let first = shared
        .dispatch("message.react", &json!({"session_id":sid,"row_id":2,"emoji":"🎉"}), &peer_a)
        .await
        .unwrap();
    assert_eq!(first["reactions"].as_array().unwrap().len(), 1, "{first:?}");
    assert_eq!(first["reactions"][0]["actor"], member_a.to_string());
    let second = shared
        .dispatch("message.react", &json!({"session_id":sid,"row_id":2,"emoji":"👀"}), &peer_b)
        .await
        .unwrap();
    let reactions = second["reactions"].as_array().unwrap();
    assert_eq!(reactions.len(), 2, "{second:?}");
    assert!(
        reactions.iter().any(|r| r["actor"] == member_a.to_string() && r["emoji"] == "🎉"),
        "{second:?}"
    );
    assert!(
        reactions.iter().any(|r| r["actor"] == member_b.to_string() && r["emoji"] == "👀"),
        "{second:?}"
    );
    // Member B clearing its own reaction leaves member A's standing.
    let cleared = shared
        .dispatch("message.react", &json!({"session_id":sid,"row_id":2,"emoji":null}), &peer_b)
        .await
        .unwrap();
    assert_eq!(cleared["reactions"].as_array().unwrap().len(), 1, "{cleared:?}");
    assert_eq!(cleared["reactions"][0]["actor"], member_a.to_string());
    let saved = mercury_engine::read_history(&parent.directory).unwrap();
    assert_eq!(saved.reactions(2).len(), 1);
    assert_eq!(saved.reactions(2)[0].actor.as_deref(), Some(member_a.to_string().as_str()));
    gateway.shutdown().await.unwrap();
}
