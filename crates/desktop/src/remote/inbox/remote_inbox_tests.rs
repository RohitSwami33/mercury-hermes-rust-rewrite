use super::*;
use crate::{CronUi, Mercury, Message, Screen, connections, remote, scheduled};
use crate::interaction_tests::{click_label, element_texts, in_isolated_profile};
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

const URL: &str = "http://127.0.0.1:1";

fn connected(app: &mut Mercury) -> Arc<Connection> {
    let root = app.library.as_ref().unwrap().root().to_owned();
    connections::save_test_token(&root, URL, "fixture").unwrap();
    app.connections.config.mode = connections::Mode::Remote;
    app.connections.config.url = URL.into();
    let conn = Connection::new(root.clone(), remote::Route::selected(&root, &app.connections).unwrap(), Config::default());
    app.chat.connection = Some(conn.clone());
    conn
}

fn selected(conn: &Arc<Connection>) -> Inbox {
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

#[tokio::test]
async fn remote_inbox_rows_and_details_belong_to_the_active_connection_in_both_shells() {
    if !in_isolated_profile() { return; }
    let (mut app, _boot) = Mercury::new();
    let _ = app.update(Message::Onboarding(crate::onboarding::Action::Close));
    let conn = connected(&mut app);
    let _ = app.update(Message::Navigate(Screen::Cron));
    assert!(app.scheduled.remote.busy && app.scheduled.remote.matches(&conn));
    app.scheduled.remote = selected(&conn);
    let other = "http://127.0.0.1:2";
    connections::save_test_token(app.library.as_ref().unwrap().root(), other, "other").unwrap();
    for artwork in [None, Some(crate::shell_art::Artwork::Ascend)] {
        app.artwork = artwork;
        let labels = element_texts(app.view());
        for text in ["Report preview", "Report body", "Show run"] {
            assert_eq!(labels.iter().filter(|s| *s == text).count(), 1, "{text}");
        }
        app.connections.config.url = other.into();
        let labels = element_texts(app.view());
        assert!(labels.iter().any(|s| s == "Remote Inbox unavailable"));
        assert!(!labels.iter().any(|s| s == "Report preview" || s == "Report body"));
        app.connections.config.url = URL.into();
    }
    let inbox = &mut app.scheduled.remote;
    for busy in [false, true] {
        inbox.busy = busy;
        let click = |label| click_label(inbox.list(true).map(|a| Message::Scheduled(scheduled::Action::Remote(a))), label);
        let row = click("Report preview");
        let more = click("Load older results");
        assert_eq!(row.iter().any(|m| matches!(m, Message::Scheduled(scheduled::Action::Remote(Action::Read(7, id))) if id == "item")), !busy);
        assert_eq!(more.iter().any(|m| matches!(m, Message::Scheduled(scheduled::Action::Remote(Action::More(7))))), !busy);
    }
    inbox.busy = false;
    inbox.error = Some("No connection".into());
    let labels = element_texts(app.view());
    assert!(labels.iter().any(|s| s == "No connection"));
    assert!(!labels.iter().any(|s| s == "Report body"));
    app.screen = Screen::CommandCenter;
    assert!(element_texts(app.view()).iter().any(|s| s == "Command Center"));
}

#[tokio::test]
async fn remote_inbox_only_opens_the_selected_chat_on_a_current_lookup() {
    if !in_isolated_profile() { return; }
    let (mut app, _boot) = Mercury::new();
    let conn = connected(&mut app);
    app.scheduled.remote = selected(&conn);
    let epoch = app.run_id;
    let lookup = |generation| Action::Located(7, generation, "result".into(), Err("lookup refused".into()));
    app.screen = Screen::Chat;
    app.banner = None;
    let _ = app.inbox_action(lookup(epoch));
    assert!(app.banner.is_none());
    app.screen = Screen::Cron;
    let _ = app.inbox_action(lookup(epoch.wrapping_add(1)));
    assert!(app.banner.is_none());
    let _ = app.inbox_action(Action::Chat(7, "unrelated".into()));
    assert_eq!(app.scheduled.remote.request, 7);
    app.draft_files.pending = 1;
    let _ = app.inbox_action(Action::Chat(7, "result".into()));
    assert_eq!(app.scheduled.remote.request, 7);
    assert!(app.banner.take().unwrap().text.contains("attachment"));
    app.draft_files.pending = 0;
    let _ = app.inbox_action(lookup(epoch));
    assert_eq!(app.banner.take().unwrap().text, "lookup refused");

    let mut rows = json!({"audience_available":true,"project_scope_available":true,
        "sessions":[{"id":"result","project_id":"reports","audience":{"kind":"general"}}]});
    app.open_inbox_chat(&conn, "result", &rows);
    assert_eq!(app.screen, Screen::Cron);
    assert_eq!(app.banner.take().unwrap().text, "Routine chat unavailable");
    rows["sessions"][0]["audience"] = json!({"kind":"project","project_id":"reports"});
    app.chat.remote_projects = vec![("reports".into(), "Daily reports".into())];
    app.open_inbox_chat(&conn, "result", &rows);
    assert_eq!(app.screen, Screen::Chat);
    assert_eq!(app.chat.remote_projects, [("reports".into(), "Daily reports".into())]);
}

#[tokio::test]
async fn remote_inbox_preserves_local_controls_and_settles_local_work_after_switching() {
    if !in_isolated_profile() { return; }
    let (mut app, _boot) = Mercury::new();
    let _ = app.update(Message::Onboarding(crate::onboarding::Action::Close));
    app.artwork = None;
    app.sidebar_open = true;
    let library = app.library.as_ref().unwrap().clone();
    let chat = library.create_session(None, Some("Local result")).unwrap();
    app.sessions = vec![chat.clone()];
    let job = Store::open(library.root()).unwrap().create(Draft { name: "Local daily".into(),
        prompt: "hello".into(), paused: true, ..Draft::default() }, Utc::now()).unwrap();
    app.scheduled.show_jobs(vec![job.clone()]);
    app.cron_ui.open = false;
    let visible = app.cron_ui.visible;
    for action in [CronUi::Toggle, CronUi::More, CronUi::Menu(job.id.clone())] {
        let _ = app.update(Message::Cron(action));
    }
    assert!(app.cron_ui.open);
    assert_eq!(app.cron_ui.visible, visible + 10);
    assert_eq!(app.cron_ui.menu.as_ref(), Some(&job.id));
    let _ = app.update(Message::Cron(CronUi::Peek(job.id.clone())));
    assert_eq!(app.cron_ui.peek.as_ref(), Some(&job.id));
    assert!(app.cron_ui.menu.is_none());
    let _ = app.update(Message::Cron(CronUi::Peek(job.id.clone())));
    assert!(app.cron_ui.peek.is_none());
    assert!(element_texts(app.view()).iter().any(|s| s == "Local daily"));
    app.search = "something else".into();
    assert!(!element_texts(app.view()).iter().any(|s| s == "Local daily"));
    app.search.clear();
    app.screen = Screen::Cron;
    let _ = app.update(Message::Scheduled(scheduled::Action::OpenRunChat(chat.id.clone())));
    assert_eq!(app.screen, Screen::Chat);
    assert_eq!(app.current.as_ref().unwrap().id, chat.id);

    app.scheduled = scheduled::Scheduled::new();
    let pending = app.scheduled.reset(Some(library.root().to_owned()), None);
    let request = app.scheduled.trigger_identity(&job.id).unwrap();
    app.connections.config.mode = connections::Mode::Remote;
    assert!(app.remote_routines(), "a selected remote route overrides the outgoing local connection");
    let mut stream = iced_runtime::task::into_stream(pending).unwrap();
    while let Some(event) = stream.next().await {
        if let iced_runtime::Action::Output(action) = event {
            let _ = app.update(Message::Scheduled(action));
        }
    }
    assert!(app.scheduled.can_create(), "finish opening the local store");
    let _ = app.update(Message::Scheduled(scheduled::Action::Triggered(job.id.clone(), request.clone(),
        Ok(scheduled::TriggerResult::Completed { run_id: "done".into() }))));
    assert_ne!(app.scheduled.trigger_identity(&job.id).unwrap(), request);
    connected(&mut app);
    app.connections.config.mode = connections::Mode::Local;
    assert!(app.remote_routines(), "the outgoing remote connection still owns the view");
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
