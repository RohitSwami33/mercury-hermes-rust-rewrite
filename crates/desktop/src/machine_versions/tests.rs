//! About names this app's build and each gateway's own. These fixtures keep the two apart, and keep
//! a check that did not run from reading as a machine that is already up to date.
use super::*;
use crate::connections;
use iced::futures::StreamExt;

async fn outputs(task: Task<Message>) -> Vec<Message> {
    let mut found = vec![];
    if let Some(mut stream) = iced_runtime::task::into_stream(task) {
        while let Some(event) = stream.next().await {
            if let iced_runtime::Action::Output(message) = event {
                found.push(message);
            }
        }
    }
    found
}

fn saved(app: &mut Mercury, mode: Mode, label: &str, url: &str) -> String {
    let row = Gateway { mode, label: label.into(), url: url.into(), ..Gateway::default() };
    app.connections.config.registry.insert(row).expect("a saved gateway")
}

fn row_of(app: &Mercury, id: &str) -> Gateway {
    app.connections.config.registry.get(id).expect("the saved row").clone()
}

/// The version the fixture gateway names in its own handshake.
const ANSWERED: &str = "0.9.9";

fn saved_ssh(app: &mut Mercury, label: &str, ssh: connections::Ssh) -> String {
    let row = Gateway { mode: Mode::Ssh, label: label.into(), ssh, ..Gateway::default() };
    app.connections.config.registry.insert(row).expect("a saved SSH machine")
}

/// A gateway on a loopback port that answers `rpc.discover` with `ANSWERED` and nothing else.
async fn answering_gateway() -> (String, tokio::task::JoinHandle<()>) {
    use axum::{
        Json, Router,
        extract::{WebSocketUpgrade, ws::Message as WsMessage},
        http::HeaderMap,
        routing::{get, post},
    };
    async fn ticket(_headers: HeaderMap) -> Json<Value> {
        Json(serde_json::json!({"ticket":"version-fixture"}))
    }
    let router = Router::new()
        .route("/api/auth/ws-ticket", post(ticket))
        .route(
            "/api/ws",
            get(|ws: WebSocketUpgrade| async move {
                ws.protocols(["hermes-gateway-v1"]).on_upgrade(|mut socket| async move {
                    while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                        let request: Value = serde_json::from_str(&text).expect("a frame");
                        assert_eq!(request["method"], "rpc.discover", "only the version handshake is asked");
                        let reply = serde_json::json!({"jsonrpc":"2.0","id":request["id"],
                            "result":{"version":ANSWERED}});
                        if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                })
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (base, server)
}

#[test]
fn every_saved_machine_appears_once_with_its_own_version() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let studio = saved(&mut app, Mode::Remote, "Studio", "https://studio.example");
        let office = saved(&mut app, Mode::Remote, "Office", "https://office.example");
        for (id, version) in [(&studio, "0.1.9"), (&office, "0.2.0")] {
            let target = leads_to(&row_of(&app, id));
            let probe = app.machine_versions.begin(id, &target);
            app.machine_versions.adopt(id, probe, &target, Some(&target), Ok(version.into()));
        }

        let shown = readings(&app);
        assert_eq!(shown.len(), 3, "this app and each saved gateway once");
        assert!(shown[0].app && shown[0].version == format!("v{}", updates::current()),
            "the desktop's own build is named first");
        let rows: Vec<(&str, &str)> = shown[1..]
            .iter()
            .map(|reading| (reading.label.as_str(), reading.version.as_str()))
            .collect();
        assert_eq!(rows, [("Studio", "v0.1.9"), ("Office", "v0.2.0")]);
        assert!(shown[1..].iter().all(|reading| !reading.app));
        let _ = view(&app);
    });
}

#[test]
fn a_local_gateway_row_names_this_app_instead_of_appearing_twice() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (app, _boot) = Mercury::new();
        assert!(matches!(app.connections.config.registry.gateways.first().map(|row| row.mode), Some(Mode::Local)),
            "a fresh profile saves this computer");
        let shown = readings(&app);
        assert_eq!(shown.len(), 1, "this app's own runtime is not a second machine");
        assert!(shown[0].app);
        assert_eq!(shown[0].label, "This computer");
        assert_eq!(shown[0].target, "This computer");
        assert_eq!(shown[0].version, format!("v{}", updates::current()));
    });
}

#[test]
fn reading_about_asks_nothing_that_is_not_already_connected() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        saved(&mut app, Mode::Remote, "Asleep", "https://asleep.example");
        assert!(iced_runtime::task::into_stream(update(&mut app, Action::Refresh)).is_none(),
            "a machine with no socket is not dialed to read its version");
        let shown = readings(&app);
        assert_eq!(shown[1].version, "Version unknown");
        assert_eq!(shown[1].note, "Not connected.");
        let tree = iced_core::widget::Tree::new(view(&app).as_widget());
        let version_lines = |row: usize| tree.children[row].children[1].children.len();
        assert_eq!(version_lines(0), 1, "no empty status line under the app version");
        assert_eq!(version_lines(1), 2, "the offline explanation appears under the gateway version");
        assert!(shown.iter().all(|reading| reading.note != "Up to date"),
            "nothing was checked, so nothing is called current");
    });
}

#[test]
fn a_failed_check_is_never_read_as_up_to_date() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        assert_eq!(readings(&app)[0].note, "", "an app that has not checked makes no claim");
        let _ = updates::update(&mut app, updates::Action::Checked(true, Ok(None)));
        assert_eq!(readings(&app)[0].note, "Up to date");
        let _ = updates::update(&mut app, updates::Action::Checked(true, Err("GitHub did not answer.".into())));
        assert_eq!(readings(&app)[0].note, "", "a failed check clears the claim it cannot support");
        assert!(readings(&app)[0].version.starts_with('v'));
    });
}

#[test]
fn a_machine_that_named_no_version_reads_unknown() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let id = saved(&mut app, Mode::Remote, "Office", "https://office.example");
        let target = leads_to(&row_of(&app, &id));
        let probe = app.machine_versions.begin(&id, &target);
        app.machine_versions.adopt(&id, probe, &target, Some(&target), Err(()));
        let shown = readings(&app);
        assert_eq!(
            (shown[1].version.as_str(), shown[1].note.as_str()),
            ("Version unknown", "The gateway did not answer within 8 seconds.")
        );
    });
}

#[test]
fn a_question_keeps_the_answer_its_row_already_carries() {
    let mut state = State::default();
    let row = Gateway { id: "row".into(), url: "https://studio.example".into(), mode: Mode::Remote, ..Gateway::default() };
    let target = leads_to(&row);
    let first = state.begin("row", &target);
    state.adopt("row", first, &target, Some(&target), Ok("0.1.9".into()));
    let later = state.begin("row", &target);
    assert_eq!(later, first + 1, "a repeated question is a newer probe");
    assert_eq!(state.version(&row), Some(&Version::Known("0.1.9".into())),
        "a row keeps its answer on screen while the question is repeated");

    let moved = Gateway { url: "https://moved.example".into(), ..row };
    state.begin("row", &leads_to(&moved));
    assert_eq!(state.version(&moved), Some(&Version::Asking),
        "probing a different machine must clear the previous machine's version");
}

#[test]
fn a_slower_answer_never_overwrites_a_newer_one() {
    let mut state = State::default();
    let row = Gateway { id: "row".into(), url: "https://studio.example".into(), mode: Mode::Remote, ..Gateway::default() };
    let target = leads_to(&row);
    let older = state.begin("row", &target);
    let newer = state.begin("row", &target);
    state.adopt("row", newer, &target, Some(&target), Ok("0.2.0".into()));
    state.adopt("row", older, &target, Some(&target), Ok("0.1.0".into()));
    assert_eq!(state.version(&row), Some(&Version::Known("0.2.0".into())));
    // An answer for a row that is gone is dropped rather than stored.
    state.adopt("row", newer, &target, None, Ok("0.3.0".into()));
    assert_eq!(state.version(&row), Some(&Version::Known("0.2.0".into())));
}

#[test]
fn an_answer_for_where_a_row_led_before_is_dropped() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let id = saved(&mut app, Mode::Remote, "Studio", "https://studio.example");
        let before = leads_to(&row_of(&app, &id));
        let probe = app.machine_versions.begin(&id, &before);
        app.connections.config.registry.update(&id, |row| row.url = "https://moved.example".into())
            .expect("the row moved");
        let after = leads_to(&row_of(&app, &id));
        app.machine_versions.adopt(&id, probe, &before, Some(&after), Ok("0.1.9".into()));
        let shown = readings(&app);
        assert_eq!(shown[1].version, "Version unknown", "an edited row is not given the old address's answer");
        assert_eq!(shown[1].target, "https://moved.example");
    });
}

#[test]
fn a_removed_row_takes_its_answer_and_its_probe_with_it() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let id = saved(&mut app, Mode::Remote, "Studio", "https://studio.example");
        let target = leads_to(&row_of(&app, &id));
        let probe = app.machine_versions.begin(&id, &target);
        app.machine_versions.adopt(&id, probe, &target, Some(&target), Ok("0.1.9".into()));
        app.connections.config.registry.remove(&id);
        let _ = update(&mut app, Action::Refresh);
        assert!(
            app.machine_versions.versions.is_empty()
                && app.machine_versions.targets.is_empty()
                && app.machine_versions.probes.is_empty()
        );
        assert_eq!(readings(&app).len(), 1, "only this app remains");
    });
}

#[test]
fn only_a_usable_version_is_believed() {
    let named = |value: Value| reported(&value);
    assert_eq!(named(serde_json::json!({"version":"0.1.9"})), Some("0.1.9".into()));
    assert_eq!(named(serde_json::json!({"version":" 0.1.9 "})), Some("0.1.9".into()));
    for refused in [
        serde_json::json!({}),
        serde_json::json!({"version":""}),
        serde_json::json!({"version":"   "}),
        serde_json::json!({"version":null}),
        serde_json::json!({"version":7}),
        serde_json::json!({"version":"0.1.9\nmalicious"}),
        serde_json::json!({"version":"9".repeat(MAX_VERSION + 1)}),
    ] {
        assert_eq!(named(refused.clone()), None, "{refused}");
    }
    assert_eq!(named(serde_json::json!({"version":"9".repeat(MAX_VERSION)})), Some("9".repeat(MAX_VERSION)));
}

#[test]
fn the_window_marks_the_machine_its_chat_is_on() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let root = app.library.as_ref().expect("a profile").root().to_owned();
        let id = saved(&mut app, Mode::Remote, "Office", "https://office.example");
        connections::save_test_token(&root, "https://office.example", "fixture").expect("a saved sign-in");
        let route = remote::Route::remote(&root, "https://office.example", "").expect("a route");
        let socket = app.pooled_gateway(root, route);
        app.chat.tasks.clear();
        app.chat.connection = Some(socket);
        let shown = readings(&app);
        assert!(!shown[0].window, "this app is not where the window's chat runs");
        assert!(shown[1].window);
        assert_eq!(shown[1].label, "Office");
        assert_eq!(
            app.connections.config.registry.get(&id).map(|row| row.label.clone()),
            Some("Office".into())
        );
    });
}

#[test]
fn this_app_is_the_window_when_no_gateway_holds_the_chat() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        assert!(attached(&app).is_none(), "no saved gateway holds this window's chat");
        assert!(readings(&app)[0].window, "a window on this app's runtime is this app");

        let root = app.library.as_ref().expect("a profile").root().to_owned();
        saved(&mut app, Mode::Remote, "Office", "https://office.example");
        saved(&mut app, Mode::Remote, "Studio", "https://studio.example");
        connections::save_test_token(&root, "https://office.example", "fixture").expect("a saved sign-in");
        let route = remote::Route::remote(&root, "https://office.example", "").expect("a route");
        let socket = app.pooled_gateway(root, route);
        app.chat.tasks.clear();
        app.chat.connection = Some(socket);
        let shown = readings(&app);
        assert_eq!(shown.iter().filter(|reading| reading.window).count(), 1);
        assert!(shown[1].window && !shown[2].window, "the row the chat is not on stays unmarked");
    });
}

#[test]
fn this_apps_update_is_named_with_the_release_it_installs() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let _ = updates::update(
            &mut app,
            updates::Action::Checked(true, Ok(Some(updates::Update::for_test("0.9.9")))),
        );
        assert_eq!(
            readings(&app)[0].note,
            format!("Update available (v{} → v0.9.9)", updates::current())
        );
    });
}

/// A gateway that already holds a socket answers with the version it runs, and a machine with no
/// socket is refused rather than dialed.
#[tokio::test]
async fn only_an_open_socket_is_asked_for_its_version() {
    if !crate::interaction_tests::in_isolated_profile() {
        return;
    }
    let (base, server) = answering_gateway().await;

    let (mut app, _boot) = Mercury::new();
    let root = app.library.as_ref().expect("a profile").root().to_owned();
    let id = saved(&mut app, Mode::Remote, "Studio", &base);
    connections::save_test_token(&root, &base, "fixture").expect("a saved sign-in");
    let route = remote::Route::remote(&root, &base, "").expect("a route");
    let socket = app.pooled_gateway(root, route);
    app.chat.tasks.clear();

    // A socket that is not open is refused: reading a version must never dial the machine.
    assert_eq!(
        socket.ask_open("rpc.discover", serde_json::json!({})).await,
        Err("The gateway is not connected".into())
    );

    socket.connect().await.expect("the fixture gateway connects");
    assert!(socket.is_open());
    assert_eq!(question(socket.clone()).await, Ok(ANSWERED.to_owned()));

    let _ = app.update_message(Message::SettingsView(crate::settings::View::Appearance));
    assert!(!app.machine_versions.probes.contains_key(&id));
    let pending = app.update_message(Message::SettingsView(crate::settings::View::About));
    assert_eq!(
        readings(&app)[1].version, "Checking…",
        "about reads as checking while the question is in flight, not as not connected"
    );
    let asked = outputs(pending).await;
    assert_eq!(app.machine_versions.probes.get(&id).copied(), Some(1), "the open socket is asked once");
    match asked.as_slice() {
        [Message::MachineVersions(Action::Answered { id: answered, probe, target, result })] => {
            assert_eq!((answered.as_str(), *probe), (id.as_str(), 1));
            assert_eq!(target, &leads_to(&row_of(&app, &id)));
            assert_eq!(result.as_ref().map(String::as_str), Ok(ANSWERED));
        }
        other => panic!("{other:?}"),
    }
    let target = leads_to(&row_of(&app, &id));
    app.machine_versions.adopt(&id, 1, &target, Some(&target), Ok(ANSWERED.to_owned()));
    let shown = readings(&app);
    assert_eq!(shown[1].version, format!("v{ANSWERED}"));
    assert_eq!(shown[1].note, "", "a gateway's own version carries no update claim");
    assert_eq!(shown[0].version, format!("v{}", updates::current()));
    socket.close();
    server.abort();
}

#[test]
fn a_first_probe_reads_as_checking_until_its_answer_arrives() {
    let mut state = State::default();
    let row = Gateway {
        id: "row".into(),
        url: "https://studio.example".into(),
        mode: Mode::Remote,
        ..Gateway::default()
    };
    let target = leads_to(&row);
    let first = state.begin("row", &target);
    assert_eq!(
        state.version(&row),
        Some(&Version::Asking),
        "a live request reads as checking at once, not as a machine that is not connected"
    );

    // A row edited while the question is out is not shown the old address's pending answer, and
    // the late reply for where it used to lead is still dropped.
    let mut moved = row.clone();
    moved.url = "https://moved.example".into();
    let elsewhere = leads_to(&moved);
    assert_eq!(state.version(&moved), None, "a moved row does not inherit the pending probe");
    let second = state.begin("row", &elsewhere);
    assert_eq!(state.version(&moved), Some(&Version::Asking));
    state.adopt("row", second, &elsewhere, Some(&elsewhere), Ok("0.2.0".into()));
    assert_eq!(state.version(&moved), Some(&Version::Known("0.2.0".into())));
    state.adopt("row", first, &target, Some(&elsewhere), Ok("0.1.9".into()));
    assert_eq!(
        state.version(&moved),
        Some(&Version::Known("0.2.0".into())),
        "a slower reply for the old place never overwrites the newer answer"
    );
}

/// One tunnel exists at a time: only the SSH row whose exact configuration the live selection
/// names owns it. A sibling SSH machine is never handed the tunnel's socket or its version, and
/// nothing is dialed to find out.
#[tokio::test]
async fn an_ssh_row_without_its_own_tunnel_stays_unknown() {
    if !crate::interaction_tests::in_isolated_profile() {
        return;
    }
    let (base, server) = answering_gateway().await;

    let (mut app, _boot) = Mercury::new();
    let root = app.library.as_ref().expect("a profile").root().to_owned();
    let laptop = connections::Ssh { host: "laptop.example".into(), user: "me".into(), ..Default::default() };
    let tower = connections::Ssh { host: "tower.example".into(), user: "me".into(), ..Default::default() };
    let laptop_id = saved_ssh(&mut app, "Laptop", laptop.clone());
    let tower_id = saved_ssh(&mut app, "Tower", tower.clone());

    // The window's live selection is Laptop's tunnel, and the pool holds the socket it opened.
    app.connections.tunnel = Some(crate::ssh_tunnel::Tunnel::fixture(&base, laptop.clone()));
    app.connections.config.mode = Mode::Ssh;
    app.connections.config.ssh = laptop.clone();
    connections::save_test_token(&root, &base, "fixture").expect("a saved sign-in");
    let route = remote::Route::remote(&root, &base, "").expect("a route");
    let socket = app.pooled_gateway(root, route);
    app.chat.tasks.clear();
    socket.connect().await.expect("the tunnel's gateway connects");
    let held = app.gateway_pool.len();

    let pending = update(&mut app, Action::Refresh);
    let shown = readings(&app);
    assert_eq!(shown.len(), 3, "this app and two saved SSH machines");
    assert_eq!(shown[1].version, "Checking…", "the row that owns the tunnel is asked");
    assert_eq!(shown[2].version, "Version unknown", "a sibling SSH row is not handed the tunnel");
    assert_eq!(shown[2].note, "Not connected.");
    assert!(!app.machine_versions.probes.contains_key(&tower_id), "the sibling is not asked");

    for message in outputs(pending).await {
        if let Message::MachineVersions(action) = message {
            let _ = update(&mut app, action);
        }
    }
    let shown = readings(&app);
    assert_eq!(shown[1].version, format!("v{ANSWERED}"));
    assert_eq!(shown[2].version, "Version unknown");
    assert_eq!(shown[2].note, "Not connected.");
    assert_eq!(app.machine_versions.probes.get(&laptop_id).copied(), Some(1));
    assert!(!app.machine_versions.versions.contains_key(&tower_id));
    assert_eq!(app.gateway_pool.len(), held, "no extra connection is opened for the sibling");

    // Neither a live selection that is not SSH nor an SSH configuration that differs by one field
    // lends the tunnel to a row.
    app.connections.config.mode = Mode::Remote;
    assert!(iced_runtime::task::into_stream(update(&mut app, Action::Refresh)).is_none(),
        "with no live SSH selection no row may borrow the tunnel");
    app.connections.config.mode = Mode::Ssh;
    app.connections.config.ssh = connections::Ssh { user: "someone-else".into(), ..laptop.clone() };
    assert_eq!(ssh_tunnel_origin(&app.connections.config, Some(&base), &row_of(&app, &laptop_id)), None);
    assert_eq!(app.gateway_pool.len(), held, "no extra connection is opened to check either");
    socket.close();
    server.abort();
}

/// An SSH chat runs on the tunnel's URL: the window wears the **This window** mark on the SSH row
/// whose tunnel is the live selection, never on this app and never on a sibling SSH machine.
#[test]
fn the_window_marks_the_ssh_machine_its_tunnel_holds() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let root = app.library.as_ref().expect("a profile").root().to_owned();
        let laptop = connections::Ssh { host: "laptop.example".into(), user: "me".into(), ..Default::default() };
        let tower = connections::Ssh { host: "tower.example".into(), user: "me".into(), ..Default::default() };
        let laptop_id = saved_ssh(&mut app, "Laptop", laptop.clone());
        saved_ssh(&mut app, "Tower", tower);

        // The live selection is Laptop's tunnel; the chat runs on the route that tunnel selected.
        app.connections.tunnel = Some(crate::ssh_tunnel::Tunnel::fixture("http://127.0.0.1:41234", laptop.clone()));
        app.connections.config.mode = Mode::Ssh;
        app.connections.config.ssh = laptop;
        let route = remote::Route::selected(&root, &app.connections).expect("the tunnel's route");
        let socket = app.pooled_gateway(root, route);
        app.chat.tasks.clear();
        app.chat.connection = Some(socket);

        let shown = readings(&app);
        assert!(shown[0].app);
        assert!(!shown[0].window, "this app is not where the window's SSH chat runs");
        assert_eq!(attached(&app), Some(laptop_id.as_str()));
        assert!(shown[1].window, "the SSH machine whose tunnel holds the chat is marked");
        assert_eq!(shown[1].label, "Laptop");
        assert!(!shown[2].window, "a sibling SSH machine is not marked");
    });
}
