use super::*;
use crate::scheduler::service_session_loops;
use axum::{Json, Router, routing::post};
use tokio::sync::Notify;

async fn start_child(session: &LiveSession) -> (Arc<Notify>, tokio::task::JoinHandle<()>) {
    let release = Arc::new(Notify::new());
    let gate = release.clone();
    let app = Router::new().route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
        let gate = gate.clone();
        async move {
            let (delta, finish) = if body["model"] == "child" {
                gate.notified().await;
                (json!({"content":"The report is ready."}), "stop")
            } else if body["messages"].as_array().unwrap().iter().any(|m| m["role"] == "tool") {
                (json!({"content":"Waiting for the report."}), "stop")
            } else {
                let args = json!({"background":true,"tasks":[{"role":"research","route":"report","goal":"Check the report"}]});
                (json!({"tool_calls":[{"index":0,"type":"function","id":"delegate",
                    "function":{"name":"delegate_task","arguments":args.to_string()}}]}), "tool_calls")
            };
            let frame = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
            ([("content-type","text/event-stream")], format!("data: {frame}\n\ndata: [DONE]\n\n"))
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config {
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        model: "parent".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (events, _receiver) = async_channel::unbounded();
    tokio::time::timeout(
        Duration::from_secs(15),
        session.engine.lock().await.turn(
            config,
            "Delegate a report".into(),
            events,
            mercury_engine::CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(session.delegations.has_running_jobs());
    (release, server)
}

fn allow_child(shared: &Shared) {
    let settings = json!({"delegation":{
        "routes":{"report":{"provider":"chat","model":"child"}},
        "roles":{"research":{"routes":["report"],"allow_background":true,
            "max_turns":2,"timeout_seconds":60,"terminal_tools":false}}
    }});
    mercury_engine::settings::ProfileSettings::update(
        shared.library.root(),
        settings.as_object().unwrap(),
    )
    .unwrap();
}

async fn finish_child(session: &LiveSession, child: (Arc<Notify>, tokio::task::JoinHandle<()>)) {
    child.0.notify_one();
    tokio::time::timeout(Duration::from_secs(10), session.delegations.wait_idle())
        .await
        .unwrap();
    assert_eq!(session.delegations.list(None)[0].status, "completed");
    child.1.abort();
}

#[tokio::test]
async fn a_child_holds_checks_and_the_same_due_goal_survives_restart() {
    let home = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let gateway = open(home.path()).await;
    let shared = &gateway.shared;
    allow_child(shared);
    let sid = shared
        .library
        .create_session(None, Some("Delegate"))
        .unwrap()
        .id;
    let session = shared.session(&sid).await.unwrap();
    let state = waiting(now, 20);
    install(&session, state.clone());
    let child = start_child(&session).await;
    for _ in 0..2 {
        service_session_loops(shared, now + 120_000).await.unwrap();
        assert!(
            shared
                .claim_goal_check(&session, now + 120_000)
                .unwrap()
                .is_none()
        );
    }
    let held = lock(&session.view).authority.session_loop.clone().unwrap();
    assert_eq!(held.runs, state.runs);
    assert_eq!(held.next_due_ms, state.next_due_ms);
    assert_eq!(held.goal.unwrap().blocker.unwrap().checks, 0);

    let mut goal = LoopState::new(LoopSpec::goal(OBJECTIVE.into()), now);
    let due = goal.due(now).unwrap();
    install(&session, goal.clone());
    assert!(goal.due_for(&session, now).is_none());
    goal.goal = None;
    assert_eq!(goal.due_for(&session, now).as_ref(), Some(&due));
    service_session_loops(shared, now).await.unwrap();
    let stale = shared
        .submit_loop(session.clone(), due.clone())
        .await
        .unwrap();
    assert_eq!(stale["status"], "stale");
    assert!(lock(&session.view).authority.receipts.is_empty());
    finish_child(&session, child).await;
    drop(session);
    gateway.shutdown().await.unwrap();

    let gateway = open(home.path()).await;
    let session = gateway.shared.session(&sid).await.unwrap();
    assert_eq!(session.delegations.list(None)[0].status, "completed");
    for _ in 0..2 {
        service_session_loops(&gateway.shared, now).await.unwrap();
    }
    let receipts = lock(&session.view).authority.receipts.clone();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].loop_occurrence.as_ref(), Some(&due));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_queued_goal_rechecks_children_and_a_pause_cancels_the_wakeup() {
    let home = tempfile::tempdir().unwrap();
    let gateway = open(home.path()).await;
    let shared = &gateway.shared;
    allow_child(shared);
    let sid = shared
        .library
        .create_session(None, Some("Queued"))
        .unwrap()
        .id;
    let session = shared.session(&sid).await.unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let state = LoopState::new(LoopSpec::goal(OBJECTIVE.into()), now);
    let due = state.due(now).unwrap();
    install(&session, state);
    lock(&session.view).running = true;
    shared.submit_loop(session.clone(), due).await.unwrap();
    let child = start_child(&session).await;
    lock(&session.view).running = false;
    shared.start_next(session.clone()).unwrap();
    assert_eq!(lock(&session.view).authority.receipts[0].status, "queued");
    shared
        .control_session_loop(
            session.clone(),
            LoopCommand::PauseGoal,
            Some("pause-child"),
            None,
        )
        .await
        .unwrap();
    finish_child(&session, child).await;
    service_session_loops(shared, now + 600_000).await.unwrap();
    let receipts = lock(&session.view).authority.receipts.clone();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].status, "terminal");
    assert!(receipts[0].turn_index.is_none());
    gateway.shutdown().await.unwrap();
}
