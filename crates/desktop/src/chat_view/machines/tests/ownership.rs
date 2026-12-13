use super::*;
use crate::interaction_tests::{click_label, element_texts};

fn labels(app: &Mercury) -> Vec<String> {
    element_texts(app.machine_chats())
}

fn local_list(app: &mut Mercury, rows: Vec<SessionSummary>) -> Arc<Owner> {
    let owner = Arc::new(Owner::local(app.library.as_ref().unwrap().root()));
    app.machines.sections = vec![Section {
        owner: owner.clone(),
        rows,
        loading: false,
        failed: false,
    }];
    app.machines.index();
    owner
}

#[tokio::test]
async fn local_lists_skip_unstarted_chats_and_ignore_refresh_after_leaving_the_list() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, row) = local();
    assert!(!app.has_other_machines());
    app.library
        .as_ref()
        .unwrap()
        .create_session(None, Some("Empty draft"))
        .unwrap();
    let _ = app.machine_event(Event::Refresh);
    assert!(!app.show_machine_chats());
    let task = app.machine_event(Event::Toggle);
    assert!(app.has_other_machines());
    assert!(
        labels(&app)
            .iter()
            .any(|label| label.starts_with("Loading"))
    );
    assert!(!labels(&app).contains(&"No matching chats".to_owned()));
    for message in outputs(task).await {
        let _ = app.update_inner(message);
    }
    assert_eq!(app.machines.filtered_rows(&app).len(), 1);
    assert_eq!(app.machines.filtered_rows(&app)[0].1.id, row.id);
    let _ = app.machine_event(Event::Toggle);
    assert!(!app.show_machine_chats());
    assert!(!app.has_other_machines());
    let _ = app.machine_event(Event::Refresh);
    assert!(!app.show_machine_chats());
}

#[tokio::test]
async fn the_visible_page_is_clamped_and_only_renders_its_own_chat_controls() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, row) = local();
    let rows: Vec<_> = (0..17)
        .map(|n| SessionSummary {
            id: format!("row-{n:02}"),
            title: format!("Chat {n:02}"),
            ..row.clone()
        })
        .collect();
    local_list(&mut app, rows);
    let visible = labels(&app);
    assert!(visible.contains(&"1 / 3".into()));
    assert!(!visible.contains(&"Retry".into()));
    assert!(visible.contains(&"Chat 00".into()) && visible.contains(&"Chat 07".into()));
    assert!(!visible.contains(&"Chat 08".into()));
    assert!(!visible.contains(&"No matching chats".into()));
    assert!(click_label(app.machine_chats(), "Previous").is_empty());
    assert!(matches!(
        click_label(app.machine_chats(), "Next").as_slice(),
        [Message::MachineChats(Event::Page(1))]
    ));
    let _ = app.machine_event(Event::Page(1));
    let visible = labels(&app);
    assert!(visible.contains(&"2 / 3".into()));
    assert!(visible.contains(&"Chat 08".into()) && visible.contains(&"Chat 15".into()));
    assert!(!visible.contains(&"Chat 07".into()));
    app.machines.page = usize::MAX;
    let visible = labels(&app);
    assert!(visible.contains(&"3 / 3".into()) && visible.contains(&"Chat 16".into()));
    assert!(!visible.contains(&"Chat 15".into()));
    assert!(click_label(app.machine_chats(), "Next").is_empty());
    assert!(matches!(
        click_label(app.machine_chats(), "Previous").as_slice(),
        [Message::MachineChats(Event::Page(1))]
    ));
    let _ = app.machine_event(Event::Search("Device".into()));
    assert_eq!(app.machines.filtered_rows(&app).len(), 17);
    let _ = app.machine_event(Event::Search("nothing here".into()));
    let none = labels(&app);
    assert!(none.contains(&"No matching chats".into()));
    assert!(!none.contains(&"Previous".into()) && !none.contains(&"Next".into()));
    app.machines.sections[0].failed = true;
    let failed = labels(&app);
    assert!(failed.iter().any(|label| label.contains("unavailable")));
    assert!(failed.contains(&"Retry".into()));
}

#[tokio::test]
async fn interrupt_control_requires_the_ready_running_session_and_its_exact_directory() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, row) = local();
    let owner = local_list(&mut app, vec![row.clone()]);
    assert!(owner.selected(&app));
    app.chat.generation = 42;
    app.current = Some(row.clone());
    for (running, ready, visible) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, true),
    ] {
        app.running = running;
        app.chat.ready = ready;
        assert_eq!(labels(&app).contains(&"Stop".to_string()), visible);
    }
    let mut wrong = row.clone();
    wrong.directory.push("other");
    app.current = Some(wrong);
    assert!(!labels(&app).contains(&"Stop".into()));
    let _ = app.machine_event(Event::Stop(owner.clone(), row.id.clone(), 42));
    assert!(!app.stopping);
    let mut wrong = row.clone();
    wrong.id.push('x');
    app.current = Some(wrong);
    assert!(!labels(&app).contains(&"Stop".into()));
    let _ = app.machine_event(Event::Stop(owner.clone(), row.id.clone(), 42));
    assert!(!app.stopping);
    app.current = Some(row.clone());
    app.stopping = true;
    assert!(click_label(app.machine_chats(), "Stop").is_empty());
    app.stopping = false;
    let clicks = click_label(app.machine_chats(), "Stop");
    assert!(
        matches!(clicks.as_slice(),[Message::MachineChats(Event::Stop(selected,id,42))] if Arc::ptr_eq(selected,&owner)&&*id==row.id)
    );
    app.chat.connection = None;
    assert!(!labels(&app).contains(&"Stop".into()));
}

#[tokio::test]
async fn remote_rows_keep_advertised_project_scope_and_suppress_invalid_profiles() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, _) = local();
    let conn = saved(&mut app, "http://127.0.0.1:1", "Office");
    let root = app.library.as_ref().unwrap().root();
    let owner = Owner::remote(&app, root, &conn).unwrap();
    for bad in [" ".to_owned(), "p".repeat(65), "a\nb".into()] {
        assert!(
            owner
                .remote_rows(&conn, json!({"profile_name":bad,"sessions":[]}))
                .is_err()
        );
    }
    assert!(
        owner
            .remote_rows(&conn, json!({"profile_name":"p".repeat(64),"sessions":[]}))
            .is_ok()
    );
    assert!(owner.remote_rows(&conn, json!({"sessions":false})).is_err());
    let mut reply = json!({"audience_available":true,"project_scope_available":true,"sessions":[
        {"id":"personal","audience":{"kind":"general"}},
        {"id":"project","audience":{"kind":"project","project_id":"a"},"project_id":"a"},
        {"id":"mismatch","audience":{"kind":"project","project_id":"a"},"project_id":"b"},
        {"id":"retired","audience":{"kind":"retired"}},
        {"id":"unknown"},
        {"id":"agent","audience":{"kind":"general"},"bot":"one"}
    ]});
    let ids = |v: Value| {
        owner
            .remote_rows(&conn, v)
            .unwrap()
            .rows
            .into_iter()
            .map(|r| r.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(reply.clone()), ["personal", "project"]);
    reply["project_scope_available"] = json!(false);
    assert_eq!(ids(reply), ["personal"]);
    app.machines.sections.push(Section {
        owner: Arc::new(owner),
        rows: vec![],
        failed: false,
        loading: false,
    });
    let current = app.current.clone();
    app.disconnect_gateway(&conn.route).unwrap();
    assert_eq!(app.current, current);
    assert!(!app.gateway_pool.contains_key(&conn.route));
    assert!(app.machines.sections.last().unwrap().failed);
    assert!(
        labels(&app)
            .iter()
            .any(|label| label.contains("Office") && label.contains("unavailable"))
    );
}

#[tokio::test]
async fn moved_or_archived_local_rows_require_a_refresh_and_project_selection_is_exact() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, row) = local();
    let owner = local_list(&mut app, vec![row.clone()]);
    app.machines.sections[0].rows[0].directory.push("stale");
    let _ = app.machine_event(Event::Open(owner.clone(), row.id.clone()));
    assert!(app.show_machine_chats());
    app.machines.sections[0].rows[0] = row.clone();
    let library = app.library.as_ref().unwrap().clone();
    library.set_archived(&row.id, true).unwrap();
    let _ = app.machine_event(Event::Open(owner, row.id));
    assert!(app.show_machine_chats());
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let earlier = library.add_project(a.path()).unwrap();
    let selected = library.add_project(b.path()).unwrap();
    let target = library
        .create_session(Some(&selected.id), Some("In project"))
        .unwrap();
    app.project = Some(earlier);
    let _ = app.restore_local_sidebar(Some(&target));
    assert_eq!(app.project.as_ref().unwrap().id, selected.id);
    let general = library.create_session(None, Some("General")).unwrap();
    let _ = app.restore_local_sidebar(Some(&general));
    assert!(app.project.is_none());
}

#[tokio::test]
async fn selecting_local_clears_remote_address_tunnel_and_tls_pin() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, _) = local();
    let root = app.library.as_ref().unwrap().root().to_owned();
    app.connections.config.mode = connections::Mode::Remote;
    app.connections.config.url = "https://remote.invalid".into();
    app.connections.config.ssh.host = "old.invalid".into();
    app.connections.config.ssh.user = "fixture".into();
    app.connections.config.tls_ca = "old-trust.pem".into();
    app.connections
        .choose_chat_owner(&root, None, &remote::Route::Local)
        .unwrap();
    assert_eq!(app.connections.config.mode, connections::Mode::Local);
    assert!(app.connections.config.url.is_empty());
    assert!(app.connections.config.ssh.host.is_empty());
    assert!(app.connections.config.ssh.user.is_empty());
    assert!(app.connections.config.tls_ca.is_empty());
}

#[tokio::test]
async fn unsaved_gateways_only_appear_while_their_exact_connection_is_selected() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, _) = local();
    let conn = saved(&mut app, "http://127.0.0.1:1", "Office");
    let root = app.library.as_ref().unwrap().root().to_owned();
    app.connections.config.registry.gateways.clear();
    assert!(Owner::remote(&app, &root, &conn).is_none());
    app.chat.connection = Some(conn.clone());
    let owner = Owner::remote(&app, &root, &conn).unwrap();
    assert_eq!(owner.label, "Selected gateway");
    assert!(owner.selected(&app));
    app.chat.connection = None;
    assert!(Owner::remote(&app, &root, &conn).is_none());
}

#[tokio::test]
async fn an_attachment_in_flight_blocks_opening_another_chat() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, row) = local();
    let owner = local_list(&mut app, vec![row.clone()]);
    app.draft_files.pending = 1;
    let _ = app.machine_event(Event::Open(owner.clone(), row.id.clone()));
    assert!(app.show_machine_chats());
    app.draft_files.pending = 0;
    let _ = app.machine_event(Event::Open(owner, row.id.clone()));
    assert!(!app.show_machine_chats());
    assert_eq!(app.current.as_ref().unwrap().id, row.id);
}

#[tokio::test]
async fn local_machine_lists_and_reopens_exclude_roster_and_legacy_bot_chats() {
    if !in_isolated_profile() {
        return;
    }
    let (_, mut row) = local();
    assert!(personal_chat(&row));
    row.roster_audience = Some(mercury_library::RosterAudience::Group {
        group_id: "group".into(),
    });
    assert!(!personal_chat(&row));
    row.roster_audience = None;
    row.bot = Some("fixture".into());
    assert!(!personal_chat(&row));
}

#[tokio::test]
async fn a_host_scoped_socket_only_accepts_its_selected_profile() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, _) = local();
    let root = app.library.as_ref().unwrap().root().to_owned();
    let origin = "http://127.0.0.1:1";
    crate::gateway_oauth::save_stock_fixture_login(&root, origin);
    let route = remote::Route::remote(&root, origin, "")
        .unwrap()
        .for_stock_profile("studio")
        .unwrap();
    let conn = app.pooled_gateway(root.clone(), route);
    app.chat.connection = Some(conn.clone());
    app.chat.tasks.clear();
    let owner = Owner::remote(&app, &root, &conn).unwrap();
    assert!(conn.is_stock());
    assert_eq!(owner.profile, "studio");
    let listing = |name: &str| owner.remote_rows(&conn, json!({"profile_name":name,"sessions":[]}));
    assert!(listing("studio").is_ok());
    assert!(listing("default").is_err());
}
