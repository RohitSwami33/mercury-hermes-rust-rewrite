use super::*;

const DRAFT: &str = "Keep this draft for later";

fn draft_chat(app: &mut Mercury, remote: bool) -> SessionSummary {
    let library = app.library.as_ref().unwrap().clone();
    let root = library.root().to_owned();
    app.config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        ..Default::default()
    };
    if remote {
        let origin = "http://127.0.0.1:1";
        app.connections.config.mode = connections::Mode::Remote;
        app.connections.config.url = origin.into();
        connections::save_test_token(&root, origin, "fixture-token").unwrap();
    } else {
        app.connections.config.mode = connections::Mode::Local;
    }
    let route = remote::Route::selected(&root, &app.connections).unwrap();
    let summary = if let Some(key) = route.view_key() {
        remote::remote_summary(&root, &key, &json!({"id":"capture-chat"})).unwrap()
    } else {
        library.create_session(None, Some("Draft owner")).unwrap()
    };
    std::fs::create_dir_all(&summary.directory).unwrap();
    app.chat = View::default();
    app.chat.connection = Some(remote::Connection::new(root, route, app.config.clone()));
    app.chat.sid = Some(summary.id.clone());
    app.chat.ready = true;
    app.chat.draft_loaded = true;
    app.current = Some(summary.clone());
    app.composer = text_editor::Content::with_text(DRAFT);
    let attachment = mercury_engine::Attachment::capture_bytes(
        &summary.directory,
        "notes.txt".into(),
        b"draft attachment",
    )
    .unwrap();
    app.draft_files
        .replace(&summary.directory, vec![attachment])
        .unwrap();
    app.save_draft().unwrap();
    summary
}

fn submit(app: &mut Mercury, prompt: &str, target: quick_entry::Target) {
    app.quick_entry.window = Some(iced::window::Id::unique());
    let _ = app.update(Message::QuickEntry(quick_entry::Action::Text(
        prompt.into(),
    )));
    let _ = app.update(Message::QuickEntry(quick_entry::Action::Target(target)));
    let _ = app.update(Message::QuickEntry(quick_entry::Action::Submit));
}

fn assert_draft(app: &Mercury, summary: &SessionSummary) {
    assert_eq!(app.composer.text().trim(), DRAFT);
    assert_eq!(app.draft_files.files.len(), 1);
    assert_eq!(app.draft_files.files[0].name, "notes.txt");
    assert_eq!(
        std::fs::read_to_string(summary.directory.join("draft.txt"))
            .unwrap()
            .trim(),
        DRAFT
    );
    let saved = attachments::DraftFiles::load(&summary.directory).unwrap();
    assert_eq!(
        serde_json::to_value(saved.files).unwrap(),
        serde_json::to_value(&app.draft_files.files).unwrap()
    );
}

fn acknowledge(app: &mut Mercury, prompt: &str) {
    let pending = app
        .chat
        .pending
        .as_ref()
        .expect("the capture submits a separate prompt");
    assert_eq!(pending.params["text"], prompt);
    assert!(pending.params.get("attachments").is_none());
    assert_eq!(pending.origin, Origin::QuickEntry);
    let id = pending.id.clone();
    let _ = app.gateway_update(remote::Update::Submitted(id, Ok(json!({}))));
    assert!(app.chat.pending.is_none());
    assert!(!app.chat.submitting);
}

#[test]
fn quick_entry_explains_why_sending_is_unavailable_during_submission_or_reply() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        for (running, submitting, expected) in [
            (false, false, "Enter to send · Esc to dismiss"),
            (true, false, "Mercury is replying — wait for it to finish"),
            (false, true, "Mercury is replying — wait for it to finish"),
        ] {
            app.running = running;
            app.chat.submitting = submitting;
            let labels = crate::profiles::tests::text_labels(quick_entry::view(&app));
            assert!(labels.iter().any(|label| label == expected));
        }
    });
}

#[test]
fn slash_prompts_keep_their_command_semantics_outside_the_composer() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        for (line, expected) in [
            ("/queue later", "later"),
            ("/steer now", "now"),
            (
                "/btw where",
                "Side question — answer it without changing the current task:\n\nwhere",
            ),
            (
                "/review",
                "Independently review the work just discussed (code, docs or PR). Report concrete issues, most severe first.",
            ),
        ] {
            let summary = draft_chat(&mut app, false);
            let _ = crate::slash::run_with_origin(&mut app, line, false).unwrap();
            assert_eq!(app.chat.pending.as_ref().unwrap().params["text"], expected);
            assert_draft(&app, &summary);
        }
        // A goal command belongs to the owner parser, not to the model.
        let summary = draft_chat(&mut app, false);
        let task = crate::slash::run_with_origin(&mut app, "/goal finish", false).unwrap();
        assert!(app.banner.is_none(), "the goal command runs natively");
        assert!(app.chat.pending.is_none(), "a goal command submits no model prompt");
        assert!(app.chat.pending_plugin.is_none(), "a ready chat dispatches at once");
        drop(task);
        assert_draft(&app, &summary);
        for (running, line, sends_literal) in [
            (true, "/queue /skills", true),
            (false, "/queue /skills", false),
            (true, "/steer /skills", false),
        ] {
            draft_chat(&mut app, false);
            app.screen = Screen::Chat;
            app.running = running;
            let _ = crate::slash::run_with_origin(&mut app, line, false).unwrap();
            if sends_literal {
                assert_eq!(app.chat.pending.as_ref().unwrap().params["text"], "/skills");
            } else {
                assert!(app.chat.pending.is_none());
                assert_eq!(app.screen, Screen::Tools);
            }
        }
        assert!(crate::slash::run(&mut app, "/retry").is_some());
        assert_eq!(app.banner.as_ref().unwrap().text, "Nothing to retry yet.");
    });
}

#[test]
fn composer_waits_for_pending_files_and_releases_a_held_prompt_with_its_attachments() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let summary = draft_chat(&mut app, false);
        app.draft_files.pending = 1;
        let _ = app.update(Message::Send);
        assert!(app.chat.pending.is_none());
        assert_draft(&app, &summary);

        app.draft_files.pending = 0;
        let config = app.config.clone();
        app.config = app.portal_config();
        app.portal_connected = false;
        app.free_tier.status = None;
        assert!(crate::starter::hold(&mut app, "Held question", true));
        app.config = config;
        let _ = crate::starter::release(&mut app);
        let pending = app.chat.pending.as_ref().unwrap();
        assert_eq!(pending.origin, Origin::Composer);
        assert_eq!(pending.params["text"], "Held question");
        assert_eq!(pending.params["attachments"], json!(app.draft_files.files));
    });
}

#[test]
fn current_chat_capture_preserves_the_main_draft_and_its_attachments() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let summary = draft_chat(&mut app, false);
        app.draft_files.pending = 1;
        submit(
            &mut app,
            "An unrelated question",
            quick_entry::Target::Current,
        );
        assert!(app.quick_entry.window.is_none());
        assert_draft(&app, &summary);
        assert_eq!(app.draft_files.pending, 1);
        acknowledge(&mut app, "An unrelated question");
        assert_draft(&app, &summary);
        assert_eq!(app.draft_files.pending, 1);
    });
}

#[test]
fn failed_capture_retries_keep_the_draft_and_submission_identity() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let summary = draft_chat(&mut app, false);
        submit(&mut app, DRAFT, quick_entry::Target::Current);
        let id = app.chat.pending.as_ref().unwrap().id.clone();
        let _ = app.gateway_update(remote::Update::Submitted(
            id.clone(),
            Err("fixture failure".into()),
        ));
        assert_draft(&app, &summary);
        assert!(app.quick_entry.window.is_none(), "sending closed Quick Entry");
        // Reopening offers the rejected capture, so Enter retries it without retyping.
        let reopen = |app: &mut Mercury| {
            let _ = app.update(Message::QuickEntry(quick_entry::Action::Opened(iced::window::Id::unique())));
        };
        reopen(&mut app);
        let _ = app.update(Message::QuickEntry(quick_entry::Action::Submit));
        assert!(app.quick_entry.window.is_none(), "Enter sent the offered capture");
        assert!(app.chat.submitting);
        assert_eq!(app.chat.pending.as_ref().unwrap().id, id, "the retry keeps the submission identity");
        assert_draft(&app, &summary);
        acknowledge(&mut app, DRAFT);
        assert_draft(&app, &summary);
        reopen(&mut app);
        let _ = app.update(Message::QuickEntry(quick_entry::Action::Submit));
        assert!(app.quick_entry.window.is_some(), "a delivered capture is not offered again");
    });
}

#[test]
fn a_failed_composer_send_is_not_offered_in_quick_entry() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        draft_chat(&mut app, false);
        app.composer = text_editor::Content::with_text("Sent from the composer");
        let _ = app.update(Message::Send);
        let pending = app.chat.pending.as_ref().expect("the composer submits its prompt");
        assert_eq!(pending.origin, Origin::Composer);
        let id = pending.id.clone();
        let _ = app.gateway_update(remote::Update::Submitted(id, Err("fixture failure".into())));
        // Only a Quick Entry capture is kept for retry; the composer still holds its own text.
        let _ = app.update(Message::QuickEntry(quick_entry::Action::Opened(iced::window::Id::unique())));
        let _ = app.update(Message::QuickEntry(quick_entry::Action::Submit));
        assert!(app.quick_entry.window.is_some(), "Quick Entry offered the composer's prompt");
        assert_eq!(app.composer.text().trim(), "Sent from the composer");
    });
}

#[test]
fn deferred_capture_prompts_preserve_local_and_remote_drafts() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        for remote in [false, true] {
            let summary = draft_chat(&mut app, remote);
            app.chat.ready = false;
            app.chat.draft_loaded = false;
            submit(
                &mut app,
                "Send once connected",
                quick_entry::Target::Current,
            );
            assert_eq!(
                app.chat.quick_prompt.as_deref(),
                Some("Send once connected")
            );
            assert!(app.chat.pending.is_none());
            let _ = app.gateway_update(remote::Update::Snapshot(
                json!({"messages":[],"info":{},"running":false}),
            ));
            assert_eq!(app.chat.is_remote(), remote);
            assert!(app.chat.ready);
            assert!(app.chat.quick_prompt.is_none());
            assert_draft(&app, &summary);
            acknowledge(&mut app, "Send once connected");
            assert_draft(&app, &summary);
        }
    });
}

#[test]
fn new_chat_capture_keeps_the_old_draft_and_sends_in_the_created_chat() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let old = draft_chat(&mut app, false);
        submit(&mut app, "A new conversation", quick_entry::Target::NewChat);
        assert!(app.chat.creating);
        assert_eq!(app.chat.quick_prompt.as_deref(), Some("A new conversation"));
        let new = app
            .library
            .as_ref()
            .unwrap()
            .create_session(None, Some("Capture destination"))
            .unwrap();
        let _ = app.gateway_update(remote::Update::Created(Ok(new.id.clone())));
        let _ = app.gateway_update(remote::Update::Snapshot(
            json!({"messages":[],"info":{},"running":false}),
        ));
        assert_eq!(
            app.chat.pending.as_ref().unwrap().params["session_id"],
            new.id
        );
        acknowledge(&mut app, "A new conversation");
        assert!(app.composer.text().trim().is_empty());
        assert!(app.draft_files.files.is_empty());
        assert_eq!(
            std::fs::read_to_string(old.directory.join("draft.txt"))
                .unwrap()
                .trim(),
            DRAFT
        );
        assert_eq!(
            attachments::DraftFiles::load(&old.directory)
                .unwrap()
                .files
                .len(),
            1
        );
    });
}

#[test]
fn a_rejected_new_chat_capture_retries_in_the_chat_it_created() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let old = draft_chat(&mut app, false);
        submit(&mut app, "A new conversation", quick_entry::Target::NewChat);
        let new = app.library.as_ref().unwrap().create_session(None, Some("Capture destination")).unwrap();
        let _ = app.gateway_update(remote::Update::Created(Ok(new.id.clone())));
        let _ = app.gateway_update(remote::Update::Snapshot(json!({"messages":[],"info":{},"running":false})));
        let id = app.chat.pending.as_ref().unwrap().id.clone();
        let _ = app.gateway_update(remote::Update::Submitted(id.clone(), Err("fixture failure".into())));

        // Reopening offers the capture aimed at the chat it created; Enter retries it there.
        let _ = app.update(Message::QuickEntry(quick_entry::Action::Opened(iced::window::Id::unique())));
        let _ = app.update(Message::QuickEntry(quick_entry::Action::Submit));
        assert!(!app.chat.creating, "the retry does not create a second chat");
        assert_eq!(app.current.as_ref().unwrap().id, new.id);
        let pending = app.chat.pending.as_ref().unwrap();
        assert_eq!((pending.id.as_str(), pending.params["session_id"].as_str()), (id.as_str(), Some(new.id.as_str())),
            "the retry keeps the first chat and submission");
        acknowledge(&mut app, "A new conversation");
        assert_eq!(std::fs::read_to_string(old.directory.join("draft.txt")).unwrap().trim(), DRAFT);
    });
}

/// Open `summary` the way the sidebar does, then let it connect.
fn navigate(app: &mut Mercury, summary: &SessionSummary) {
    app.open_gateway_chat(summary.clone());
    assert_eq!(app.current.as_ref().map(|current| current.id.as_str()), Some(summary.id.as_str()));
    let _ = app.gateway_update(remote::Update::Snapshot(json!({"messages":[],"info":{},"running":false})));
    app.chat.ready = true;
}

fn reopen_and_send(app: &mut Mercury) {
    let _ = app.update(Message::QuickEntry(quick_entry::Action::Opened(iced::window::Id::unique())));
    let _ = app.update(Message::QuickEntry(quick_entry::Action::Submit));
}

#[test]
fn a_rejected_capture_retries_with_its_submission_after_opening_its_chat_again() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let first = draft_chat(&mut app, false);
        submit(&mut app, "Meant for the first chat", quick_entry::Target::Current);
        let id = app.chat.pending.as_ref().unwrap().id.clone();
        let _ = app.gateway_update(remote::Update::Submitted(id.clone(), Err("fixture failure".into())));

        let other = app.library.as_ref().unwrap().create_session(None, Some("Another chat")).unwrap();
        navigate(&mut app, &other);
        reopen_and_send(&mut app);
        assert!(!app.chat.submitting, "nothing is sent to a chat the capture was not meant for");

        app.open_gateway_chat(first.clone());
        assert!(!app.chat.ready, "the original chat is still connecting");
        assert!(app.chat.pending.is_none(), "opening the chat cleared its pending submission");
        reopen_and_send(&mut app);
        assert!(app.chat.quick_prompt.is_none(), "a retry must not become an unbound deferred prompt");
        assert!(app.chat.pending.is_none(), "submission state is restored only at dispatch");
        assert!(app.quick_entry.window.is_some(), "the retry stays available");
        let _ = app.gateway_update(remote::Update::Snapshot(json!({"messages":[],"info":{},"running":false})));
        assert!(!app.chat.submitting, "connecting alone does not send the capture");
        reopen_and_send(&mut app);
        let pending = app.chat.pending.as_ref().expect("the retry is sent");
        assert_eq!((pending.id.as_str(), pending.params["session_id"].as_str()), (id.as_str(), Some(first.id.as_str())),
            "the retry keeps the chat and the submission it was first sent with");
    });
}

#[test]
fn changing_a_rejected_capture_or_choosing_new_chat_starts_a_new_submission() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        draft_chat(&mut app, false);
        submit(&mut app, "Original capture", quick_entry::Target::Current);
        let id = app.chat.pending.as_ref().unwrap().id.clone();
        let _ = app.gateway_update(remote::Update::Submitted(id.clone(), Err("fixture failure".into())));
        let other = app.library.as_ref().unwrap().create_session(None, Some("Another chat")).unwrap();
        navigate(&mut app, &other);
        submit(&mut app, "Edited capture", quick_entry::Target::Current);
        let pending = app.chat.pending.as_ref().expect("edited capture can be sent in another chat");
        assert_ne!(pending.id, id);
        assert_eq!(pending.params["session_id"], other.id);
        let edited = pending.id.clone();
        let _ = app.gateway_update(remote::Update::Submitted(edited.clone(), Err("fixture failure".into())));

        submit(&mut app, "Edited capture", quick_entry::Target::NewChat);
        assert!(app.chat.creating, "explicit New chat creates a separate destination");
        let new = app.library.as_ref().unwrap().create_session(None, Some("New capture")).unwrap();
        let _ = app.gateway_update(remote::Update::Created(Ok(new.id.clone())));
        let _ = app.gateway_update(remote::Update::Snapshot(json!({"messages":[],"info":{},"running":false})));
        let pending = app.chat.pending.as_ref().expect("new chat capture is sent");
        assert_ne!(pending.id, edited);
        assert_eq!(pending.params["session_id"], new.id);
    });
}

#[test]
fn a_rejected_capture_waits_for_its_own_gateway() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        draft_chat(&mut app, false);
        submit(&mut app, "Meant for this gateway", quick_entry::Target::Current);
        let id = app.chat.pending.as_ref().unwrap().id.clone();
        let _ = app.gateway_update(remote::Update::Submitted(id.clone(), Err("fixture failure".into())));
        let local = app.chat.connection.clone().unwrap();

        // The same session id on another gateway is another chat.
        let root = app.library.as_ref().unwrap().root().to_owned();
        let origin = "http://127.0.0.1:1";
        app.connections.config.mode = connections::Mode::Remote;
        app.connections.config.url = origin.into();
        connections::save_test_token(&root, origin, "fixture-token").unwrap();
        let elsewhere = remote::Route::selected(&root, &app.connections).unwrap();
        app.chat.connection = Some(remote::Connection::new(root, elsewhere, app.config.clone()));
        reopen_and_send(&mut app);
        assert!(!app.chat.submitting, "a session id from another gateway is not the capture's chat");

        app.connections.config.mode = connections::Mode::Local;
        app.chat.connection = Some(local);
        reopen_and_send(&mut app);
        assert_eq!(app.chat.pending.as_ref().map(|pending| pending.id.as_str()), Some(id.as_str()));
    });
}

#[test]
fn a_rejected_capture_is_not_retried_into_a_different_chat() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        draft_chat(&mut app, false);
        submit(&mut app, "Meant for the first chat", quick_entry::Target::Current);
        let id = app.chat.pending.as_ref().unwrap().id.clone();
        let _ = app.gateway_update(remote::Update::Submitted(id, Err("fixture failure".into())));
        let other = app.library.as_ref().unwrap().create_session(None, Some("Another chat")).unwrap();
        app.current = Some(other);
        let _ = app.update(Message::QuickEntry(quick_entry::Action::Opened(iced::window::Id::unique())));
        let _ = app.update(Message::QuickEntry(quick_entry::Action::Submit));
        assert!(!app.chat.submitting, "nothing is sent to a chat the capture was not meant for");
        assert!(app.quick_entry.window.is_some(), "Quick Entry stays open with the capture");
    });
}

#[test]
fn capture_commands_keep_the_main_draft_and_run_their_existing_actions() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let summary = draft_chat(&mut app, false);
        submit(&mut app, "/model", quick_entry::Target::Current);
        assert!(app.models.picker);
        assert!(app.chat.pending.is_none());
        assert_draft(&app, &summary);
        submit(
            &mut app,
            "/plan check the build",
            quick_entry::Target::Current,
        );
        acknowledge(
            &mut app,
            "Write a markdown implementation plan for the following and save it under .mercury/plans/. Do not execute anything else.\n\ncheck the build",
        );
        assert_draft(&app, &summary);
        submit(&mut app, "/help", quick_entry::Target::Current);
        assert!(
            app.banner
                .as_ref()
                .is_some_and(|banner| banner.text.contains("type / to browse"))
        );
        assert_draft(&app, &summary);
    });
}

#[test]
fn deferred_capture_commands_dispatch_after_the_chat_connects() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let summary = draft_chat(&mut app, false);
        app.chat.ready = false;
        submit(
            &mut app,
            "/plan check the build",
            quick_entry::Target::Current,
        );
        let _ = app.gateway_update(remote::Update::Snapshot(
            json!({"messages":[],"info":{},"running":false}),
        ));
        acknowledge(
            &mut app,
            "Write a markdown implementation plan for the following and save it under .mercury/plans/. Do not execute anything else.\n\ncheck the build",
        );
        assert_draft(&app, &summary);
    });
}

#[test]
fn a_capture_held_for_sign_in_keeps_its_origin_when_released() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let summary = draft_chat(&mut app, false);
        app.config = app.portal_config();
        app.portal_connected = false;
        app.free_tier.status = None;
        assert!(starter::sign_up_required(&app));
        submit(&mut app, "Send after sign in", quick_entry::Target::Current);
        assert_eq!(app.starter.held.as_deref(), Some("Send after sign in"));
        assert!(app.chat.pending.is_none());
        assert_draft(&app, &summary);
        app.portal_connected = true;
        let _ = starter::release(&mut app);
        acknowledge(&mut app, "Send after sign in");
        assert_draft(&app, &summary);
    });
}

#[test]
fn ordinary_composer_commands_still_send_and_clear_their_own_attachments() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let summary = draft_chat(&mut app, false);
        app.composer = text_editor::Content::with_text("/model");
        let _ = app.update(Message::Send);
        assert!(app.models.picker);
        assert!(app.composer.text().trim().is_empty());
        app.composer = text_editor::Content::with_text("/plan check the build");
        let _ = app.update(Message::Send);
        let pending = app.chat.pending.as_ref().unwrap();
        assert_eq!(pending.origin, Origin::Composer);
        assert_eq!(pending.params["attachments"], json!(app.draft_files.files));
        let id = pending.id.clone();
        let _ = app.gateway_update(remote::Update::Submitted(id, Ok(json!({}))));
        assert!(app.composer.text().trim().is_empty());
        assert!(app.draft_files.files.is_empty());
        assert!(!summary.directory.join("draft.txt").exists());
        assert!(
            attachments::DraftFiles::load(&summary.directory)
                .unwrap()
                .files
                .is_empty()
        );
    });
}

#[test]
fn a_capture_started_during_submission_releases_its_count_when_the_send_lands() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let chat = draft_chat(&mut app, false);
        app.composer = text_editor::Content::with_text("send this");
        let (epoch, draft) = (app.run_id, app.draft_epoch);
        let _ = app.update(Message::Send);
        let id = app.chat.pending.as_ref().unwrap().id.clone();
        let source = tempfile::tempdir().unwrap();
        let path = source.path().join("paste.png");
        std::fs::write(&path, b"png").unwrap();
        let task = app.update_inner(Message::PastedImage(epoch, draft, false, Ok(Some(path))));
        assert!(iced_runtime::task::into_stream(task).is_some());
        assert_eq!(app.draft_files.pending, 1);
        let _ = app.gateway_update(remote::Update::Submitted(id, Ok(json!({}))));
        assert_eq!(app.draft_files.pending, 0, "the sent draft cannot block future sends");

        // The next draft can have its own capture by the time the old callback arrives.
        let _ = app.attachment_action(attachments::Action::Drop(source.path().join("new.txt")));
        let _ = app.attachment_action(attachments::Action::Captured(
            chat.id, epoch, draft, Err("stale capture".into()),
        ));
        assert_eq!(app.draft_files.pending, 1, "keep the new draft's capture");
    });
}

#[test]
fn a_clipboard_read_from_an_ended_draft_lands_nowhere() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let _summary = draft_chat(&mut app, false);
        app.composer = text_editor::Content::with_text("Send this");
        let read = app.draft_epoch;
        let _ = app.update(Message::Send);
        let pending = app.chat.pending.as_ref().expect("the composer submits");
        assert_eq!(pending.origin, Origin::Composer);
        let id = pending.id.clone();
        let _ = app.gateway_update(remote::Update::Submitted(id, Ok(json!({}))));
        assert!(app.composer.text().is_empty());
        assert!(app.draft_files.files.is_empty());
        assert_eq!(app.draft_epoch, read.wrapping_add(1), "sending ends the draft the read started in");
        let epoch = app.run_id;

        let source = tempfile::tempdir().unwrap();
        let path = source.path().join("paste.png");
        std::fs::write(&path, b"png").unwrap();
        let out = app.update_inner(Message::PastedImage(epoch, read, false, Ok(Some(path.clone()))));
        assert!(iced_runtime::task::into_stream(out).is_none(), "the old image starts no capture");
        assert!(!path.exists(), "and its copy is removed");
        assert_eq!(app.draft_files.pending, 0, "and it counts against nothing");
        assert!(app.draft_files.files.is_empty(), "the next draft keeps its own attachments");

        let out = app.update_inner(Message::PastedImage(epoch, read, true, Ok(None)));
        assert!(iced_runtime::task::into_stream(out).is_none(), "the menu's text fallback is not read for an ended draft");
        let _ = app.update_inner(Message::PasteIntoComposer(epoch, read, Some("late text".into())));
        assert!(app.composer.text().is_empty(), "and its text cannot join the next draft");

        let current = app.draft_epoch;
        let _ = app.update_inner(Message::PasteIntoComposer(epoch, current, Some("pasted once".into())));
        assert_eq!(app.composer.text(), "pasted once", "a paste into the live draft still inserts once");
    });
}
