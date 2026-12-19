use super::*;
use crate::{profile_settings, slash, statusbar};
use mercury_engine::settings::ProfileSettings;

fn info(sid: &str, value: &str, editable: bool) -> Value {
    json!({"profile_id":"remote-42","profile_name":"default","stored_session_id":sid,
        "replay_epoch":"buffer-a","approval_mode":value,"approval_mode_editable":editable})
}

fn select(app: &mut Mercury, conn: &Arc<remote::Connection>, sid: &str, value: Value) {
    app.connections.config.mode = connections::Mode::Remote;
    app.connections.config.url = conn.route.auth_origin().unwrap().to_owned();
    app.run_id = app.run_id.wrapping_add(1);
    app.chat.mark_unready();
    app.chat.connection = Some(conn.clone());
    app.chat.sid = Some(sid.to_owned());
    app.chat.ready = true;
    let _ = app.gateway_update(remote::Update::snapshot(json!({
        "messages":[], "session_id":sid, "stored_session_id":sid, "running":false, "info":value,
    })));
    assert!(app.chat.ready && conn.is_open());
    assert!(Arc::ptr_eq(&app.chat.connection().unwrap(), conn));
    app.chat.tasks.clear();
}

fn apply(app: &mut Mercury, messages: Vec<Message>) -> Task<Message> {
    assert_eq!(messages.len(), 1);
    app.update_inner(messages.into_iter().next().unwrap())
}

#[tokio::test]
async fn the_selected_owner_gets_the_change_and_reports_the_effective_mode() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, row) = local();
    let root = app.library.as_ref().unwrap().root().to_owned();
    let mut remote = Fixture::new().await;
    let conn = saved(&mut app, &remote.addr, "Office");
    conn.connect().await.unwrap();
    app.chat = crate::chat_view::View::default();
    app.current = None;
    let _ = app.update_inner(Message::Statusbar(statusbar::Action::SetApproval("manual")));
    assert_eq!(app.approval_label(), "Manual");
    crate::i18n::activate(Some(crate::i18n::Language::Simplified));
    assert_eq!(app.approval_label(), "手动");
    crate::i18n::activate(Some(crate::i18n::Language::Traditional));
    assert_eq!(app.approval_label(), "手動");
    crate::i18n::activate(None);
    // A connection can be selected before the new session has attached.
    app.connections.config.mode = connections::Mode::Remote;
    assert_eq!(app.approval_mode(), "unknown");
    app.connections.config.mode = connections::Mode::Local;
    app.chat.sid = Some(row.id.clone());
    assert_eq!(app.approval_mode(), "unknown");
    app.chat.sid = None;
    assert_eq!(app.approval_label(), "Manual");
    assert!(
        app.banner
            .as_ref()
            .is_some_and(|banner| banner.text.contains("Approval mode: manual"))
    );
    assert_eq!(
        ProfileSettings::load(&root).unwrap().approval_mode,
        "manual"
    );
    select(&mut app, &conn, &row.id, info(&row.id, "off", true));
    assert_eq!(app.approval_label(), "Off");
    let _ = slash::run(&mut app, "/status").unwrap();
    assert!(app.banner.as_ref().unwrap().text.contains("approvals off"));
    let run = tokio::spawn(outputs(slash::run(&mut app, "/yolo").unwrap()));
    let (params, write) = remote.next("config.set").await;
    assert_eq!(params, json!({"key":"approval_mode","value":"smart"}));
    assert_eq!(app.approval_label(), "Off");
    assert!(app.approval_unavailable().is_some());
    assert!(outputs(app.change_approval("off")).await.is_empty());
    write.send(params).unwrap();
    let refresh = tokio::spawn(outputs(apply(&mut app, run.await.unwrap())));
    let (params, read) = remote.next("session.info").await;
    assert_eq!(params, json!({"session_id":row.id}));
    // A running turn can retain its previous policy after a settings edit.
    app.running = true;
    read.send(info(&row.id, "off", true)).unwrap();
    finish(&mut app, refresh).await;
    assert_eq!(app.approval_mode(), "off");
    assert!(app.approval_unavailable().is_some());
    app.running = false;
    let read = tokio::spawn(outputs(slash::run(&mut app, "/approvals").unwrap()));
    remote
        .next("session.info")
        .await
        .1
        .send(info(&row.id, "smart", true))
        .unwrap();
    finish(&mut app, read).await;
    assert_eq!(app.approval_label(), "Smart");
    assert_eq!(app.profile_settings.saved.approval_mode, "manual");
    assert_eq!(
        ProfileSettings::load(&root).unwrap().approval_mode,
        "manual"
    );
    app.banner = None;
    let task = profile_settings::update(&mut app, profile_settings::Action::Approval("off"));
    assert_eq!(task.units(), 0);
    assert!(app.banner.is_none());
    assert_eq!(app.approval_mode(), "smart");
    assert_eq!(ProfileSettings::load(&root).unwrap().approval_mode, "off");
    assert!(remote.incoming.try_recv().is_err());
    conn.close();
}

#[tokio::test]
async fn offline_unsupported_and_read_only_owners_never_edit_the_local_mode() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, row) = local();
    let root = app.library.as_ref().unwrap().root().to_owned();
    let mut remote = Fixture::new().await;
    let conn = saved(&mut app, &remote.addr, "Office");
    conn.connect().await.unwrap();
    select(&mut app, &conn, &row.id, info(&row.id, "manual", false));
    assert_eq!(app.approval_label(), "Manual");
    assert!(
        outputs(slash::run(&mut app, "/approvals off").unwrap())
            .await
            .is_empty()
    );
    assert!(app.banner.as_ref().unwrap().error);
    assert!(remote.incoming.try_recv().is_err());
    let refresh = tokio::spawn(outputs(app.refresh_approval(true)));
    remote
        .next("session.info")
        .await
        .1
        .send(json!({"error":{"code":-32601,"message":"unsupported"}}))
        .unwrap();
    finish(&mut app, refresh).await;
    assert_eq!(app.approval_label(), "Unknown");
    assert!(
        outputs(slash::run(&mut app, "/yolo").unwrap())
            .await
            .is_empty()
    );
    select(
        &mut app,
        &conn,
        &row.id,
        info(&row.id, "unrecognized", true),
    );
    assert_eq!(app.approval_mode(), "unknown");
    assert!(app.approval_unavailable().is_some());
    select(&mut app, &conn, &row.id, json!({"approval_mode":"manual"}));
    assert!(app.approval_unavailable().is_some());
    select(&mut app, &conn, &row.id, info(&row.id, "manual", true));
    let _ = app.gateway_update(remote::Update::Offline("Disconnected".into()));
    assert_eq!(app.approval_label(), "Unknown");
    assert!(outputs(app.change_approval("off")).await.is_empty());
    assert_eq!(ProfileSettings::load(&root).unwrap().approval_mode, "smart");
    assert!(remote.incoming.try_recv().is_err());
    conn.close();
}

#[tokio::test]
async fn neither_a_late_read_nor_a_write_can_cross_session_or_connection_changes() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, row) = local();
    let mut first = Fixture::new().await;
    let mut other = Fixture::new().await;
    let conn = saved(&mut app, &first.addr, "Office");
    let next = saved(&mut app, &other.addr, "Travel");
    conn.connect().await.unwrap();
    next.connect().await.unwrap();
    select(&mut app, &conn, &row.id, info(&row.id, "off", true));
    let read = tokio::spawn(outputs(app.refresh_approval(true)));
    let read_reply = first.next("session.info").await.1;
    select(&mut app, &conn, "sibling", info("sibling", "manual", true));
    read_reply.send(info(&row.id, "smart", true)).unwrap();
    finish(&mut app, read).await;
    assert_eq!(app.approval_mode(), "manual");
    let write = tokio::spawn(outputs(app.change_approval("off")));
    let (params, reply) = first.next("config.set").await;
    reply.send(params).unwrap();
    let already_queued = write.await.unwrap();
    select(&mut app, &next, "sibling", info("sibling", "smart", true));
    let task = apply(&mut app, already_queued);
    assert!(outputs(task).await.is_empty());
    assert_eq!(app.approval_mode(), "smart");
    let read = tokio::spawn(outputs(app.refresh_approval(false)));
    let reply = other.next("session.info").await.1;
    reply.send(info("sibling", "off", true)).unwrap();
    let queued = read.await.unwrap();
    let _ = app.gateway_update(remote::Update::Offline("Disconnected".into()));
    let _ = app.gateway_update(remote::Update::snapshot(json!({
        "messages":[], "running":false, "stored_session_id":"sibling",
        "info":info("sibling","manual",false)
    })));
    let _ = apply(&mut app, queued);
    assert_eq!(app.approval_mode(), "manual");
    assert!(app.approval_unavailable().is_some());
    assert!(other.incoming.try_recv().is_err());
    assert!(first.incoming.try_recv().is_err());
    conn.close();
    next.close();
}

#[tokio::test]
async fn the_status_bar_and_composer_require_a_connected_owner_to_report_the_policy() {
    use crate::interaction_tests::{click_label, element_texts};

    if !in_isolated_profile() {
        return;
    }
    let (mut app, row) = local();
    let mut remote = Fixture::new().await;
    let conn = saved(&mut app, &remote.addr, "Office");
    conn.connect().await.unwrap();
    select(&mut app, &conn, &row.id, info(&row.id, "manual", true));
    let check = |app: &Mercury, expected: &str| {
        let composer = app.portal_composer(iced::widget::Space::new().into(), false, false);
        assert!(
            element_texts(composer)
                .iter()
                .any(|label| label == expected)
        );
        assert!(
            element_texts(app.statusbar())
                .iter()
                .any(|label| label == expected)
        );
    };
    check(&app, "Manual");
    assert!(!app.approval_highlighted());
    let click = click_label(app.statusbar(), "Manual");
    assert!(matches!(
        click.as_slice(),
        [Message::Statusbar(statusbar::Action::Approval)]
    ));
    let refresh = tokio::spawn(outputs(apply(&mut app, click)));
    assert!(app.approval_highlighted());
    remote
        .next("session.info")
        .await
        .1
        .send(info(&row.id, "off", true))
        .unwrap();
    finish(&mut app, refresh).await;
    check(&app, "Off");
    assert!(app.approval_highlighted());
    let _ = app.update_inner(Message::Statusbar(statusbar::Action::Close));
    assert!(app.approval_highlighted());
    app.chat.ready = false;
    check(&app, "Unknown");
    assert!(!app.approval_highlighted());
    assert!(outputs(app.refresh_approval(false)).await.is_empty());
    app.chat.ready = true;
    conn.close();
    check(&app, "Unknown");
    assert!(outputs(app.refresh_approval(false)).await.is_empty());
    assert!(remote.incoming.try_recv().is_err());
}

#[tokio::test]
async fn editing_requires_a_complete_owner_identity_and_an_idle_turn() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, row) = local();
    let mut remote = Fixture::new().await;
    let conn = saved(&mut app, &remote.addr, "Office");
    conn.connect().await.unwrap();
    for missing in ["profile_id", "replay_epoch", "approval_mode_editable"] {
        let mut value = info(&row.id, "manual", true);
        value[missing] = json!("");
        select(&mut app, &conn, &row.id, value);
        assert_eq!(app.approval_mode(), "manual");
        assert!(app.approval_unavailable().is_some(), "{missing}");
    }
    select(&mut app, &conn, &row.id, info(&row.id, "manual", true));
    assert!(app.approval_unavailable().is_none());
    assert!(outputs(app.change_approval("invalid")).await.is_empty());
    for (running, submitting, stopping) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        app.running = running;
        app.chat.submitting = submitting;
        app.stopping = stopping;
        assert!(app.approval_unavailable().is_some());
        assert!(outputs(app.change_approval("smart")).await.is_empty());
    }
    assert!(remote.incoming.try_recv().is_err());
    conn.close();
}

#[tokio::test]
async fn snapshots_and_reads_must_agree_on_the_session_profile_and_replay_epoch() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, row) = local();
    let mut remote = Fixture::new().await;
    let conn = saved(&mut app, &remote.addr, "Office");
    conn.connect().await.unwrap();
    let sid = row.id.as_str();
    let original = info(sid, "manual", true);
    select(&mut app, &conn, sid, original.clone());
    for (outer, inner) in [(sid, "other"), ("other", sid)] {
        app.chat.approval.snapshot(
            Some(sid),
            &json!({
                "stored_session_id":outer, "info":info(inner, "off", true)
            }),
        );
        assert_eq!(app.approval_mode(), "unknown");
    }
    for field in ["profile_id", "replay_epoch", "stored_session_id"] {
        select(&mut app, &conn, sid, original.clone());
        let loading = tokio::spawn(outputs(app.refresh_approval(false)));
        let mut value = info(sid, "off", true);
        value[field] = json!("other");
        remote.next("session.info").await.1.send(value).unwrap();
        finish(&mut app, loading).await;
        assert_eq!(app.approval_mode(), "unknown", "{field}");
    }
    conn.close();
}

#[tokio::test]
async fn a_new_snapshot_supersedes_a_read_but_an_outstanding_write_needs_confirmation() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, row) = local();
    let mut remote = Fixture::new().await;
    let conn = saved(&mut app, &remote.addr, "Office");
    conn.connect().await.unwrap();
    let sid = row.id.as_str();
    select(&mut app, &conn, sid, info(sid, "manual", true));
    let next = json!({"stored_session_id":sid, "info":info(sid, "smart", true)});
    let read = tokio::spawn(outputs(app.refresh_approval(false)));
    remote
        .next("session.info")
        .await
        .1
        .send(info(sid, "off", true))
        .unwrap();
    let queued = read.await.unwrap();
    app.chat.approval.snapshot(Some(sid), &next);
    let _ = apply(&mut app, queued);
    assert_eq!(app.approval_mode(), "smart");
    assert!(app.approval_unavailable().is_none());

    for invalid in [
        json!({"key":"other","value":"off"}),
        json!({"key":"approval_mode","value":"manual"}),
    ] {
        let change = tokio::spawn(outputs(app.change_approval("off")));
        let reply = remote.next("config.set").await.1;
        app.chat.approval.snapshot(Some(sid), &next);
        assert!(app.approval_unavailable().unwrap().contains("Waiting"));
        reply.send(invalid).unwrap();
        let task = apply(&mut app, change.await.unwrap());
        assert!(app.banner.as_ref().unwrap().error);
        let reread = tokio::spawn(outputs(task));
        remote
            .next("session.info")
            .await
            .1
            .send(info(sid, "manual", true))
            .unwrap();
        finish(&mut app, reread).await;
        assert_eq!(app.approval_mode(), "manual");
        assert!(app.banner.as_ref().unwrap().error);
    }
    conn.close();
}

#[tokio::test]
async fn a_late_policy_reply_cannot_cross_a_changed_session_or_detached_view() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, row) = local();
    let mut remote = Fixture::new().await;
    let conn = saved(&mut app, &remote.addr, "Office");
    conn.connect().await.unwrap();
    for change in ["session", "epoch", "unready", "connection"] {
        select(&mut app, &conn, &row.id, info(&row.id, "manual", true));
        let read = tokio::spawn(outputs(app.refresh_approval(false)));
        remote
            .next("session.info")
            .await
            .1
            .send(info(&row.id, "smart", true))
            .unwrap();
        let queued = read.await.unwrap();
        match change {
            "session" => app.chat.sid = Some("sibling".into()),
            "epoch" => app.run_id = app.run_id.wrapping_add(1),
            "connection" => app.chat.connection = None,
            _ => app.chat.ready = false,
        }
        let _ = apply(&mut app, queued);
        app.chat.connection = Some(conn.clone());
        app.chat.ready = true;
        app.chat.sid = Some(row.id.clone());
        assert_eq!(app.approval_mode(), "manual", "{change}");
    }
    let detach = tokio_util::sync::CancellationToken::new();
    app.chat.detach = Some(detach.clone());
    app.reset_gateway_connection();
    assert!(detach.is_cancelled());
    assert!(!app.chat.ready && app.chat.connection.is_none());
    assert_eq!(app.approval_mode(), "unknown");
    conn.close();
}

#[tokio::test]
async fn a_pending_read_is_unique_and_dropping_the_owner_retires_even_an_unpolled_task() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, row) = local();
    let mut remote = Fixture::new().await;
    let conn = saved(&mut app, &remote.addr, "Office");
    conn.connect().await.unwrap();
    select(&mut app, &conn, &row.id, info(&row.id, "manual", true));

    let first = app.refresh_approval(false);
    assert_ne!(first.units(), 0);
    assert_eq!(app.refresh_approval(false).units(), 0);

    // A view can disappear between scheduling its read and polling the task.
    app.chat.approval = Default::default();
    let messages = tokio::select! {
        result = outputs(first) => result,
        _ = remote.incoming.recv() => panic!("a retired read reached the gateway"),
    };
    assert!(remote.incoming.try_recv().is_err());
    let _ = apply(&mut app, messages);
    assert_eq!(app.approval_mode(), "unknown");
    conn.close();
}

#[tokio::test]
async fn a_snapshot_revoking_edits_or_losing_policy_retires_a_queued_write() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, row) = local();
    let mut remote = Fixture::new().await;
    let conn = saved(&mut app, &remote.addr, "Office");
    conn.connect().await.unwrap();
    let sid = row.id.as_str();
    let mut missing = info(sid, "manual", true);
    missing.as_object_mut().unwrap().remove("approval_mode");
    for (next, expected) in [
        (info(sid, "manual", false), "manual"),
        (info(sid, "future", true), "unknown"),
        (missing, "unknown"),
    ] {
        select(&mut app, &conn, sid, info(sid, "manual", true));
        let write = app.change_approval("off");
        assert_ne!(write.units(), 0);
        app.chat
            .approval
            .snapshot(Some(sid), &json!({"stored_session_id":sid, "info":next}));
        assert!(!app.approval_unavailable().unwrap().contains("Waiting"));
        let messages = tokio::select! {
            result = outputs(write) => result,
            _ = remote.incoming.recv() => panic!("a retired write reached the gateway"),
        };
        assert!(remote.incoming.try_recv().is_err());
        let _ = apply(&mut app, messages);
        assert_eq!(app.approval_mode(), expected);
        assert_eq!(app.change_approval("off").units(), 0);
    }
    conn.close();
}
