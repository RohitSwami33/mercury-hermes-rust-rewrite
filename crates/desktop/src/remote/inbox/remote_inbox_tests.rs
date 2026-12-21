use super::*;
use crate::{Mercury, connections, remote};
use crate::interaction_tests::in_isolated_profile;
use chrono::Utc;
use iced::futures::StreamExt;
use mercury_engine::{Config, cron::{Draft, Store}};

fn result() -> InboxItem {
    InboxItem {
        id: "item".into(), job_id: "daily".into(), run_id: "run".into(), job_name: "Remote daily".into(),
        session_id: Some("result".into()), routine_session_id: Some("source".into()),
        delivered_at: "2026-12-01T10:05:00Z".into(), preview: "Report preview".into(),
        output: "Report body".into(), unread: true, read_at: None,
    }
}

fn page() -> InboxPage {
    InboxPage { items: vec![result()], total_count: 2, unread_count: 1, next_offset: Some(1), offset: 0 }
}

#[test]
fn remote_inbox_rejects_mismatched_reads_pages_and_runs() {
    assert!(read_confirmed(&json!({"id":"item","unread":false}), "item"));
    assert!(!read_confirmed(&json!({"id":"other","unread":false}), "item"));
    assert!(!read_confirmed(&json!({"id":"item","unread":true}), "item"));
    assert!(!read_confirmed(&json!({"id":"item"}), "item"));

    let mut rows = page();
    for (offset, next_offset) in [(0, Some(2)), (1, Some(0)), (1, Some(1))] {
        assert!(append_page(&mut rows, InboxPage { offset, next_offset, ..page() }, 1).is_err());
        assert_eq!(rows, page());
    }
    append_page(&mut rows, InboxPage { offset: 1, next_offset: Some(2), ..page() }, 1).unwrap();
    assert_eq!(rows.items, [result()], "a shifted row appears once");
    assert_eq!(rows.next_offset, Some(2));

    let mut reply = json!({"run":{"job_id":"other","run_id":"run"},
                           "runs":[{"job_id":"daily","run_id":"older"}]});
    assert!(exact_run(&reply, &result()).is_err());
    let matching = json!({"job_id":"daily","run_id":"run","status":"completed"});
    reply["runs"].as_array_mut().unwrap().push(matching.clone());
    assert_eq!(exact_run(&reply, &result()).unwrap(), matching);
}

pub(crate) const URL: &str = "http://127.0.0.1:1";

pub(crate) fn connected(app: &mut Mercury) -> Arc<Connection> {
    let root = app.library.as_ref().unwrap().root().to_owned();
    connections::save_test_token(&root, URL, "fixture").unwrap();
    app.connections.config.mode = connections::Mode::Remote;
    app.connections.config.url = URL.into();
    let conn = Connection::new(root.clone(), remote::Route::selected(&root, &app.connections).unwrap(), Config::default());
    app.chat.connection = Some(conn.clone());
    conn
}

pub(crate) fn selected(conn: &Arc<Connection>) -> Inbox {
    Inbox { owner: Some(conn.clone()), request: 7, page: page(), selected: Some("item".into()), ..Inbox::default() }
}

#[tokio::test]
async fn remote_inbox_rejects_stale_controls_busy_clicks_and_results_after_reconnect() {
    if !in_isolated_profile() { return; }
    let (mut app, _boot) = Mercury::new();
    let conn = connected(&mut app);
    let mut inbox = selected(&conn);
    let token = inbox.request;
    for (busy, request) in [(false, token - 1), (true, token)] {
        inbox.busy = busy;
        for action in [Action::More(request), Action::Read(request, "item".into()), Action::Run(request)] {
            assert!(iced_runtime::task::into_stream(inbox.update(Some(conn.clone()), action)).is_none());
            assert_eq!(inbox.request, token);
        }
    }
    inbox.busy = false;
    let _ = inbox.update(Some(conn.clone()), Action::Read(token, "absent".into()));
    assert_eq!(inbox.request, token);
    assert_eq!(inbox.item().unwrap().id, "item");
    let _ = inbox.update(Some(conn.clone()), Action::Run(token));
    assert!(inbox.busy);
    let _ = inbox.update(Some(conn.clone()), Action::Details(token, Err("late".into())));
    assert!(inbox.busy && inbox.run_error.is_none());
    let new_conn = connected(&mut app);
    assert!(!inbox.matches(&new_conn));
    let _ = inbox.update(Some(new_conn.clone()), Action::Refresh);
    let previous = inbox.request;
    assert!(inbox.matches(&new_conn) && inbox.page.items.is_empty());
    let _ = inbox.update(Some(conn.clone()), Action::Refresh);
    assert_ne!(inbox.request, previous);
    let _ = inbox.update(Some(conn), Action::Loaded(previous, Ok(page())));
    assert!(inbox.busy && inbox.page.items.is_empty());
}

#[tokio::test]
async fn remote_inbox_does_not_use_the_default_store_for_a_named_stock_profile() {
    let root = tempfile::tempdir().unwrap();
    let route = remote::Route::Remote {
        profile: Some("worker".into()), origin: URL.into(), stock_base: Some(URL.into()),
        token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
    };
    for route in [route, remote::Route::Local] {
        let conn = Connection::new(root.path().to_owned(), route, Config::default());
        for action in [Action::Refresh, Action::Read(7, "item".into()), Action::Run(7)] {
            let mut inbox = selected(&conn);
            let task = inbox.update(Some(conn.clone()), action);
            assert!(iced_runtime::task::into_stream(task).is_none());
            assert!(inbox.error.is_some() && inbox.page.items.is_empty());
        }
    }
}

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
    let folder = host.path().join("reports");
    std::fs::create_dir(&folder).unwrap();
    let project = library.create_project(&folder, Some("Reports"), false).unwrap();
    let result = library.create_session(Some(&project.id), Some("Result")).unwrap();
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
    let shifted = fetch(a.clone(), INBOX_LIST_LIMIT, None, Some(item.id.clone())).await.unwrap();
    assert!(shifted.items.iter().any(|i| i.id == item.id));
    let script = inbox.page.items.iter().rev().find(|i| i.session_id.is_none()).unwrap().clone();
    let old = fetch_run(a.clone(), script.clone()).await.unwrap();
    assert_eq!(old["run_id"], script.run_id);
    let read = Action::Read(inbox.request, item.id.clone());
    drive(&mut inbox, &a, read).await;
    let run = Action::Run(inbox.request);
    drive(&mut inbox, &a, run).await;
    assert_eq!(inbox.run.as_ref().unwrap()["run_id"], item.run_id);
    let token = inbox.request;
    inbox.start_lookup();
    assert!(!inbox.chat(token, &result.id));
    app.connections.config.mode = connections::Mode::Remote;
    app.connections.config.url = url.clone();
    app.chat.connection = Some(a.clone());
    app.scheduled.remote = inbox;
    app.chat.remote_projects.clear();
    app.chat.scopes_available = false;
    let mut window = crate::interaction_tests::Window::from_app(app);
    for id in [&result.id, &source.id] {
        window.app.screen = crate::Screen::Cron;
        let latest = window.app.scheduled.remote.request;
        window.dispatch(crate::Message::Scheduled(crate::scheduled::Action::Remote(Action::Chat(latest, id.clone()))));
        window.until(|app| app.chat.ready && app.current.as_ref().is_some_and(|s| &s.id == id)).await;
        let app = &window.app;
        let expected = (id == &result.id).then_some(&project.id);
        assert_eq!(app.chat.scope.as_ref(), expected);
        let opened = app.current.as_ref().unwrap();
        assert_eq!(&opened.id, id);
        assert!(opened.directory.starts_with(local.join("gateway-views")));
        assert!(app.library.as_ref().unwrap().session(id).is_err());
    }
    let app = &mut window.app;
    let screen = app.screen;
    let _ = app.update(crate::Message::Cron(crate::CronUi::Manage("local".into())));
    assert_eq!(app.screen, screen);
    let mut other = Inbox::default();
    for conn in [&b, &client()] {
        drive(&mut other, conn, Action::Refresh).await;
        let more = Action::More(other.request);
        drive(&mut other, conn, more).await;
        assert!(other.page.items.iter().any(|i| i.id == item.id && !i.unread));
        assert_eq!(other.page.unread_count, INBOX_LIST_LIMIT);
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
