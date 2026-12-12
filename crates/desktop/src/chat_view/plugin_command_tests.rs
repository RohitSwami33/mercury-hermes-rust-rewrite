use super::*;

#[test]
fn pending_skill_dispatch_stays_with_its_chat_connection_and_epoch() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let summary = app
            .library
            .as_ref()
            .unwrap()
            .create_session(None, None)
            .unwrap();
        app.open_gateway_chat(summary.clone());
        app.chat.ready = true;
        let connection = app.chat.connection.clone().unwrap();
        let other = remote::Connection::new(
            app.library.as_ref().unwrap().root().into(),
            remote::Route::Local,
            app.config.clone(),
        );
        let epoch = app.run_id;
        let pending =
            |connection: Arc<remote::Connection>, epoch, sid: &str| PendingPluginCommand {
                connection,
                name: "learn".into(),
                args: "notes".into(),
                epoch,
                session_id: Some(sid.into()),
                request_id: Some("request".into()),
            };
        for (conn, id, sid, dispatch) in [
            (&connection, epoch, summary.id.as_str(), true),
            (&other, epoch, summary.id.as_str(), false),
            (&connection, epoch + 1, summary.id.as_str(), false),
            (&connection, epoch, "another-chat", false),
        ] {
            app.chat.pending_plugin = Some(pending(conn.clone(), id, sid));
            let task = app.dispatch_pending_plugin(&summary.id);
            assert_eq!(iced_runtime::task::into_stream(task).is_some(), dispatch);
        }
        for (sid, kept) in [(summary.id.as_str(), true), ("another-chat", false)] {
            app.chat.pending_plugin = Some(pending(connection.clone(), epoch, sid));
            app.open_gateway_chat(summary.clone());
            assert_eq!(app.chat.pending_plugin.is_some(), kept);
        }
        for (id, kept) in [(epoch, false), (epoch + 1, true)] {
            app.chat.pending_plugin = Some(pending(connection.clone(), id, &summary.id));
            let _ = app.gateway_update(remote::Update::Created(Err("could not create".into())));
            assert_eq!(app.chat.pending_plugin.is_some(), kept);
        }
    });
}

#[test]
fn skill_command_during_creation_joins_the_pending_chat() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        app.chat_connection().unwrap();
        app.chat.sid = None;
        app.chat.ready = false;
        app.chat.creating = true;
        app.draft_files.pending = 1;
        app.banner = None;
        let _ = app.run_skill_command("learn".into(), "notes".into(), true);
        assert!(app.chat.pending_plugin.is_some());
        assert!(
            app.banner.is_none(),
            "a second creation attempt would block on the attachment"
        );
    });
}
