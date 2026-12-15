use super::*;
use crate::interaction_tests::in_isolated_profile;
use iced::futures::StreamExt;

mod approval;
mod ownership;

#[test]
fn machine_labels_follow_the_language_but_preserve_saved_names() {
    use crate::i18n::{Language, activate};
    let local = Owner::local(Path::new("."));
    let mut gateway = Owner { socket: Some(Weak::new()), label: "Selected gateway".into(), ..local.clone() };
    for (language, device, selected) in [
        (Language::Simplified, "此设备", "所选网关"),
        (Language::Traditional, "這部裝置", "所選閘道"),
    ] {
        activate(Some(language));
        assert_eq!(local.display_label(), device);
        gateway.saved_id = None;
        assert_eq!(gateway.display_label(), selected);
        gateway.saved_id = Some("id".into());
        assert_eq!(gateway.display_label(), "Selected gateway");
    }
    activate(None);
}

async fn outputs(task: Task<Message>) -> Vec<Message> {
    let mut result = vec![];
    if let Some(mut stream) = iced_runtime::task::into_stream(task) {
        while let Some(event) = stream.next().await {
            if let iced_runtime::Action::Output(message) = event {
                result.push(message);
            }
        }
    }
    result
}

fn saved(app: &mut Mercury, url: &str, name: &str) -> Arc<remote::Connection> {
    let root = app.library.as_ref().unwrap().root().to_owned();
    connections::save_test_token(&root, url, "fixture").unwrap();
    app.connections
        .config
        .registry
        .add(crate::gateway_registry::Gateway {
            mode: connections::Mode::Remote,
            label: name.into(),
            url: url.into(),
            ..Default::default()
        })
        .unwrap();
    let route = remote::Route::remote(&root, url, "").unwrap();
    let conn = app.pooled_gateway(root, route);
    app.chat.tasks.clear();
    conn
}

fn local() -> (Mercury, SessionSummary) {
    let lib = Library::open_default().unwrap();
    let row = lib.create_session(None, Some("Local digest")).unwrap();
    Session::open(&row.directory)
        .unwrap()
        .record_turn(mercury_engine::Turn {
            prompt: "Local".into(),
            context: String::new(),
            attachments: vec![],
            message_times: vec![],
            model: "fixture".into(),
            entries: vec![],
            status: mercury_engine::Status::Complete,
        })
        .unwrap();
    let row = lib.touch_session(&row.id).unwrap();
    let (mut app, _) = Mercury::new();
    app.chat.tasks.clear();
    (app, row)
}

#[tokio::test]
async fn a_removed_owner_cannot_publish_or_reopen_a_row_during_refresh() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, row) = local();
    let conn = saved(&mut app, "http://127.0.0.1:1", "Office");
    let _ = app.machine_event(Event::Toggle);
    let prior = app.machines.sections[1].owner.clone();
    assert_eq!(prior.profile, "default");
    let original = app.current.clone();
    app.gateway_pool.remove(&conn.route);
    let _ = app.machine_event(Event::Loaded(
        prior.clone(),
        Ok(Arc::new(Loaded {
            profile: "default".into(),
            rows: vec![row.clone()],
        })),
    ));
    assert!(app.machines.sections[1].rows.is_empty() && app.machines.sections[1].failed);
    let _ = app.machine_event(Event::Open(prior, row.id));
    assert_eq!(app.current, original);
    let refresh = app.machine_event(Event::Refresh);
    assert_eq!(app.machines.sections.len(), 1);
    for message in outputs(refresh).await {
        let _ = app.update_inner(message);
    }
    assert_eq!(app.machines.filtered_rows(&app).len(), 1);
}

type Reply = tokio::sync::oneshot::Sender<Value>;

struct Fixture {
    addr: String,
    incoming: tokio::sync::mpsc::UnboundedReceiver<(Value, Reply)>,
    worker: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

impl Fixture {
    async fn new() -> Self {
        use axum::{
            Json, Router,
            extract::{WebSocketUpgrade, ws::Message as Frame},
            routing::{get, post},
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let (tx, incoming) = tokio::sync::mpsc::unbounded_channel();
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
                        while let Some(Ok(Frame::Text(text))) = socket.recv().await {
                            let request: Value = serde_json::from_str(&text).unwrap();
                            let id = request["id"].clone();
                            let (reply, rx) = tokio::sync::oneshot::channel::<Value>();
                            if tx.send((request, reply)).is_err() {
                                break;
                            }
                            let Ok(response) = rx.await else {
                                break;
                            };
                            let mut body = json!({"jsonrpc":"2.0","id":id});
                            if response.get("error").is_some() {
                                body["error"] = response["error"].clone();
                            } else {
                                body["result"] = response;
                            }
                            if socket
                                .send(Frame::Text(body.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    })
                }),
            );
        let worker = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            addr,
            incoming,
            worker,
        }
    }
    async fn next(&mut self, method: &str) -> (Value, Reply) {
        let (request, reply) = tokio::time::timeout(Duration::from_secs(6), self.incoming.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(request["method"], method);
        (request["params"].clone(), reply)
    }
    async fn list(&mut self) -> Reply {
        let (params, reply) = self.next("session.list").await;
        assert_eq!(params["scope"], "stored");
        assert_eq!(params["limit"], MAX_REMOTE);
        assert_eq!(params["archive"], "active");
        assert!(params["query"].is_null());
        reply
    }
}

async fn finish(app: &mut Mercury, run: tokio::task::JoinHandle<Vec<Message>>) {
    for message in run.await.unwrap() {
        let _ = app.update_inner(message);
    }
}

#[tokio::test]
async fn both_default_profiles_survive_paging_a_failed_owner_and_a_same_id_reopen() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, local) = local();
    let mut remote = Fixture::new().await;
    let mut failed = Fixture::new().await;
    let conn = saved(&mut app, &remote.addr, "Studio");
    let other = saved(&mut app, &failed.addr, "Travel");
    assert!(app.has_other_machines());
    let query = tokio::spawn(outputs(app.machine_event(Event::Toggle)));
    let mut chats: Vec<_> = (0..17)
        .map(|i| {
            json!({"id":format!("session-{i}"), "title":format!("Remote {i}"),
        "last_active":1700000000+i, "profile":"default"})
        })
        .collect();
    chats.extend([
        json!({"id":local.id,"title":"Remote digest","profile":"default","last_active":1700000018,"project_id":"remote-project"}),
        json!({"id":local.id,"title":"Duplicate"}),
        json!({"id":"hidden","title":"Archived","archived":true}),
        json!({"id":"wrong","profile":"elsewhere","title":"Other profile"}),
        json!({"id":"bot","roster_audience":{"kind":"bot"},"title":"Roster"}),
    ]);
    let result = json!({"sessions":chats});
    remote.list().await.send(result.clone()).unwrap();
    failed
        .list()
        .await
        .send(json!({"error":{"code":4001,"message":"offline"}}))
        .unwrap();
    finish(&mut app, query).await;
    let local_owner = app.machines.sections[0].owner.clone();
    let owner = app.machines.sections[1].owner.clone();
    let missing = app.machines.sections[2].owner.clone();
    assert_eq!(
        (&*local_owner.profile, &*owner.profile),
        ("default", "default")
    );
    assert_eq!(owner.label, "Studio");
    assert!(app.machines.sections[2].failed);
    assert_eq!(app.machines.filtered_rows(&app).len(), 19);
    let _ = app.machine_chats();
    let _ = app.machine_event(Event::Page(2));
    assert_eq!(app.machines.page, 2);
    let _ = app.machine_event(Event::Page(3));
    assert_eq!(app.machines.page, 2);
    assert_eq!(app.machines.filtered_rows(&app)[16].1.title, "Remote 2");
    let _ = app.machine_event(Event::Search("digest".into()));
    assert_eq!(app.machines.page, 0);
    assert_eq!(app.machines.filtered_rows(&app).len(), 2);
    let here = app.machine_row(&local_owner, &local.id).unwrap();
    let there = app.machine_row(&owner, &local.id).unwrap();
    assert_eq!(here.title, "Local digest");
    assert_eq!(there.title, "Remote digest");
    assert_ne!(here.directory, there.directory);
    let remote_dir = there.directory.clone();

    let retry = tokio::spawn(outputs(app.machine_event(Event::Retry(missing.clone()))));
    failed
        .list()
        .await
        .send(json!({"profile_name":"research","sessions":[
            {"id":"back","title":"Recovered","profile":"research"},
            {"id":"ignored","title":"Wrong profile","profile":"default"}]}))
        .unwrap();
    finish(&mut app, retry).await;
    assert!(!app.machines.sections[2].failed);
    assert_eq!(app.machines.sections[2].owner.profile, "research");
    assert_eq!(app.machines.sections[2].rows.len(), 1);
    assert_eq!(app.machines.sections[2].rows[0].title, "Recovered");
    assert!(remote.incoming.try_recv().is_err());
    assert!(!app.machines.contains(&missing));

    // A policy change retires the old handle, including already drawn buttons.
    let previous = app.machines.sections[2].owner.clone();
    let _ = app.gateway_policy(other.route.clone(), false);
    assert!(app.machines.sections[2].rows.is_empty() && app.machines.sections[2].failed);
    assert!(app.machine_row(&previous, "back").is_none());
    assert_eq!(app.machines.filtered_rows(&app).len(), 2);
    app.chat.submitting = true;
    let _ = app.machine_event(Event::Open(owner.clone(), local.id.clone()));
    assert!(app.show_machine_chats() && !app.chat.is_remote());
    app.chat.submitting = false;
    let _ = app.machine_event(Event::Open(owner.clone(), local.id.clone()));
    assert!(Arc::ptr_eq(&app.chat.connection().unwrap(), &conn));
    assert_eq!(app.current.as_ref().unwrap().directory, remote_dir);
    assert_eq!(app.chat.scope.as_deref(), Some("remote-project"));
    assert!(app.chat.scopes_available);
    assert!(app.chat.is_remote() && !app.show_machine_chats());
    app.chat.tasks.clear();
    let reload = tokio::spawn(outputs(app.machine_event(Event::Toggle)));
    remote.list().await.send(result).unwrap();
    failed.list().await.send(json!({"sessions":[]})).unwrap();
    finish(&mut app, reload).await;
    let old_owner = app.machines.sections[1].owner.clone();
    assert!(old_owner.selected(&app));
    let here = app.machines.sections[0].owner.clone();
    app.chat.ready = true;
    app.running = true;
    app.chat.generation = 7;
    for (target, generation) in [(here.clone(), 7), (old_owner.clone(), 6), (owner, 7)] {
        assert!(
            outputs(app.machine_event(Event::Stop(target, local.id.clone(), generation)))
                .await
                .is_empty()
        );
    }
    assert!(!app.stopping);
    let stop = tokio::spawn(outputs(app.machine_event(Event::Stop(
        old_owner.clone(),
        local.id.clone(),
        7,
    ))));
    let (params, reply) = remote.next("session.interrupt").await;
    assert_eq!(params["session_id"], local.id);
    assert_eq!(params["execution_generation"], 7);
    reply.send(json!({"ok":true})).unwrap();
    assert_eq!(stop.await.unwrap().len(), 1);
    assert!(failed.incoming.try_recv().is_err());
    app.running = false;
    app.stopping = false;
    let _ = app.machine_event(Event::Open(here, local.id.clone()));
    assert!(!app.chat.is_remote());
    assert!(app.connections.config.url.is_empty());
    assert!(app.connections.config.tls_ca.is_empty());
    assert_eq!(app.current.as_ref().unwrap().directory, local.directory);
    assert!(
        outputs(app.machine_event(Event::Stop(old_owner, local.id, 7)))
            .await
            .is_empty()
    );
    conn.close();
    other.close();
}

#[tokio::test]
async fn a_slow_list_cannot_cross_a_switch_or_a_replaced_login() {
    if !in_isolated_profile() {
        return;
    }
    let (mut app, local) = local();
    let mut remote = Fixture::new().await;
    let conn = saved(&mut app, &remote.addr, "Office");
    let run = tokio::spawn(outputs(app.machine_event(Event::Toggle)));
    let late = remote.list().await;
    let owner = app.machines.sections[1].owner.clone();
    let root = app.library.as_ref().unwrap().root().to_owned();
    app.connections
        .choose_chat_owner(&root, owner.saved_id.as_deref(), &conn.route)
        .unwrap();
    app.refresh_gateway_route();
    app.chat.tasks.clear();
    let selected = app.chat.connection().unwrap();
    let before = app.sessions.clone();
    late.send(json!({"sessions":[{"id":local.id,"title":"Stale"}]}))
        .unwrap();
    finish(&mut app, run).await;
    assert!(!app.show_machine_chats());
    assert_eq!(app.sessions, before);
    assert!(Arc::ptr_eq(&app.chat.connection().unwrap(), &selected));

    let run = tokio::spawn(outputs(app.machine_event(Event::Toggle)));
    let reply = remote.list().await;
    connections::save_test_token(&root, &remote.addr, "changed-account").unwrap();
    reply
        .send(json!({"sessions":[{"id":local.id,"title":"Wrong account"}]}))
        .unwrap();
    finish(&mut app, run).await;
    assert!(app.machines.sections[1].failed && app.machines.sections[1].rows.is_empty());
    assert_eq!(app.machines.filtered_rows(&app).len(), 1);
    assert!(app.machines.sections[1].owner.connection(&app).is_none());
    conn.close();
}

#[tokio::test]
async fn inactive_socket_loss_retires_rows_and_retry_switches_without_old_teams_data() {
    use crate::interaction_tests::element_texts;
    if !in_isolated_profile() {
        return;
    }
    let (mut app, _) = local();
    let mut a = Fixture::new().await;
    let mut b = Fixture::new().await;
    let left = saved(&mut app, &a.addr, "First");
    let right = saved(&mut app, &b.addr, "Second");
    let first = json!({"sessions":[{"id":"left","title":"First chat"}]});
    let second = json!({"sessions":[{"id":"right","title":"Second chat"}]});
    let query = tokio::spawn(outputs(app.machine_event(Event::Toggle)));
    a.list().await.send(first.clone()).unwrap();
    b.list().await.send(second.clone()).unwrap();
    finish(&mut app, query).await;
    let owner = app.machines.sections[1].owner.clone();
    let _ = app.machine_event(Event::Open(owner, "left".into()));
    app.chat.tasks.clear();
    let query = tokio::spawn(outputs(app.machine_event(Event::Toggle)));
    a.list().await.send(first).unwrap();
    b.list().await.send(second.clone()).unwrap();
    finish(&mut app, query).await;
    let old = app.machines.sections[2].owner.clone();
    assert!(app.machine_row(&old, "right").is_some());
    let mut events = iced_runtime::task::into_stream(right.clone().watch_policy()).unwrap();
    let request = right.clone();
    let probe = tokio::spawn(async move { request.request("teams.status", json!({})).await });
    // Closing the fixture's reply channel closes the server end of the WebSocket.
    drop(b.next("teams.status").await.1);
    let event = tokio::time::timeout(Duration::from_secs(6), events.next())
        .await
        .unwrap()
        .unwrap();
    let iced_runtime::Action::Output(message @ Message::GatewayOffline(_)) = event else {
        panic!("expected socket disconnect");
    };
    let _ = app.update_inner(message);
    probe.abort();
    assert!(app.machines.sections[1].owner.selected(&app));
    assert_eq!(app.machines.sections[1].rows.len(), 1);
    assert!(app.machines.sections[2].failed);
    assert!(app.machines.sections[2].rows.is_empty());
    assert!(!app.machines.contains(&old));
    assert!(element_texts(app.machine_chats()).contains(&"Retry".into()));
    let failed = app.machines.sections[2].owner.clone();
    let retry = tokio::spawn(outputs(app.machine_event(Event::Retry(failed))));
    b.list().await.send(second).unwrap();
    finish(&mut app, retry).await;
    let target = app.machines.sections[2].owner.clone();
    assert!(app.machine_row(&target, "right").is_some());

    let load = tokio::spawn(outputs(
        app.update_inner(Message::Teams(teams::Action::Refresh)),
    ));
    a.next("teams.status")
        .await
        .1
        .send(json!({"initialized":true,"revision":42,"profile":"First"}))
        .unwrap();
    let reply = load.await.unwrap().pop().unwrap();
    let _ = app.update_inner(reply.clone());
    let shows_first = |app: &Mercury| {
        element_texts(teams::view(app))
            .iter()
            .any(|s| s.contains("Revision 42"))
    };
    assert!(shows_first(&app));
    let _ = app.machine_event(Event::Open(target, "right".into()));
    assert_eq!(app.connections.config.url, b.addr);
    assert!(!shows_first(&app));
    let _ = app.update_inner(reply);
    assert!(!shows_first(&app));
    left.close();
    right.close();
}
