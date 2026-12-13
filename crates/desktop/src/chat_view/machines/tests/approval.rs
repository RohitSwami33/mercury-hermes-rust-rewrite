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
    let _ = app.gateway_update(remote::Update::Snapshot(json!({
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
    let _ = app.update_inner(Message::ProfileSetting(profile_settings::Action::Approval(
        "off",
    )));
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
    let _ = app.gateway_update(remote::Update::Snapshot(json!({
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
