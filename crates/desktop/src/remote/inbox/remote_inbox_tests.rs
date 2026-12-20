use super::*;
use crate::{Mercury, connections, remote};
use chrono::Utc;
use iced::futures::StreamExt;
use mercury_engine::{Config, cron::{Draft, Store}};

async fn drive(inbox: &mut Inbox, conn: &Arc<Connection>, action: Action) {
    let task = inbox.update(Some(conn.clone()), action);
    let mut actions = iced_runtime::task::into_stream(task).unwrap();
    while let Some(event) = actions.next().await {
        if let iced_runtime::Action::Output(value) = event {
            let _ = inbox.update(Some(conn.clone()), value);
        }
    }
    assert!(inbox.error.is_none(), "{:?}", inbox.error);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_inbox_two_clients_follow_the_exact_old_run_and_keep_one_read_item() {
    if !crate::interaction_tests::in_isolated_profile() { return; }
    let (mut app, _boot) = Mercury::new();
    let local = app.library.as_ref().unwrap().root().to_path_buf();
    let host = tempfile::tempdir().unwrap();
    let library = mercury_library::Library::open(host.path()).unwrap();
    let result = library.create_session(None, Some("Result")).unwrap();
    let source = library.create_session(None, Some("Source")).unwrap();
    let item = {
        let store = Store::open_gateway(host.path()).unwrap();
        let start = Utc::now();
        let job = store.create(Draft { name: "Remote daily".into(), prompt: "hello".into(),
            paused: true, deliver: "inbox".into(), ..Draft::default() }, start).unwrap();
        let mut first = None;
        for n in 0..=INBOX_LIST_LIMIT {
            let at = start + chrono::Duration::seconds(n as i64);
            let claim = store.claim_gateway_now(&job.id, &format!("run-{n}"), at).unwrap();
            if n == 0 {
                store.bind_gateway_session(&claim.run.id, &result.id).unwrap();
                store.bind_gateway_routine(&claim.run.id, &source.id).unwrap();
            }
            store.begin(&claim, at).unwrap();
            let item = store.finish_gateway_inbox(&claim, format!("Report {n}"), at).unwrap();
            first.get_or_insert(item);
        }
        first.unwrap()
    };
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "remote".into(), api_key: String::new(), ..Default::default() };
    let gateway = mercury_gateway::Gateway::start(mercury_gateway::GatewayConfig::new(host.path(), config.clone())).await.unwrap();
    let url = gateway.http_url();
    connections::save_test_token(&local, &url, gateway.token()).unwrap();
    let client = || Connection::new(local.clone(), remote::Route::remote(&local, &url, "").unwrap(), config.clone());
    let a = client();
    let b = client();
    let mut inbox = Inbox::default();
    drive(&mut inbox, &a, Action::Refresh).await;
    assert_eq!(inbox.page.items.len(), INBOX_LIST_LIMIT);
    let more = Action::More(inbox.request);
    drive(&mut inbox, &a, more).await;
    assert!(inbox.page.items.iter().any(|i| i.id == item.id && i.unread));
    let read = Action::Read(inbox.request, item.id.clone());
    drive(&mut inbox, &a, read).await;
    let run = Action::Run(inbox.request);
    drive(&mut inbox, &a, run).await;
    assert_eq!(inbox.run.as_ref().unwrap()["run_id"], item.run_id);
    let token = inbox.request;
    app.connections.config.mode = connections::Mode::Remote;
    app.connections.config.url = url.clone();
    app.chat.connection = Some(a.clone());
    app.scheduled.remote = inbox;
    for id in [&result.id, &source.id] {
        let _ = app.inbox_action(Action::Chat(token, id.clone()));
        let opened = app.current.as_ref().unwrap();
        assert_eq!(&opened.id, id);
        assert!(opened.directory.starts_with(local.join("gateway-views")));
        assert!(app.library.as_ref().unwrap().session(id).is_err());
    }
    let mut other = Inbox::default();
    for conn in [&b, &client()] {
        drive(&mut other, conn, Action::Refresh).await;
        let more = Action::More(other.request);
        drive(&mut other, conn, more).await;
        let read = Action::Read(other.request, item.id.clone());
        drive(&mut other, conn, read).await;
        assert_eq!(other.page.items.len(), INBOX_LIST_LIMIT + 1);
        assert!(!other.item().unwrap().unread);
    }
    drive(&mut app.scheduled.remote, &a, Action::Refresh).await;
    assert!(!app.scheduled.remote.item().unwrap().unread);
    assert_eq!(app.scheduled.remote.page.unread_count, INBOX_LIST_LIMIT);
    let _ = app.scheduled.remote.update(Some(a), Action::Loaded(token, Ok(InboxPage::default())));
    assert_eq!(app.scheduled.remote.page.items.len(), INBOX_LIST_LIMIT + 1);
}

#[test]
fn remote_inbox_missing_connection_clears_rows_and_never_uses_a_local_store() {
    let mut inbox = Inbox::default();
    inbox.page.total_count = 27;
    let _ = inbox.update(None, Action::Refresh);
    assert!(inbox.error.is_some());
    assert_eq!(inbox.page.total_count, 0);
    assert!(!inbox.chat(inbox.request, "local"));
}
