use super::*;

async fn start_gateway(dir: &std::path::Path) -> RunningGateway {
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    Gateway::start(GatewayConfig::new(dir, config)).await.unwrap()
}

#[tokio::test]
async fn onboarding_start_then_state_reports_the_open_run() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    let fresh = call("onboarding.state", json!({})).await.unwrap();
    assert_eq!(fresh["run"], false);
    assert_eq!(fresh["eligible"], true, "the fixture provider can carry a first chat");
    assert_eq!(fresh["session_id"], Value::Null);
    assert_eq!(fresh["run_id"], Value::Null);
    assert_eq!(fresh["step"], "preferences");
    assert_eq!(fresh["started"], false);
    assert_eq!(call("onboarding.state", json!({"assume_fresh":true})).await.unwrap()["run"], true);

    let started = call("onboarding.start", json!({})).await.unwrap();
    let sid = started["session_id"].as_str().unwrap().to_owned();
    assert!(!sid.is_empty());
    assert_eq!(started["stored_session_id"], sid);
    assert_eq!(started["resumed"], false);
    let run_id = started["run_id"].as_str().unwrap().to_owned();
    assert!(!run_id.is_empty());

    let open = call("onboarding.state", json!({})).await.unwrap();
    assert_eq!(open["run"], true);
    assert_eq!(open["session_id"], sid);
    assert_eq!(open["run_id"], run_id);
    assert_eq!(open["step"], "preferences");
    assert_eq!(open["started"], true);

    // A second start reopens the same run instead of opening another chat.
    let again = call("onboarding.start", json!({})).await.unwrap();
    assert_eq!(again["session_id"], sid);
    assert_eq!(again["run_id"], run_id);
    assert_eq!(again["resumed"], true);

    // A rerun opens a new run on a new chat.
    let rerun = call("onboarding.start", json!({"rerun":true})).await.unwrap();
    assert_eq!(rerun["resumed"], false);
    assert_ne!(rerun["run_id"], run_id);
    assert_ne!(rerun["session_id"], sid);
    let rerun_sid = rerun["session_id"].as_str().unwrap().to_owned();

    // A fresh launch discards the unfinished replaced chat.
    let launched = call("onboarding.start", json!({"fresh_launch":true})).await.unwrap();
    assert_eq!(launched["resumed"], false);
    assert_ne!(launched["session_id"], rerun_sid);
    let remaining: Vec<String> = gateway.shared.library.sessions(None).unwrap().iter().map(|s| s.id.clone()).collect();
    assert!(!remaining.contains(&rerun_sid), "fresh launch discards the replaced chat: {remaining:?}");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn onboarding_set_run_guards_and_persists() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    assert!(call("onboarding.set_run", json!({})).await.is_err(), "run is required");
    assert!(call("onboarding.set_run", json!({"run":"yes"})).await.is_err(), "run must be a boolean");
    assert!(call("onboarding.set_run", json!({"run":true,"sessionless":true,"step":"billing"})).await.is_err(), "unknown step");

    let on = call("onboarding.set_run", json!({"run":true})).await.unwrap();
    assert_eq!(on["run"], true);
    assert_eq!(call("onboarding.state", json!({})).await.unwrap()["run"], true);

    // A classic call forwards neither step nor restart: the step is ignored
    // (and an unknown one is not refused), as the stock handler does.
    let settled = call("onboarding.set_run", json!({"run":false,"step":"model","mark_profile_offered":true})).await.unwrap();
    assert_eq!(settled["run"], false);
    assert_eq!(settled["step"], "preferences");
    assert_eq!(settled["started"], false);
    assert!(call("onboarding.set_run", json!({"run":false,"step":"billing"})).await.is_ok(), "classic step ignored");

    // A late first-start cannot reopen the finished guide; a restart can.
    let late = call("onboarding.set_run", json!({"run":true,"sessionless":true})).await.unwrap();
    assert_eq!(late["run"], false);
    let restarted = call("onboarding.set_run", json!({"run":true,"sessionless":true,"restart":true})).await.unwrap();
    assert_eq!(restarted["run"], true);
    // The sessionless lane persists a named step.
    let stepped = call("onboarding.set_run", json!({"run":true,"sessionless":true,"step":"model"})).await.unwrap();
    assert_eq!(stepped["step"], "model");
    assert_eq!(stepped["started"], true);

    // The offer latch and the flag lane in the profile's own record.
    let saved: Value = serde_json::from_str(&fs::read_to_string(dir.path().join("onboarding.json")).unwrap()).unwrap();
    assert_eq!(saved["run"], true);
    assert_eq!(saved["step"], "model");
    assert_eq!(saved["profile_build_offered"], true);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn onboarding_skip_ends_only_the_open_run() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    assert!(call("onboarding.skip", json!({})).await.is_err(), "session_id is required");
    let started = call("onboarding.start", json!({})).await.unwrap();
    let sid = started["session_id"].as_str().unwrap().to_owned();

    assert_eq!(call("onboarding.skip", json!({"session_id":"another-chat"})).await.unwrap()["skipped"], false);
    assert_eq!(call("onboarding.state", json!({})).await.unwrap()["session_id"], sid);

    assert_eq!(call("onboarding.skip", json!({"session_id":sid})).await.unwrap()["skipped"], true);
    // The ended run is announced on its session's event stream.
    let live = gateway.shared.session(&sid).await.unwrap();
    assert!(lock(&live.view).replay.iter().any(|event| {
        event["type"] == "onboarding.ended"
            && event["payload"]["outcome"] == "skipped"
            && event["payload"]["stored_session_id"] == sid
    }));
    let settled = call("onboarding.state", json!({})).await.unwrap();
    assert_eq!(settled["run"], false);
    assert_eq!(settled["session_id"], Value::Null);
    assert_eq!(settled["run_id"], Value::Null);
    assert_eq!(call("onboarding.skip", json!({"session_id":sid})).await.unwrap()["skipped"], false);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn onboarding_state_survives_a_gateway_restart() {
    let dir = tempfile::tempdir().unwrap();
    let run_id;
    {
        let gateway = start_gateway(dir.path()).await;
        let local = peer(true);
        let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
        run_id = call("onboarding.start", json!({})).await.unwrap()["run_id"].as_str().unwrap().to_owned();
        call("onboarding.set_run", json!({"run":true,"sessionless":true,"step":"model"})).await.unwrap();
        gateway.shutdown().await.unwrap();
    }
    let gateway = start_gateway(dir.path()).await;
    let local = peer(true);
    let state = gateway.shared.dispatch("onboarding.state", &json!({}), &local).await.unwrap();
    assert_eq!(state["run"], true);
    assert_eq!(state["run_id"], run_id);
    assert_eq!(state["step"], "model");
    assert!(state["session_id"].as_str().is_some_and(|sid| !sid.is_empty()));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn onboarding_claim_nudge_answers_its_shape() {
    // The free-tier store lives in the installation directory, so this runs
    // in a child with a temporary one, like the advertised-shape test.
    const CHILD: &str = "MERCURY_TEST_ONBOARDING_HOME";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "methods::tests::onboarding::onboarding_claim_nudge_answers_its_shape"])
            .env(CHILD, "1")
            .env("MERCURY_DATA_DIR", home.path())
            .status().unwrap();
        assert!(status.success());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    // No finished task and no trial: nothing is due, in either kind.
    assert_eq!(call("free_tier.claim_nudge", json!({})).await.unwrap(), json!({"claimed":false}));
    assert_eq!(call("free_tier.claim_nudge", json!({"kind":""})).await.unwrap(), json!({"claimed":false}));
    assert_eq!(call("free_tier.claim_nudge", json!({"kind":"trial"})).await.unwrap(), json!({"claimed":false}));
    assert_eq!(call("free_tier.claim_nudge", json!({"kind":"connector"})).await.unwrap(), json!({"claimed":false}));
    assert!(call("free_tier.claim_nudge", json!({"kind":"billing"})).await.is_err());

    // Writes need the private local client, like the other free-tier writes.
    let other = peer(false);
    for (method, params) in [
        ("free_tier.claim_nudge", json!({})),
        ("onboarding.set_run", json!({"run":true})),
        ("onboarding.start", json!({})),
        ("onboarding.skip", json!({"session_id":"x"})),
    ] {
        assert!(gateway.shared.dispatch(method, &params, &other).await.is_err(), "{method}");
    }
    // The state read stays open to another authenticated client.
    assert!(gateway.shared.dispatch("onboarding.state", &json!({}), &other).await.is_ok());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn onboarding_start_recovers_when_its_chat_was_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    let started = call("onboarding.start", json!({})).await.unwrap();
    let sid = started["session_id"].as_str().unwrap().to_owned();
    // The opening exchange is seeded into the fresh chat.
    let history = call("session.history", json!({"session_id":sid})).await.unwrap();
    assert!(history.to_string().contains("first time opening Mercury"), "{history}");
    assert!(history.to_string().contains("set things up for you"), "{history}");

    // Deleting the chat clears the open-run pointer through the normal path
    // (the client closes its live session first, as a user discarding the
    // chat from the list does).
    call("session.resume", json!({"session_id":sid})).await.unwrap();
    call("session.close", json!({"session_id":sid})).await.unwrap();
    call("session.delete", json!({"session_id":sid})).await.unwrap();
    let cleared = call("onboarding.state", json!({})).await.unwrap();
    assert_eq!(cleared["session_id"], Value::Null);

    // The next start opens a fresh run on a new chat instead of wedging.
    let restarted = call("onboarding.start", json!({})).await.unwrap();
    assert_ne!(restarted["session_id"], sid);
    assert_eq!(restarted["resumed"], false);

    // A stale pointer to a chat that never existed falls through the same way.
    fs::write(dir.path().join("onboarding.json"),
        r#"{"run":true,"step":"preferences","session_id":"ghost-chat","run_id":"run-ghost"}"#).unwrap();
    let recovered = call("onboarding.start", json!({})).await.unwrap();
    assert_ne!(recovered["session_id"], "ghost-chat");
    assert_eq!(recovered["resumed"], false);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn onboarding_start_deletes_the_chat_when_its_run_record_fails() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let local = peer(true);
    let root = dir.path().to_path_buf();
    let failed = gateway.shared.start_fresh_run(&local, false, false, None, &root,
        |_, _, _| Err(anyhow::anyhow!("record write failed"))).await;
    assert!(failed.is_err());
    // The run intent was persisted before the claim and the create.
    let saved: Value = serde_json::from_str(&fs::read_to_string(dir.path().join("onboarding.json")).unwrap()).unwrap();
    assert_eq!(saved["run"], true);
    // No orphan chat remains.
    let titles: Vec<String> = gateway.shared.library.sessions(None).unwrap().iter().map(|s| s.title.clone()).collect();
    assert!(!titles.iter().any(|title| title == "Welcome"), "{titles:?}");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn onboarding_state_answers_sessionless_and_gates_eligibility_on_the_local_client() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let local = peer(true);
    let remote = peer(false);
    let call = |method: &'static str, params: Value, peer: Peer| {
        let shared = gateway.shared.clone();
        async move { shared.dispatch(method, &params, &peer).await.unwrap() }
    };
    // Sessionless: due flag, local-backend eligibility, guide progress only.
    assert_eq!(call("onboarding.state", json!({"sessionless":true}), local.clone()).await,
        json!({"run":false,"eligible":true,"step":"preferences","started":false}));
    assert_eq!(call("onboarding.state", json!({"sessionless":true}), remote.clone()).await["eligible"], false);
    // Classic eligibility also requires the local client.
    assert_eq!(call("onboarding.state", json!({}), remote).await["eligible"], false);
    assert_eq!(call("onboarding.state", json!({}), local).await["eligible"], true);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn onboarding_state_recovers_from_a_corrupt_record() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("onboarding.json"), "not json").unwrap();
    let gateway = start_gateway(dir.path()).await;
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let state = call("onboarding.state", json!({})).await.unwrap();
    assert_eq!(state["run"], false);
    assert_eq!(state["session_id"], Value::Null);
    let aside: Vec<String> = fs::read_dir(dir.path()).unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .filter(|name| name.starts_with("onboarding.json.corrupt-"))
        .collect();
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert_eq!(fs::read_to_string(dir.path().join(&aside[0])).unwrap(), "not json");
    // Writes work again at once.
    assert_eq!(call("onboarding.set_run", json!({"run":true})).await.unwrap()["run"], true);
    gateway.shutdown().await.unwrap();
}

/// One plain-text streamed reply for the trial-turn test.
async fn reply_once(axum::extract::Json(_body): axum::extract::Json<Value>) -> axum::response::Response {
    let chunk = |delta: Value, finish: Value| {
        format!(
            "data: {}\n\n",
            json!({"id":"chatcmpl-trial","object":"chat.completion.chunk","created":0,"model":"nous/welcome",
                "choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
        )
    };
    let body = format!(
        "{}{}data: [DONE]\n\n",
        chunk(json!({"role":"assistant","content":"trial answer"}), Value::Null),
        chunk(json!({}), json!("stop")),
    );
    let mut response = axum::response::Response::new(axum::body::Body::from(body));
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        "text/event-stream".parse().unwrap(),
    );
    response
}

#[tokio::test]
async fn a_completed_trial_turn_records_a_finished_task() {
    // The free-tier store lives in the installation directory, so this runs
    // in a child with a temporary one, like the claim-nudge test.
    const CHILD: &str = "MERCURY_TEST_TRIAL_TURN_HOME";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "methods::tests::onboarding::a_completed_trial_turn_records_a_finished_task"])
            .env(CHILD, "1")
            .env("MERCURY_DATA_DIR", home.path())
            .status().unwrap();
        assert!(status.success(), "trial turn child failed");
        return;
    }
    use axum::{Router, routing::post};
    use std::time::{Duration, Instant};
    use tokio::net::TcpListener;

    // Seed the claimed welcome trial in this child's installation directory.
    let data_dir = mercury_engine::ConversationWriter::default_dir().unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    let guest = json!({"token":"anon_fixture","welcome_claim":true}).to_string();
    fs::write(data_dir.join("portal-guest.json"), mercury_engine::secret::seal(&data_dir, &guest).unwrap()).unwrap();

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/v1/chat/completions", post(reply_once))).await.unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    mercury_engine::settings::ProfileSettings::update(dir.path(),
        json!({"approval_mode":"off","mcp_tools":false,"memory_provider":"off"}).as_object().unwrap()).unwrap();
    let config = Config { base_url: base, model: "nous/welcome".into(), api_key: "fixture".into(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let sid = gateway.shared.dispatch("session.create", &json!({"title":"Trial"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    gateway.shared.dispatch("session.resume", &json!({"session_id":sid}), &local).await.unwrap();
    gateway.shared.dispatch("prompt.submit", &json!({"session_id":sid,"text":"hello"}), &local).await.unwrap();

    let live = gateway.shared.session(&sid).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let complete = {
            let view = lock(&live.view);
            view.replay.iter().any(|event| event["type"] == "message.complete" && event["payload"]["status"] == "complete")
        };
        if complete { break; }
        assert!(Instant::now() < deadline, "trial turn did not complete");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    // The clean completed trial turn started the sign-in offer clock.
    let record: Value = serde_json::from_str(&fs::read_to_string(data_dir.join("sign_in_offer.json")).unwrap()).unwrap();
    assert!(record["first_task_at"].as_f64().unwrap() > 0.0, "{record}");
    let status = gateway.shared.dispatch("free_tier.status", &json!({}), &local).await.unwrap();
    assert!(status["nudge_due_in"].as_u64().is_some_and(|due| due <= 180), "nudge_due_in within 180s");
    gateway.shutdown().await.unwrap();
    server.abort();
}

#[test]
fn onboarding_methods_are_unscoped_profile_operations() {
    for method in [
        "onboarding.state", "onboarding.set_run", "onboarding.skip", "onboarding.start",
        "free_tier.claim_nudge",
    ] {
        let operation = crate::teams::actions::classify(method, &json!({})).unwrap();
        assert_eq!(operation.target, crate::teams::actions::Target::UnscopedProfile, "{method}");
        assert!(operation.actions.is_empty(), "{method}");
    }
}
