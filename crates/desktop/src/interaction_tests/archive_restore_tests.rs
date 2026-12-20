use super::*;

#[tokio::test]
async fn a_pending_restore_refreshes_the_saved_chat_after_its_notice_is_dismissed_or_replaced() {
    if !in_isolated_profile() { return; }
    let root = PathBuf::from(std::env::var_os("MERCURY_DATA_DIR").unwrap());
    let config = mercury_engine::Config {
        base_url: "http://127.0.0.1:1/v1".into(), model: "archive-fixture".into(),
        api_key: String::new(), ..Default::default()
    };
    Preferences::save(&config, None).unwrap();
    let library = Library::open(&root).unwrap();
    let saved = library.create_session(None, Some("Saved conversation")).unwrap();
    let mut history = History::default();
    history.turns.push(mercury_engine::Turn {
        prompt: "Keep this saved conversation".into(), context: String::new(), attachments: vec![],
        model: "archive-fixture".into(), entries: vec![Entry::Assistant {
            text: "A saved answer".into(), calls: vec![], continuation: None,
        }], status: mercury_engine::Status::Complete, message_times: vec![],
    });
    mercury_engine::restore_conversation(&saved.directory, serde_json::to_value(history).unwrap()).unwrap();
    let gateway = mercury_gateway::GatewayHost::bind(([127, 0, 0, 1], 0).into()).await.unwrap();
    let _owner = gateway.start_profile(mercury_gateway::GatewayConfig::new(&root, config)).await.unwrap();
    let mut window = Window::new();
    window.until(|app| app.chat.ready).await;
    window.dispatch(Message::CommandOpenSession(saved.id.clone()));
    window.until(|app| app.chat.ready && app.current.as_ref().is_some_and(|chat| chat.id == saved.id)).await;

    for replace in [false, true] {
        window.dispatch(Message::ArchiveSession(saved.id.clone(), true));
        window.until(|app| app.chat.ready
            && app.current.as_ref().is_some_and(|chat| chat.id != saved.id)
            && crate::archive_undo::available(app).is_some()).await;
        assert!(library.session(&saved.id).unwrap().archived);
        assert!(!window.app.sessions.iter().any(|chat| chat.id == saved.id));
        let draft = window.app.current.as_ref().unwrap().id.clone();
        window.app.composer = iced::widget::text_editor::Content::with_text("Keep the next draft");
        let token = crate::archive_undo::available(&window.app).unwrap().token.clone();
        window.dispatch(Message::UndoArchive(token));
        assert!(window.app.archive_restore.is_some());
        if replace { window.app.note("Keep the newer notice"); } else { window.dispatch(Message::Dismiss); }
        window.until(|app| app.archive_restore.is_none()).await;
        assert!(!library.session(&saved.id).unwrap().archived);
        assert!(window.app.sessions.iter().any(|chat| chat.id == saved.id && !chat.archived),
            "the successful reply refreshes the active list without a manual refresh");
        assert_eq!(window.app.current.as_ref().unwrap().id, draft);
        assert_eq!(window.app.composer.text(), "Keep the next draft");
        assert_eq!(window.app.banner.as_ref().map(|banner| banner.text.as_str()),
            replace.then_some("Keep the newer notice"));
    }
    window.dispatch(Message::Close);
    drop(window);
    gateway.shutdown().await.unwrap();
}
