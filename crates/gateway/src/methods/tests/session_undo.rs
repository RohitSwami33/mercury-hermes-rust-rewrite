use super::*;

#[tokio::test]
async fn session_undo_drops_the_last_turn_of_an_attached_session() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let root = dir.path().join("data");
    let library = Library::open(&root).unwrap();
    let parent = library.create_session(None, Some("Stored parent")).unwrap();
    let mut history = mercury_engine::History::default();
    for prompt in ["first question", ""] {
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
    history.turns[1].attachments.push(mercury_engine::Attachment::capture_bytes(
        &parent.directory, "notes.txt".into(), b"attachment only",
    ).unwrap());
    mercury_engine::restore_conversation(&parent.directory, serde_json::to_value(&history).unwrap()).unwrap();
    drop(library);

    let gateway = Gateway::start(GatewayConfig::new(&root, config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    // Validation and the unknown-parent verdict.
    assert!(call("session.undo", json!({"session_id":parent.id,"intent":"sideways"})).await.unwrap_err().message.contains("intent"));

    // Undo needs this socket attached; a fresh peer is refused before any rewind.
    let stranger = peer(true);
    let unattached = shared.dispatch("session.undo", &json!({"session_id":parent.id}), &stranger).await.unwrap_err();
    assert_eq!(unattached.code, 4001, "{unattached:?}");
    assert!(unattached.message.contains("not_attached") || unattached.message.contains("Resume"), "{unattached:?}");

    // Attached undo drops the last turn and reports the transcript rows removed.
    call("session.resume", json!({"session_id":parent.id})).await.unwrap();
    let undone = call("session.undo", json!({"session_id":parent.id})).await.unwrap();
    assert_eq!(undone["removed"], 2, "{undone}");
    assert_eq!(undone["undo_hint"], Value::Null);
    let parent_dir = shared.library.session_dir(&parent.id).unwrap();
    gateway.shutdown().await.unwrap();

    let (reopened, _) = mercury_engine::read_conversation(&parent_dir).unwrap();
    assert_eq!(reopened.turns.len(), 1);
    assert_eq!(reopened.turns[0].prompt, "first question");
    assert!(matches!(reopened.turns[0].entries.as_slice(),
        [mercury_engine::Entry::Assistant { text, .. }] if text == "answer"));
}

#[tokio::test]
async fn i18n_catalog_resolves_unknown_languages_to_en_with_an_empty_layer() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |params: Value| {
        gateway
            .shared
            .dispatch("i18n.catalog", &params, &local)
            .await
    };
    let english = call(json!({"lang": "en"})).await.unwrap();
    assert_eq!(english, json!({"lang": "en", "surface": "core", "messages": {}}));
    let upper = call(json!({"lang": "EN", "surface": "desktop"})).await.unwrap();
    assert_eq!(upper["lang"], "en");
    assert_eq!(upper["surface"], "desktop");
    // Unknown ids resolve to en with an empty layer, per the contract.
    let unknown = call(json!({"lang": "pt-BR", "surface": "tui"})).await.unwrap();
    assert_eq!(unknown, json!({"lang": "en", "surface": "tui", "messages": {}}));
    let bad_surface = call(json!({"lang": "en", "surface": "web"})).await.unwrap_err();
    assert_eq!(bad_surface.code, -32602);
    let missing = call(json!({})).await.unwrap_err();
    assert_eq!(missing.code, -32602);

    gateway.shutdown().await.unwrap();
}
