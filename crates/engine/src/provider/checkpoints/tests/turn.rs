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
        .request_stream(&mut initial(), None, true, None, false, |_| Ok(()))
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
        assert_eq!(plan.requires_checkpoint(retry), !retry);
        assert!(!Local.requires_checkpoint(retry));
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

#[tokio::test]
async fn a_late_opt_out_refits_plain_text_before_the_first_turn_post() {
    let budget = 8192;
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::open(root.path()).unwrap();
    session.settings.subscription_compaction = true;
    let mut owner = provider("fixture");
    let mut route = owner.continuation_route();
    let continuation = responses_reasoning::capture(route.as_deref().unwrap(), vec![item("sealed")]);
    session.history = serde_json::from_value(json!({
        "version": 1, "turns": [
            {"prompt":"Earlier","model":"local","status":{"state":"complete"},
             "entries":[Entry::Assistant { text: "long ".repeat(40_000), calls: vec![], continuation }]},
            {"prompt":"Next question","model":"local","status":{"state":"complete"},"entries":[]}
        ]
    })).unwrap();
    let plan = TurnCompaction::begin(&session, Native, &TurnControls::default(), &mut owner, budget);
    assert_eq!(plan, Replay);
    let mut messages = provider::conversation_messages(&session.history, root.path(), route.as_deref()).unwrap();
    assert!(crate::context::estimate(&messages, &[]) > budget);
    // The turn loop drafts a reply after building the request, before the late settings check.
    session.history.turns[1].entries.push(Entry::Assistant {
        text: String::new(), calls: vec![], continuation: None,
    });
    assert_eq!(plan.for_request(&mut owner, false, false), Local);
    let required = plan.requires_checkpoint(false);
    assert!(required);
    let reply = owner.stream_with_replay(messages.clone(), &[], route.as_deref(), required, |_| Ok(())).await;
    let reason = RefitRequired::pending(&reply, false, false).unwrap();
    assert_eq!(reason, RefitRequired::Unavailable);

    let log = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = Arc::clone(&log);
    let app = Router::new().route("/responses", post(move |Json(body): Json<Value>| {
        let seen = Arc::clone(&seen);
        async move {
            seen.lock().unwrap().push(body);
            let delta = json!({"type":"response.output_text.delta","delta":"Saved summary."});
            let end = json!({"type":"response.completed","response":{"output":[]}});
            ([("content-type","text/event-stream")], format!("data: {delta}\n\ndata: {end}\n\n"))
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    let mut local = Provider::new(Config {
        base_url: base.clone(), model: "local".into(), api_key: "fixture".into(), ..Default::default()
    }).unwrap();
    local.protocol = Protocol::Responses;
    local.endpoint = format!("{base}/responses").parse().unwrap();

    let (events, _rx) = async_channel::unbounded();
    session.refit_checkpoint(reason, &mut route, 1, &mut local, &mut messages, &[], budget, &events, true)
        .await.unwrap();
    local.stream_with_replay(messages, &[], route.as_deref(), plan.requires_checkpoint(true), |_| Ok(())).await.unwrap();
    let requests = log.lock().unwrap();
    let turn_requests: Vec<_> = requests.iter().filter(|body| body.to_string().contains("Next question")).collect();
    assert_eq!(turn_requests.len(), 1);
    let sent = turn_requests[0];
    assert!(crate::context::estimate(sent["input"].as_array().unwrap(), &[]) <= budget);
    assert!(sent.get("context_management").is_none());
    assert!(!sent.to_string().contains("encrypted_content"));
    server.abort();
}

#[tokio::test]
async fn a_checkpoint_with_an_unpaired_tail_is_rejected_before_sending() {
    let owner = provider("fixture");
    let route = owner.continuation_route();
    let mut body = initial();
    body["model"] = json!(owner.config.model);
    body["input"].as_array_mut().unwrap().extend([
        item("sealed"),
        json!({"type":"function_call","call_id":"unpaired","name":"tool","arguments":"{}"}),
    ]);
    let reply = owner.request_stream(&mut body, route.as_deref(), true, None, true, |_| Ok(())).await;
    assert_eq!(RefitRequired::pending(&reply, false, false), Some(RefitRequired::Unavailable));
}

#[test]
fn only_the_first_unstreamed_checkpoint_failure_can_restart_a_request() {
    use RefitRequired::{CredentialChanged, Rejected};
    assert_eq!(
        CredentialChanged.to_string(),
        "Checkpoint no longer matches the active credential"
    );
    assert_eq!(
        Rejected.to_string(),
        "Provider rejected subscription compaction"
    );
    for reason in [Rejected, CredentialChanged] {
        let reply: anyhow::Result<()> = Err(reason.into());
        assert_eq!(RefitRequired::pending(&reply, false, false), Some(reason));
        for (streamed, retried) in [(true, false), (false, true), (true, true)] {
            assert_eq!(RefitRequired::pending(&reply, streamed, retried), None);
        }
    }
    assert_eq!(RefitRequired::pending(&Ok(()), false, false), None);
    let other: anyhow::Result<()> = Err(anyhow::anyhow!("unrelated"));
    assert_eq!(RefitRequired::pending(&other, false, false), None);
}

pub(super) async fn rejected_replay_is_refitted_before_the_next_post(mut history: History) {
    let budget = 8192;
    let mut owner = provider("fixture-a");
    owner.configure_compaction(true, budget);
    let mut route = owner.continuation_route();
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::open(root.path()).unwrap();
    let entries = &mut history.turns[0].entries;
    let Entry::Tool { result, .. } = &mut entries[1] else {
        panic!()
    };
    *result = "long".repeat(48_000);
    let Entry::Assistant { continuation, .. } = &mut entries[2] else {
        panic!()
    };
    *continuation = responses_reasoning::capture(
        route.as_deref().unwrap(),
        vec![
            item("covering-seal"),
            json!({"type":"message","content":[{"type":"output_text","text":"It was noon."}]}),
        ],
    );
    session.history = history;
    let mut messages =
        provider::conversation_messages(&session.history, root.path(), route.as_deref()).unwrap();
    assert!(crate::context::estimate(&messages, &[]) > budget);
    let mut raw = owner.stream_body(&messages, &[]).unwrap();
    let attempt = prepare(&owner, &mut raw).unwrap();
    assert!(attempt.replayed);

    let log = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = Arc::clone(&log);
    let app = Router::new().route(
        "/responses",
        post(move |Json(body): Json<Value>| {
            let seen = Arc::clone(&seen);
            async move {
                let mut requests = seen.lock().unwrap();
                requests.push(body);
                if requests.len() == 1 {
                    (
                        reqwest::StatusCode::BAD_REQUEST,
                        Json(json!({"error":{"message":"unsupported context_management"}})),
                    )
                } else {
                    (reqwest::StatusCode::OK, Json(json!({})))
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = format!("http://{}/responses", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    let request = owner.post(&local, &attempt.wire, "text/event-stream", "fixture-a");
    let failure = Provider::send_request(request, true, owner.config.kind)
        .await
        .unwrap_err()
        .downcast::<ProviderFailure>()
        .unwrap();
    let reply = attempt
        .check_rejection(&failure)
        .map_err(anyhow::Error::from);
    let reason = RefitRequired::pending(&reply, false, false).unwrap();
    assert_eq!(reason, RefitRequired::Rejected);
    assert_eq!(RefitRequired::pending(&reply, false, true), None);
    let (events, _rx) = async_channel::unbounded();
    session
        .refit_checkpoint(
            reason,
            &mut route,
            1,
            &mut owner,
            &mut messages,
            &[],
            budget,
            &events,
            true,
        )
        .await
        .unwrap();
    assert!(route.is_none());
    assert!(!provider("fixture-a").can_replay_checkpoint(&session.history));
    owner.configure_compaction(true, budget);
    let mut body = owner.stream_body(&messages, &[]).unwrap();
    assert!(prepare(&owner, &mut body).is_none());
    let request = owner.post(&local, &body, "text/event-stream", "fixture-a");
    Provider::send_request(request, true, owner.config.kind)
        .await
        .unwrap();
    let requests = log.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0]["context_management"].is_array());
    assert_eq!(requests[0]["input"][0], item("covering-seal"));
    for sent in requests.iter() {
        assert!(crate::context::estimate(sent["input"].as_array().unwrap(), &[]) <= budget);
    }
    let retry = &requests[1];
    assert!(retry.get("context_management").is_none());
    assert!(!retry.to_string().contains("encrypted_content"));
    assert!(retry.to_string().contains("Next question"));
    server.abort();
}
