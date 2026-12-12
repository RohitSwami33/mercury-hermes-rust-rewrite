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
