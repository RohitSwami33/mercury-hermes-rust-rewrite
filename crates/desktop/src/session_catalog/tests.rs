use super::*;
use crate::interaction_tests::isolated_ui_test;

fn saved(lib: &Library, project: Option<&str>, title: &str) -> SessionSummary {
    let row = lib.create_session(project, Some(title)).unwrap();
    Session::open(&row.directory)
        .unwrap()
        .record_turn(mercury_engine::Turn {
            prompt: title.into(),
            context: String::new(),
            attachments: vec![],
            message_times: vec![],
            model: "fixture".into(),
            entries: vec![],
            status: mercury_engine::Status::Complete,
        })
        .unwrap();
    lib.touch_session(&row.id).unwrap()
}

#[test]
fn startup_restores_valid_tabs_and_explicit_windows_override_reopen_preferences() {
    isolated_ui_test(|| {
        let lib = Library::open_default().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let project = lib.add_project(workspace.path()).unwrap();
        let old = saved(&lib, None, "Archived");
        lib.set_archived(&old.id, true).unwrap();
        let first = saved(&lib, Some(&project.id), "Saved tab");
        let second = saved(&lib, Some(&project.id), "Last active");
        let mut tabs = tabs::State::default();
        tabs.activate(&old, false);
        tabs.activate(&first, false);
        tabs.save(lib.root()).unwrap();
        lib.select_session(&second.id).unwrap();

        let (mut app, _) = Mercury::new();
        assert_eq!(app.onboarding.kind, onboarding::Kind::Rename);
        assert_eq!(app.project, Some(project.clone()));
        assert_eq!(app.projects, [project]);
        assert_eq!(app.current.as_ref().unwrap().id, first.id);
        assert_eq!(app.tabs.entries.len(), 1);
        assert_eq!(app.sessions.len(), 2);
        assert!(app.sessions.iter().all(|s| !s.archived));
        app.appearance.preferences.reopen_last_chat = false;
        assert!(app.startup_catalog(None).is_none());
        assert_eq!(app.startup_catalog(Some(&second.id)).unwrap().id, second.id);
        app.appearance.preferences.reopen_last_chat = true;
        lib.select_session(&second.id).unwrap();
        assert_eq!(app.startup_catalog(Some("missing")).unwrap().id, first.id);
        tabs::State::default().save(lib.root()).unwrap();
        assert_eq!(app.startup_catalog(None).unwrap().id, second.id);
        assert!(app.tabs.entries.is_empty());
    });
}

#[test]
fn archive_hints_follow_the_project_while_command_center_keeps_all_chats() {
    isolated_ui_test(|| {
        let lib = Library::open_default().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let project = lib.add_project(workspace.path()).unwrap();
        let elsewhere = saved(&lib, None, "General");
        let archived = saved(&lib, Some(&project.id), "Project");
        lib.set_archived(&archived.id, true).unwrap();
        lib.select_project(Some(&project.id)).unwrap();
        let (mut app, _) = Mercury::new();
        assert_eq!(app.project.as_ref().unwrap().id, project.id);
        app.screen = Screen::CommandCenter;
        app.refresh_sessions();
        assert!(app.has_archived_sessions && app.sessions.is_empty());
        for id in [&archived.id, &elsewhere.id] {
            assert!(app.command_sessions.iter().any(|s| &s.id == id));
        }
        let _ = app.update(Message::ArchiveFilter(ArchiveFilter::Archived));
        assert!(!app.has_archived_sessions);
        assert_eq!(app.sessions, [lib.session(&archived.id).unwrap()]);
        lib.set_archived(&archived.id, false).unwrap();
        let _ = app.update(Message::ArchiveFilter(ArchiveFilter::Active));
        assert!(!app.has_archived_sessions);
        assert_eq!(app.sessions, [lib.session(&archived.id).unwrap()]);
    });
}

#[test]
fn closed_archived_tabs_and_empty_project_hints_survive_startup() {
    isolated_ui_test(|| {
        let lib = Library::open_default().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let project = lib.add_project(workspace.path()).unwrap();
        let old = saved(&lib, None, "Archived elsewhere");
        let mut tabs = tabs::State::default();
        tabs.activate(&old, false);
        tabs.close(&old.id);
        tabs.save(lib.root()).unwrap();
        lib.set_archived(&old.id, true).unwrap();
        lib.select_project(Some(&project.id)).unwrap();

        let (mut app, _) = Mercury::new();
        app.refresh_sessions();
        assert!(app.sessions.is_empty());
        assert!(
            !app.has_archived_sessions,
            "another project's archive leaked into the hint"
        );
        let snapshot = lib.catalog_snapshot().unwrap();
        assert!(!app.has_archived(&snapshot));
        let mut restored = tabs::State::load(&snapshot);
        assert!(restored.entries.is_empty() && restored.active.is_none());
        assert_eq!(restored.reopen().as_deref(), Some(old.id.as_str()));
        assert!(restored.reopen().is_none());
    });
}

#[test]
fn archive_hint_and_command_center_follow_the_live_gateway_selection() {
    isolated_ui_test(|| {
        let lib = Library::open_default().unwrap();
        let old = saved(&lib, None, "Old notes");
        lib.set_archived(&old.id, true).unwrap();
        let active = saved(&lib, None, "Current");
        let (mut app, _) = Mercury::new();
        app.refresh_sessions();
        assert_eq!(app.archive_filter, ArchiveFilter::Active);
        assert!(app.sessions.iter().any(|s| s.id == active.id));
        assert!(!app.needs_archive_hint());
        assert!(!app.has_archived_sessions);
        app.archive_filter = ArchiveFilter::Archived;
        app.sessions.clear();
        assert!(!app.needs_archive_hint());
        app.archive_filter = ArchiveFilter::Active;
        assert!(app.needs_archive_hint());
        app.command_sessions.clear();
        app.command_error = Some("old error".into());
        app.refresh_command_center();
        assert!(app.command_error.is_none());
        assert!(app.command_sessions.iter().any(|s| s.id == old.id));
        assert!(app.command_sessions.iter().any(|s| s.id == active.id));
        let origin = "http://127.0.0.1:1";
        connections::save_test_token(lib.root(), origin, "fixture").unwrap();
        app.connections.config.url = origin.into();
        app.connections.config.mode = connections::Mode::Remote;
        app.refresh_gateway_route();
        app.chat.tasks.clear();
        assert!(app.chat.is_remote());
        assert!(!app.needs_archive_hint());
        app.refresh_command_center();
        assert!(app.command_sessions.is_empty() && app.command_error.is_none());
        app.connections.config.mode = connections::Mode::Local;
        app.refresh_gateway_route();
        assert!(!app.chat.is_remote());
        assert_eq!(app.current.as_ref().unwrap().id, active.id);
        assert!(app.sessions.iter().any(|s| s.id == active.id));
        app.chat.tasks.clear();
    });
}

#[test]
fn empty_drafts_do_not_skip_the_welcome_screen_or_advertise_an_archive() {
    isolated_ui_test(|| {
        let library = Library::open_default().unwrap();
        let draft = library.create_session(None, Some("Unsent")).unwrap();
        assert!(draft.last_active.is_none());
        let catalog = library.catalog_snapshot().unwrap();
        assert!(catalog.has_sessions(&SessionQuery::default()).unwrap());
        let (mut app, _) = Mercury::new();
        assert_eq!(app.onboarding.kind, onboarding::Kind::Welcome);
        assert!(app.sessions.is_empty());
        library.set_archived(&draft.id, true).unwrap();
        let catalog = library.catalog_snapshot().unwrap();
        assert!(
            catalog
                .has_sessions(&SessionQuery {
                    archive: ArchiveFilter::Archived,
                    ..Default::default()
                })
                .unwrap()
        );
        assert!(!app.has_archived(&catalog));
        app.refresh_sessions();
        assert!(!app.has_archived_sessions);
        let saved = saved(&library, None, "Visible");
        library.set_archived(&saved.id, true).unwrap();
        app.refresh_sessions();
        assert!(app.has_archived_sessions);
    });
}

#[test]
fn refreshing_only_the_hint_tracks_archive_changes_and_clears_stale_results() {
    isolated_ui_test(|| {
        let library = Library::open_default().unwrap();
        let (mut app, _) = Mercury::new();
        app.has_archived_sessions = true;
        app.refresh_archived_availability();
        assert!(!app.has_archived_sessions);

        let chat = saved(&library, None, "From another window");
        library.set_archived(&chat.id, true).unwrap();
        app.refresh_archived_availability();
        assert!(app.has_archived_sessions);

        app.archive_filter = ArchiveFilter::Archived;
        app.refresh_archived_availability();
        assert!(!app.has_archived_sessions);
        app.archive_filter = ArchiveFilter::Active;
        app.refresh_archived_availability();
        assert!(app.has_archived_sessions);

        library.set_archived(&chat.id, false).unwrap();
        app.refresh_archived_availability();
        assert!(!app.has_archived_sessions);
        assert!(app.sessions.is_empty());
    });
}

#[test]
fn remote_startup_never_opens_a_same_id_local_window() {
    isolated_ui_test(|| {
        let library = Library::open_default().unwrap();
        let chat = saved(&library, None, "Local only");
        let (mut app, _) = Mercury::new();
        app.connections.config.mode = connections::Mode::Remote;
        app.appearance.preferences.reopen_last_chat = true;
        app.tabs = tabs::State::default();
        app.sessions.clear();
        assert!(app.startup_catalog(Some(&chat.id)).is_none());
        assert!(app.tabs.entries.is_empty() && app.sessions.is_empty());
    });
}
