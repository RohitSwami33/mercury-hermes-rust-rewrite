use super::super::handoff::handoff_transcript_text;
use super::*;

/// Replace the durable queue file directly. This is the only way to
/// land a record in `pending` without a messaging home route (the
/// success path stages into a real outbox): it simulates a record an
/// earlier attempt persisted and staged — or persisted before a crash
/// interrupted staging.
fn write_handoff_queue(gateway: &RunningGateway, records: Value) {
    let path = gateway.shared.library.root().join("handoffs").join("queue.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, json!({"version":1,"records":records}).to_string()).unwrap();
}

fn pending_record(session_id: &str, platform: &str, staged: bool, generation: u64) -> Value {
    json!({
        "session_id": session_id, "platform": platform, "state": "pending",
        "staged": staged, "staged_at": 1, "generation": generation,
        "created_at": 1, "updated_at": 1
    })
}

#[tokio::test]
async fn handoff_request_without_a_home_route_settles_failed_instead_of_claiming_queued() {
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

    // No messaging home destination is configured in this gateway, so
    // staging cannot happen: the request must not claim `queued`, and
    // the record settles failed with the staging error visible.
    let requested = call("handoff.request", json!({"session_id":sid,"platform":"telegram"})).await.unwrap();
    assert_eq!(
        requested,
        json!({"queued": false, "session_key": sid, "platform": "telegram", "home_name": ""})
    );
    let state = call("handoff.state", json!({"session_id":sid})).await.unwrap();
    assert_eq!(state["state"], "failed", "{state}");
    assert_eq!(state["platform"], "telegram", "{state}");
    assert!(
        state["error"].as_str().unwrap().contains("no home destination"),
        "{state}"
    );

    // A repeat request after the settled failure is a fresh attempt
    // (new generation, terminal history kept), not an idempotent
    // queued replay — and it fails staging again, honestly.
    let again = call("handoff.request", json!({"session_id":sid,"platform":"telegram"})).await.unwrap();
    assert_eq!(again, requested);
    let root = gateway.shared.library.root().to_owned();
    let raw = fs::read_to_string(root.join("handoffs").join("queue.json")).unwrap();
    assert_eq!(raw.matches(&sid).count(), 2, "both generations retained: {raw}");
    assert!(raw.contains("\"generation\": 1"), "{raw}");
    assert!(raw.contains("\"generation\": 2"), "{raw}");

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

    // Seed a staged pending record (the state a successful staging
    // leaves behind; unreachable here without a home route), then the
    // watcher-side CAS settles it exactly once.
    write_handoff_queue(&gateway, json!([pending_record(&sid, "discord", true, 1)]));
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

    // A fresh request after failure is a new generation for the same
    // session+platform; with no home route its staging fails and it
    // settles failed right away (queued:false, staging error stored),
    // while the earlier terminal record stays as history.
    let requeued = call("handoff.request", json!({"session_id":sid,"platform":"discord"})).await.unwrap();
    assert_eq!(requeued["queued"], false, "{requeued}");
    let state = call("handoff.state", json!({"session_id":sid})).await.unwrap();
    assert_eq!(state["state"], "failed", "{state}");
    assert_eq!(state["platform"], "discord", "{state}");
    assert!(
        state["error"].as_str().unwrap().contains("no home destination"),
        "{state}"
    );

    // The records are durable on disk, not only in memory, and both
    // generations survive the re-queue.
    let root = gateway.shared.library.root().to_owned();
    let raw = fs::read_to_string(root.join("handoffs").join("queue.json")).unwrap();
    assert!(raw.contains(&sid), "queue file holds the record: {raw}");
    assert_eq!(raw.matches(&sid).count(), 2, "history retained: {raw}");
    gateway.shutdown().await.unwrap();

    // A restarted gateway reads the same queue back (newest wins).
    let config2 = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway2 = Gateway::start(GatewayConfig::new(dir.path(), config2)).await.unwrap();
    let local2 = peer(true);
    let restarted = gateway2.shared.dispatch("handoff.state", &json!({"session_id":sid}), &local2).await.unwrap();
    assert_eq!(restarted["state"], "failed", "{restarted}");
    assert_eq!(restarted["platform"], "discord", "{restarted}");
    assert!(
        restarted["error"].as_str().unwrap().contains("no home destination"),
        "{restarted}"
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

#[tokio::test]
async fn handoff_unknown_conflicting_and_overlong_sessions_refuse() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Handoff identity"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();

    // A session that does not exist is a typed not_found on every verb,
    // never a fabricated queued record.
    for (method, params) in [
        ("handoff.request", json!({"session_id":"no-such-session","platform":"telegram"})),
        ("handoff.state", json!({"session_id":"no-such-session"})),
        ("handoff.fail", json!({"session_id":"no-such-session","error":"x"})),
    ] {
        let refused = call(method, params).await.unwrap_err();
        assert_eq!(refused.code, 4004, "{method}: {refused:?}");
        assert_eq!(refused.data["reason"], "not_found", "{method}: {refused:?}");
    }
    // Both names supplied and disagreeing refuses before any lookup.
    let refused = call(
        "handoff.request",
        json!({"session_id":sid,"session_key":"a-different-chat","platform":"telegram"}),
    ).await.unwrap_err();
    assert_eq!(refused.code, -32602, "{refused:?}");
    // The same name under both keys is one session, accepted.
    let accepted = call(
        "handoff.state",
        json!({"session_id":sid,"session_key":sid}),
    ).await.unwrap();
    assert_eq!(accepted, json!({"state": "", "platform": "", "error": ""}));
    // An overlong identity refuses up front.
    let refused = call(
        "handoff.request",
        json!({"session_id":"x".repeat(2000),"platform":"telegram"}),
    ).await.unwrap_err();
    assert_eq!(refused.code, -32602, "{refused:?}");
    // The handlers re-check the private-local peer themselves, behind
    // the dispatch gate (direct calls, no dispatch involved).
    let remote = peer(false);
    for (method, params) in [
        ("request", json!({"session_id":sid,"platform":"telegram"})),
        ("state", json!({"session_id":sid})),
        ("fail", json!({"session_id":sid})),
    ] {
        let refused = match method {
            "request" => gateway.shared.handoff_request(&params, &remote).await,
            "state" => gateway.shared.handoff_state(&params, &remote).await,
            _ => gateway.shared.handoff_fail(&params, &remote).await,
        }
        .unwrap_err();
        assert_eq!(refused.code, 4403, "{method}: {refused:?}");
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn handoff_platform_case_and_platform_parameter_matching() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Handoff platforms"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();

    // Platform spelling is normalised once: the record, and every
    // later match, use the lowercase form.
    let requested = call("handoff.request", json!({"session_id":sid,"platform":"Telegram"})).await.unwrap();
    assert_eq!(requested["platform"], "telegram", "{requested}");
    assert_eq!(requested["queued"], false, "{requested}");
    let by_platform = call("handoff.state", json!({"session_id":sid,"platform":"TELEGRAM"})).await.unwrap();
    assert_eq!(by_platform["platform"], "telegram", "{by_platform}");
    assert_eq!(by_platform["state"], "failed", "{by_platform}");

    // Two pending platforms side by side: session-only reads see the
    // newest, platform reads see their own record, and a platform fail
    // settles only that platform's record.
    write_handoff_queue(
        &gateway,
        json!([
            pending_record(&sid, "telegram", true, 1),
            pending_record(&sid, "discord", true, 1)
        ]),
    );
    let newest = call("handoff.state", json!({"session_id":sid})).await.unwrap();
    assert_eq!(newest["platform"], "discord", "{newest}");
    let telegram = call("handoff.state", json!({"session_id":sid,"platform":"telegram"})).await.unwrap();
    assert_eq!(telegram["state"], "pending", "{telegram}");
    assert_eq!(
        call("handoff.fail", json!({"session_id":sid,"platform":"Discord","error":"gone"})).await.unwrap(),
        json!({"failed": true, "state": "failed"})
    );
    let telegram = call("handoff.state", json!({"session_id":sid,"platform":"telegram"})).await.unwrap();
    assert_eq!(telegram["state"], "pending", "{telegram}");
    let discord = call("handoff.state", json!({"session_id":sid,"platform":"discord"})).await.unwrap();
    assert_eq!(discord, json!({"state": "failed", "platform": "discord", "error": "gone"}), "{discord}");
    // A platform with no record answers the empty shape, not another
    // platform's record.
    let missing = call("handoff.state", json!({"session_id":sid,"platform":"sms"})).await.unwrap();
    assert_eq!(missing, json!({"state": "", "platform": "", "error": ""}));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn handoff_repeat_retries_staging_when_unstaged_and_trusts_staged() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Handoff retry"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();

    // Pending but never staged (a crash between persist and staging):
    // a repeat request retries staging instead of claiming queued —
    // here it fails again and settles the record.
    write_handoff_queue(&gateway, json!([pending_record(&sid, "telegram", false, 1)]));
    let retried = call("handoff.request", json!({"session_id":sid,"platform":"telegram"})).await.unwrap();
    assert_eq!(retried["queued"], false, "{retried}");
    let state = call("handoff.state", json!({"session_id":sid})).await.unwrap();
    assert_eq!(state["state"], "failed", "{state}");
    assert!(
        state["error"].as_str().unwrap().contains("no home destination"),
        "{state}"
    );

    // Pending and already staged: a repeat request is the idempotent
    // queued replay, with no second staging attempt to fail.
    write_handoff_queue(&gateway, json!([pending_record(&sid, "telegram", true, 1)]));
    let replayed = call("handoff.request", json!({"session_id":sid,"platform":"telegram"})).await.unwrap();
    assert_eq!(
        replayed,
        json!({"queued": true, "session_key": sid, "platform": "telegram", "home_name": ""})
    );
    let state = call("handoff.state", json!({"session_id":sid})).await.unwrap();
    assert_eq!(state["state"], "pending", "{state}");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn handoff_fail_error_is_bounded_and_control_free() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let sid = call("session.create", json!({"title":"Handoff error bound"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    write_handoff_queue(&gateway, json!([pending_record(&sid, "telegram", true, 1)]));

    let noisy = format!("\u{1}bad\u{7} {}", "x".repeat(600));
    assert_eq!(
        call("handoff.fail", json!({"session_id":sid,"error":noisy})).await.unwrap(),
        json!({"failed": true, "state": "failed"})
    );
    let state = call("handoff.state", json!({"session_id":sid})).await.unwrap();
    let stored = state["error"].as_str().unwrap();
    assert!(!stored.chars().any(char::is_control), "{stored:?}");
    assert_eq!(stored.chars().count(), 512, "{stored:?}");
    assert!(stored.starts_with("bad "), "{stored:?}");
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

#[test]
fn handoff_transcript_text_caps_from_the_tail_within_the_cap() {
    let turn = |prompt: String, text: String| mercury_engine::Turn {
        message_times: vec![],
        prompt,
        context: String::new(),
        attachments: vec![],
        model: "fixture".into(),
        entries: vec![mercury_engine::Entry::Assistant {
            text,
            calls: vec![],
            continuation: None,
        }],
        status: mercury_engine::Status::Complete,
    };
    let turns: Vec<_> = (0..20)
        .map(|index| {
            turn(
                format!("prompt-{index}-{}", "p".repeat(1000)),
                format!("answer-{index}-{}", "a".repeat(1000)),
            )
        })
        .collect();
    let text = handoff_transcript_text("s1", "telegram", &turns).unwrap();
    // Header counted inside the 16 KiB cap.
    assert!(text.len() <= 16 * 1024, "len {}", text.len());
    assert!(text.contains("[earlier conversation omitted]"), "{text}");
    // The newest turns survive whole; the oldest are dropped.
    assert!(text.contains("prompt-19-"), "{text}");
    assert!(text.contains("answer-19-"), "{text}");
    assert!(!text.contains("prompt-0-"), "{text}");
    // Order inside the retained tail stays chronological.
    let prompt19 = text.find("prompt-19-").unwrap();
    let answer19 = text.find("answer-19-").unwrap();
    assert!(prompt19 < answer19, "{text}");
}
