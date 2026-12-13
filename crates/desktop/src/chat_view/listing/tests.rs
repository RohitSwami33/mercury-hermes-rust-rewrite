use super::*;
use crate::interaction_tests::isolated_ui_test;
use iced::futures::StreamExt;

fn remote_app(origin: &str) -> Mercury {
    let (mut app, _) = Mercury::new();
    let root = app.library.as_ref().unwrap().root().to_owned();
    app.connections.config.mode = connections::Mode::Remote;
    app.connections.config.url = origin.into();
    connections::save_test_token(&root, origin, "fixture").unwrap();
    app.refresh_gateway_route();
    app.chat.tasks.clear();
    app.chat.creating = true;
    app.banner = None;
    app
}

async fn outputs(task: Task<Message>) -> Vec<Message> {
    let mut messages = Vec::new();
    if let Some(mut stream) = iced_runtime::task::into_stream(task) {
        while let Some(action) = stream.next().await {
            if let iced_runtime::Action::Output(message) = action {
                messages.push(message);
            }
        }
    }
    messages
}

#[test]
fn closing_local_search_restores_the_catalog_without_gateway_tasks() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let library = app.library.as_ref().unwrap().clone();
        let row = library.create_session(None, Some("Meeting notes")).unwrap();
        mercury_engine::Session::open(&row.directory)
            .unwrap()
            .record_turn(mercury_engine::Turn {
                prompt: "Meeting notes".into(),
                context: String::new(),
                attachments: vec![],
                message_times: vec![],
                model: "fixture".into(),
                entries: vec![],
                status: mercury_engine::Status::Complete,
            })
            .unwrap();
        library.touch_session(&row.id).unwrap();
        let _ = app.update_inner(Message::ToggleChatSearch);
        assert!(app.chat_search);
        let _ = app.update_inner(Message::Search("no such chat".into()));
        assert!(app.sessions.is_empty());
        let _ = app.update_inner(Message::ToggleChatSearch);
        assert!(!app.chat_search && app.search.is_empty());
        assert!(app.sessions.iter().any(|session| session.id == row.id));
        assert!(app.chat.tasks.is_empty());
    });
}

#[test]
fn only_the_current_connection_chat_and_filter_can_publish_results_or_errors() {
    isolated_ui_test(|| {
        let mut app = remote_app("http://127.0.0.1:1");
        let profile = |request| {
            Message::GatewayListing(Event::Reply(
                request,
                remote::Update::StockProfiles(Ok(vec![remote::StockProfile {
                    name: "worker".into(),
                    model: None,
                }])),
            ))
        };
        let old = app.next_listing().unwrap();
        let _ = app.update(Message::Search("draft".into()));
        let _ = app.update(profile(old.clone()));
        let _ = app.update(Message::GatewayListing(Event::Reply(
            old,
            remote::Update::Listed(Err("TLS_CERT_REQUIRED:https://stale.example".into())),
        )));
        assert!(app.connections.stock_profiles.is_empty());
        assert!(app.banner.is_none() && app.tls_prompt.is_none());

        let before_archive = app.next_listing().unwrap();
        let _ = app.update(Message::ArchiveFilter(ArchiveFilter::Archived));
        let _ = app.update(profile(before_archive));
        assert!(app.connections.stock_profiles.is_empty());

        let before_chat = app.next_listing().unwrap();
        app.run_id = app.run_id.wrapping_add(1);
        let _ = app.update(profile(before_chat));
        assert!(app.connections.stock_profiles.is_empty());

        let before_reset = app.next_listing().unwrap();
        let previous = app.chat.connection().unwrap();
        let root = app.library.as_ref().unwrap().root().to_owned();
        app.chat.connection = Some(remote::Connection::new(
            root,
            previous.route.clone(),
            Config::default(),
        ));
        let _ = app.update(profile(before_reset));
        assert!(app.connections.stock_profiles.is_empty());
        let current = app.next_listing().unwrap();
        let _ = app.update(profile(current));
        assert_eq!(app.connections.stock_profiles[0].name, "worker");
    });
}

#[tokio::test]
async fn rapid_edits_send_one_query_and_late_results_cannot_replace_the_newer_list() {
    use axum::{
        Json, Router,
        extract::{WebSocketUpgrade, ws::Message as Frame},
        routing::{get, post},
    };
    if !crate::interaction_tests::in_isolated_profile() {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let router = Router::new()
        .route(
            "/api/auth/ws-ticket",
            post(|| async { Json(json!({"ticket":"fixture"})) }),
        )
        .route(
            "/api/ws",
            get(move |mut ws: WebSocketUpgrade| async move {
                let protocol = ws.requested_protocols().next().unwrap().clone();
                ws.set_selected_protocol(protocol);
                ws.on_upgrade(move |mut socket| async move {
                    let mut project = 0;
                    while let Some(Ok(Frame::Text(text))) = socket.recv().await {
                        let request: Value = serde_json::from_str(&text).unwrap();
                        let result = match request["method"].as_str().unwrap() {
                            "session.list" => {
                                let query = request["params"]["query"].as_str().unwrap();
                                tx.send(query.to_owned()).unwrap();
                                json!({"sessions":[{"id":"same","title":query}]})
                            }
                            "projects.list" => {
                                project += 1;
                                json!({"projects":[{"id":"same","name":format!("Project {project}")}]})
                            }
                            method => panic!("unexpected {method}"),
                        };
                        let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":result});
                        socket.send(Frame::Text(reply.to_string().into())).await.unwrap();
                    }
                })
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut app = remote_app(&origin);
    let _ = app.update(Message::ToggleChatSearch);
    // A full burst must still result in one request per resource.
    let edits = (0..99)
        .map(|i| format!("draft {i}"))
        .chain(std::iter::once("plan".to_owned()))
        .map(|query| app.update(Message::Search(query)));
    let mut timers = outputs(Task::batch(edits)).await;
    assert_eq!(timers.len(), 100);
    let queries = Task::batch(timers.drain(..).map(|message| app.update(message)));
    let older = outputs(queries).await;
    assert_eq!(older.len(), 2, "one session list and one project list");
    assert_eq!(requests.try_recv().unwrap(), "plan");
    assert!(requests.try_recv().is_err());

    let mut timer = outputs(app.update(Message::Search("plans".into()))).await;
    let newer = outputs(app.update(timer.pop().unwrap())).await;
    assert_eq!(requests.try_recv().unwrap(), "plans");
    assert!(requests.try_recv().is_err());
    for message in newer.into_iter().chain(older) {
        let _ = app.update(message);
    }
    assert_eq!(app.sessions.len(), 1);
    assert_eq!(app.sessions[0].title, "plans");
    assert_eq!(
        app.chat.remote_projects,
        [("same".into(), "Project 2".into())]
    );

    let pending = app.update(Message::Search("later".into()));
    let cleared = outputs(app.update(Message::ToggleChatSearch)).await;
    assert_eq!(requests.try_recv().unwrap(), "");
    assert_eq!(cleared.len(), 2);
    for message in outputs(pending).await {
        assert!(outputs(app.update(message)).await.is_empty());
    }
    assert!(requests.try_recv().is_err());

    // A replacement socket can address another sign-in with the same session ID.
    // Hold epoch and revision fixed to exercise connection ownership specifically.
    let root = app.library.as_ref().unwrap().root().to_owned();
    connections::save_test_token(&root, &origin, "other-login").unwrap();
    let route = remote::Route::selected(&root, &app.connections).unwrap();
    let key = route.view_key().unwrap();
    assert_ne!(app.chat.route_key().as_deref(), Some(key.as_str()));
    let replacement = remote::Connection::new(root.clone(), route, Config::default());
    replacement.connect().await.unwrap();
    let previous = app.chat.connection.replace(replacement).unwrap();
    app.sessions = vec![
        remote::remote_summary(&root, &key, &json!({"id":"same","title":"Second login"})).unwrap(),
    ];
    app.chat.remote_projects.clear();
    for message in cleared {
        let _ = app.update(message);
    }
    assert_eq!(app.sessions[0].title, "Second login");
    assert!(app.chat.remote_projects.is_empty());
    previous.close();
    app.chat.connection().unwrap().close();
    server.abort();
}
