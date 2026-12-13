use super::super::handoff::handoff_transcript_text;
use super::*;

#[tokio::test]
async fn handoff_request_queues_idempotently_and_state_reports_pending() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Handoff"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();

    // Nothing requested yet: the published empty state, never an error.
    assert_eq!(
        call("handoff.state", json!({"session_id":sid})).await.unwrap(),
        json!({"state": "", "platform": "", "error": ""})
    );

    // No messaging home destination is configured in this gateway, so the
    // request queues honestly and never claims delivery.
    let requested = call("handoff.request", json!({"session_id":sid,"platform":"telegram"})).await.unwrap();
    assert_eq!(
        requested,
        json!({"queued": true, "session_key": sid, "platform": "telegram", "home_name": ""})
    );
    assert_eq!(
        call("handoff.state", json!({"session_id":sid})).await.unwrap(),
        json!({"state": "pending", "platform": "telegram", "error": ""})
    );

    // A repeat request while queued returns the same queued record.
    let again = call("handoff.request", json!({"session_id":sid,"platform":"telegram"})).await.unwrap();
    assert_eq!(again, requested);

    // The other peer class cannot reach these verbs at all.
    let other = peer(false);
    for (method, params) in [
        ("handoff.request", json!({"session_id":sid,"platform":"telegram"})),
        ("handoff.state", json!({"session_id":sid})),
        ("handoff.fail", json!({"session_id":sid})),
    ] {
        assert_eq!(
            gateway.shared.dispatch(method, &params, &other).await.unwrap_err().code,
            4403,
            "{method}"
        );
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn handoff_fail_cas_settles_pending_once_and_refuses_terminal_records() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Handoff fail"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();

    // Failing with nothing queued answers honestly without inventing a row.
    assert_eq!(
        call("handoff.fail", json!({"session_id":sid})).await.unwrap(),
        json!({"failed": false, "state": ""})
    );

    call("handoff.request", json!({"session_id":sid,"platform":"discord"})).await.unwrap();
    assert_eq!(
        call("handoff.fail", json!({"session_id":sid,"error":"poll timeout"})).await.unwrap(),
        json!({"failed": true, "state": "failed"})
    );
    assert_eq!(
        call("handoff.state", json!({"session_id":sid})).await.unwrap(),
        json!({"state": "failed", "platform": "discord", "error": "poll timeout"})
    );

    // Already terminal: the CAS refuses and the stored error is untouched.
    assert_eq!(
        call("handoff.fail", json!({"session_id":sid,"error":"second"})).await.unwrap(),
        json!({"failed": false, "state": "failed"})
    );
    assert_eq!(
        call("handoff.state", json!({"session_id":sid})).await.unwrap()["error"],
        "poll timeout"
    );

    // A fresh request after failure re-queues the same session+platform.
    let requeued = call("handoff.request", json!({"session_id":sid,"platform":"discord"})).await.unwrap();
    assert_eq!(requeued["queued"], true);
    assert_eq!(
        call("handoff.state", json!({"session_id":sid})).await.unwrap(),
        json!({"state": "pending", "platform": "discord", "error": ""})
    );

    // The record is durable on disk, not only in memory.
    let root = gateway.shared.library.root().to_owned();
    let raw = fs::read_to_string(root.join("handoffs").join("queue.json")).unwrap();
    assert!(raw.contains(&sid), "queue file holds the record: {raw}");
    assert!(raw.contains("\"pending\""), "re-queued record is pending: {raw}");
    gateway.shutdown().await.unwrap();

    // A restarted gateway reads the same queue back.
    let config2 = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway2 = Gateway::start(GatewayConfig::new(dir.path(), config2)).await.unwrap();
    let local2 = peer(true);
    assert_eq!(
        gateway2.shared.dispatch("handoff.state", &json!({"session_id":sid}), &local2).await.unwrap(),
        json!({"state": "pending", "platform": "discord", "error": ""})
    );
    gateway2.shutdown().await.unwrap();
}

#[tokio::test]
async fn handoff_verbs_refuse_missing_or_unknown_params() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    for (method, params) in [
        ("handoff.request", json!({})),
        ("handoff.request", json!({"session_id":"s"})),
        ("handoff.request", json!({"session_id":"s","platform":"  "})),
        ("handoff.request", json!({"session_id":"s","platform":"telegram","bogus":1})),
        ("handoff.state", json!({})),
        ("handoff.fail", json!({})),
        ("handoff.fail", json!({"session_id":"s","error":7})),
    ] {
        let refused = call(method, params).await.unwrap_err();
        assert_ne!(refused.code, -32601, "{method} must answer, never -32601");
        assert_eq!(refused.code, -32602, "{method}: {}", refused.message);
    }
    gateway.shutdown().await.unwrap();
}

#[test]
fn handoff_transcript_text_keeps_user_and_assistant_tail() {
    let turn = |prompt: &str, text: &str| mercury_engine::Turn {
        message_times: vec![],
        prompt: prompt.into(),
        context: String::new(),
        attachments: vec![],
        model: "fixture".into(),
        entries: vec![mercury_engine::Entry::Assistant {
            text: text.into(),
            calls: vec![],
            continuation: None,
        }],
        status: mercury_engine::Status::Complete,
    };
    let text = handoff_transcript_text("s1", "telegram", &[turn("hello there", "hi back")]).unwrap();
    assert!(text.starts_with("Handoff of session s1 to telegram:"), "{text}");
    assert!(text.contains("User: hello there"), "{text}");
    assert!(text.contains("Assistant: hi back"), "{text}");
    // An empty session has no context to stage.
    assert!(handoff_transcript_text("s1", "telegram", &[turn("", "")]).is_none());
}
