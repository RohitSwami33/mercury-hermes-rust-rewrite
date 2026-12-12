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
    assert!(call("onboarding.set_run", json!({"run":true,"step":"billing"})).await.is_err(), "unknown step");

    let on = call("onboarding.set_run", json!({"run":true})).await.unwrap();
    assert_eq!(on["run"], true);
    assert_eq!(call("onboarding.state", json!({})).await.unwrap()["run"], true);

    let settled = call("onboarding.set_run", json!({"run":false,"step":"model","mark_profile_offered":true})).await.unwrap();
    assert_eq!(settled["run"], false);
    assert_eq!(settled["step"], "model");
    assert_eq!(settled["started"], true);

    // A late first-start cannot reopen the finished guide; a restart can.
    let late = call("onboarding.set_run", json!({"run":true,"sessionless":true})).await.unwrap();
    assert_eq!(late["run"], false);
    assert_eq!(late["step"], "model");
    let restarted = call("onboarding.set_run", json!({"run":true,"sessionless":true,"restart":true})).await.unwrap();
    assert_eq!(restarted["run"], true);
    assert_eq!(restarted["step"], "model");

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
        call("onboarding.set_run", json!({"run":true,"step":"model"})).await.unwrap();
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
