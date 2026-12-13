use super::*;
use crate::{Session, SessionInput, TurnCompaction, TurnControls};
use SessionInput::{Channel, Native, TextOnly};
use TurnCompaction::{Local, Replay};

#[tokio::test]
async fn a_plain_responses_stream_cannot_inject_a_checkpoint() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route("/responses", post(|| async {
        let event = json!({"type":"response.completed","response":{"output":[
            item("unexpected"),
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"Ready"}]}
        ]}});
        ([("content-type","text/event-stream")], format!("data: {event}\n\n"))
    }));
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    let mut local = Provider::new(Config {
        base_url: base.clone(),
        model: "local".into(),
        api_key: "fixture".into(),
        ..Default::default()
    })
    .unwrap();
    local.protocol = Protocol::Responses;
    local.endpoint = format!("{base}/responses").parse().unwrap();
    let (output, _) = local
        .request_stream(&mut initial(), None, true, None, |_| Ok(()))
        .await
        .unwrap();
    server.abort();
    assert_eq!(output.response_items.len(), 1);
    assert_eq!(output.response_items[0]["type"], "message");
}

#[test]
fn a_different_managed_service_cannot_enable_subscription_checkpoints() {
    let mut owner = provider("fixture");
    let other = accounts::provider("xai-oauth").unwrap();
    owner.config.base_url = other.base_url.into();
    owner.unresolved.as_mut().unwrap().base_url = other.base_url.into();
    owner.endpoint = format!("{}/responses", other.base_url).parse().unwrap();
    owner.configure_compaction(true, 96_000);
    assert!(prepare(&owner, &mut initial()).is_none());
}

#[test]
fn a_changed_grant_or_route_drops_sealed_items_and_keeps_readable_input() {
    let owner = provider("fixture");
    let scope = owner.continuation_route().unwrap();
    let mut credential = RequestCredential::borrowed("fixture".into());
    credential.grant = Some("fixture-grant".into());
    let mut body = initial();
    let mut attempt = prepare(&owner, &mut body);
    let wire = &attempt.as_ref().unwrap().wire;
    assert_eq!(wire["model"], "local");
    assert_eq!(wire["store"], false);
    body["previous_response_id"] = json!("old");
    body["input"][0]["id"] = json!("message-id");
    body["input"].as_array_mut().unwrap().extend([
        json!({"type":"reasoning","encrypted_content":"private"}),
        item("sealed"),
    ]);
    let saved = body.clone();
    owner
        .revalidate_replay(&mut body, &mut attempt, Some(&scope), &scope, &credential)
        .unwrap();
    assert!(attempt.is_some());
    assert_eq!(body, saved);
    credential.grant = Some("new-grant".into());
    owner
        .revalidate_replay(&mut body, &mut attempt, Some(&scope), &scope, &credential)
        .unwrap();
    assert!(attempt.is_none());
    assert_eq!(body, initial());
    body = saved;
    owner
        .revalidate_replay(&mut body, &mut attempt, Some("other"), &scope, &credential)
        .unwrap();
    assert_eq!(body, initial());
}

#[test]
fn only_an_opted_in_personal_interactive_turn_can_request_a_checkpoint() {
    let profile = tempfile::tempdir().unwrap();
    let mut session = Session::open(profile.path()).unwrap();
    let mut controls = TurnControls::default();
    let allowed = |session: &Session, input, controls: &TurnControls| {
        let mut owner = provider("fixture");
        // A first request has no saved checkpoint yet. It must keep local
        // limits even when the provider is asked to issue one.
        assert_eq!(
            TurnCompaction::begin(session, input, controls, &mut owner, 96_000),
            Local
        );
        prepare(&owner, &mut initial()).is_some()
    };
    assert!(!allowed(&session, Native, &controls));
    session.settings.subscription_compaction = true;
    assert!(allowed(&session, Native, &controls));
    assert!(!allowed(&session, Channel, &controls));
    assert!(!allowed(&session, TextOnly, &controls));

    session.scheduled = true;
    assert!(!allowed(&session, Native, &controls));
    session.scheduled = false;
    session.child = true;
    assert!(!allowed(&session, Native, &controls));
    session.child = false;
    controls.unattended = true;
    assert!(!allowed(&session, Native, &controls));
    controls.unattended = false;
    controls.volatile_history = true;
    assert!(!allowed(&session, Native, &controls));
    controls.volatile_history = false;
    assert!(allowed(&session, Native, &controls));
    session.set_bot_chat("worker".into());
    assert!(!allowed(&session, Native, &controls));
}

#[test]
fn only_local_input_over_the_exact_limit_needs_a_summary() {
    for (size, due) in [(8191, false), (8192, false), (8193, true)] {
        assert_eq!(Local.needs_summary(size, 8192), due);
        assert!(!Replay.needs_summary(size, 8192));
    }
}

#[test]
fn retry_or_opt_out_requires_readable_input_and_disables_server_compaction() {
    let profile = tempfile::tempdir().unwrap();
    let mut session = Session::open(profile.path()).unwrap();
    session.settings.subscription_compaction = true;
    let controls = TurnControls::default();
    let mut owner = provider("fixture");
    let scope = owner.continuation_route().unwrap();
    let continuation = responses_reasoning::capture(&scope, vec![item("sealed")]);
    session.history = serde_json::from_value(json!({
        "version": 1, "turns": [{"prompt": "Earlier", "model": "m",
            "status": {"state": "complete"},
            "entries": [Entry::Assistant {
                text: "Saved".into(), calls: vec![], continuation,
            }]
        }]
    }))
    .unwrap();

    for (opt_in, retry, expected) in [
        (true, false, Replay),
        (false, false, Local),
        (true, true, Local),
        (false, true, Local),
    ] {
        let plan = TurnCompaction::begin(&session, Native, &controls, &mut owner, 96_000);
        assert_eq!(plan, Replay);
        assert_eq!(plan.for_request(&mut owner, opt_in, retry), expected);
        let mut input = initial();
        let mut readable = input.clone();
        input["input"]
            .as_array_mut()
            .unwrap()
            .insert(0, item("sealed"));
        let request = prepare(&owner, &mut input);
        assert_eq!(request.is_some(), expected == Replay);
        assert_eq!(input, readable);
        assert_eq!(prepare(&owner, &mut readable).is_some(), expected == Replay);
    }
}
