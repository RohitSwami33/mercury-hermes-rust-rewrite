use super::*;
use crate::permissions::{Principal, SessionGrant, SessionOperation};
use crate::{Approval, ApprovalAction, Clarification};
use crate::socket_tests::prompt_identity;

async fn started_gateway() -> (tempfile::TempDir, RunningGateway) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config))
        .await
        .unwrap();
    (dir, gateway)
}

async fn created_session(shared: &std::sync::Arc<Shared>) -> String {
    let local = peer(true);
    shared
        .dispatch("session.create", &json!({"title": "Prompt session"}), &local)
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn request_answer_settles_clarification_by_id_across_sessions() {
    let (_dir, gateway) = started_gateway().await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    created_session(shared).await;
    let holder = created_session(shared).await;

    let (send, recv) = async_channel::bounded(1);
    {
        let session = shared.session(&holder).await.unwrap();
        let identity = prompt_identity(shared, &session);
        lock(&session.view).clarifications.insert(
            "req-clarify".into(),
            Clarification {
                identity,
                payload: json!({"kind": "clarification", "request_id": "req-clarify"}),
                expires_ms: i64::MAX,
                answer: send,
            },
        );
    }

    // A scoped peer is refused at the grant gate and the prompt stays open.
    let grant = SessionGrant {
        actor: "delegated".into(),
        sessions: [holder.clone()].into(),
        operations: [SessionOperation::Control].into(),
    };
    let scoped = Peer {
        principal: Some(Principal::scoped(shared.profile_id.clone(), grant)),
        ..peer(true)
    };
    let refused = shared
        .dispatch(
            "request.answer",
            &json!({"id": "req-clarify", "result": {"answer": "scoped"}}),
            &scoped,
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, 4403);
    assert!(recv.try_recv().is_err(), "refused settle must not answer");

    // A non-canonical peer cannot use the native turn-control door.
    let legacy = Peer {
        canonical: false,
        ..peer(true)
    };
    let refused = shared
        .dispatch(
            "request.answer",
            &json!({"id": "req-clarify", "result": {"answer": "legacy"}}),
            &legacy,
        )
        .await
        .unwrap_err();
    assert!(refused.message.contains("native gateway protocol"), "{refused:?}");

    // Unknown ids answer expired as a result, never an RPC error.
    let unknown = call("request.answer", json!({"id": "req-missing", "result": {"answer": "x"}}))
        .await
        .unwrap();
    assert_eq!(unknown, json!({"status": "expired"}));

    // Malformed results refuse without settling: the prompt stays open.
    for result in [
        json!({}),
        json!({"answer": ""}),
        json!({"answer": 7}),
        json!({"answers": {"q1": "one", "q2": "two"}}),
        json!({"answers": {"q1": null}}),
        json!({"answers": {"q1": 7, "q2": "two"}}),
        json!({"answers": {"q1": "one", "q2": 7}}),
    ] {
        assert!(
            call("request.answer", json!({"id": "req-clarify", "result": result}))
                .await
                .is_err()
        );
        assert!(recv.try_recv().is_err(), "malformed result settled the prompt");
    }

    // A one-entry stock answers map settles the single Mercury question.
    let settled = call(
        "request.answer",
        json!({"id": "req-clarify", "result": {"answers": {"q1": "batch answer"}}}),
    )
    .await
    .unwrap();
    assert_eq!(settled, json!({"status": "ok"}));
    assert_eq!(recv.try_recv(), Ok("batch answer".to_owned()));

    // Settled ids are expired from then on.
    let again = call("request.answer", json!({"id": "req-clarify", "result": {"answer": "late"}}))
        .await
        .unwrap();
    assert_eq!(again, json!({"status": "expired"}));

    // An expired pending entry also answers expired, never an error.
    let (send, _recv) = async_channel::bounded(1);
    {
        let session = shared.session(&holder).await.unwrap();
        let identity = prompt_identity(shared, &session);
        lock(&session.view).clarifications.insert(
            "req-stale".into(),
            Clarification {
                identity,
                payload: json!({}),
                expires_ms: 0,
                answer: send,
            },
        );
    }
    let stale = call("request.answer", json!({"id": "req-stale", "result": {"answer": "late"}}))
        .await
        .unwrap();
    assert_eq!(stale, json!({"status": "expired"}));

    // Missing or mistyped params are RPC errors, checked before any lookup.
    assert!(call("request.answer", json!({"result": {}})).await.is_err());
    assert!(call("request.answer", json!({"id": "req-stale"})).await.is_err());
    assert!(
        call("request.answer", json!({"id": "req-stale", "result": ["answer"]}))
            .await
            .is_err()
    );
    let session = shared.session(&holder).await.unwrap();
    lock(&session.view).running = false;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn request_answer_respects_deny_only_and_replays_one_expiry() {
    let (_dir, gateway) = started_gateway().await;
    let shared = &gateway.shared;
    let sid = created_session(shared).await;
    let live = shared.session(&sid).await.unwrap();
    let first = peer(true);
    first.subscribe(&live, &sid);
    let identity = prompt_identity(shared, &live);
    // Ordinary text received before the reset question is queued as a prompt.
    let input = shared.dispatch("prompt.submit", &json!({
        "session_id":sid,"text":"yes","submission_id":"before-reset","queued":true
    }), &first).await.unwrap();
    let (answer, decision) = async_channel::bounded(1);
    let viewer = peer(true);
    viewer.subscribe(&live, &sid);
    let cursor = {
        let mut view = lock(&live.view);
        view.approvals.insert("reset".into(), Approval {
            payload: json!({"prompt_id":"reset","choices":["deny"]}),
            action: ApprovalAction::Tool(answer),
            tool: Some("fixture_tool".into()),
            expires_ms: i64::MAX,
            timeout: CancellationToken::new(),
            identity: Some(identity.clone()),
        });
        json!({"session_id":sid,"last_sequence":view.sequence,"replay_epoch":view.replay_epoch})
    };
    let answer = |choice: &str| json!({"id":"reset","result":{"choice":choice}});
    for choice in ["yes", "once"] {
        assert!(shared.dispatch("request.answer", &answer(choice), &first).await.is_err());
    }
    let allow = json!({"session_id":sid,"prompt_id":"reset","choice":"once",
        "execution_generation":identity.execution_generation});
    assert!(shared.dispatch("approval.respond", &allow, &first).await.is_err());
    assert!(decision.try_recv().is_err());
    first.unsubscribe(&live, &sid);
    lock(&live.view).approvals.get_mut("reset").unwrap().expires_ms = 0;
    shared.expire_tool_approval(&live, &sid, &mut lock(&live.view), "reset");
    let next = peer(true);
    next.subscribe(&live, &sid);
    let late = shared.dispatch("request.answer", &answer("once"), &next).await.unwrap();
    assert_eq!(late["status"], "expired");
    shared.expire_tool_approval(&live, &sid, &mut lock(&live.view), "reset");
    assert_eq!(decision.try_recv(), Ok(false));
    assert!(decision.try_recv().is_err());
    let frame = tokio::time::timeout(std::time::Duration::from_secs(2), viewer.events.next()).await.unwrap();
    let seen: Value = serde_json::from_str(&frame).unwrap();
    let replay = shared.dispatch("session.events.since", &cursor, &next).await.unwrap();
    assert_eq!(replay["events"], json!([seen["params"]]));
    assert_eq!(seen["params"]["type"], "approval.settled");
    assert_eq!(seen["params"]["payload"]["status"], "expired");
    {
        let mut view = lock(&live.view);
        let row = view.authority.receipts.iter().find(|row| input["admission_id"] == row.id).unwrap();
        assert_eq!((row.text.as_str(), row.status.as_str()), ("yes", "queued"));
        view.running = false;
    }
    drop(live);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn request_answer_settles_tool_approval_by_choice() {
    let (_dir, gateway) = started_gateway().await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let sid = created_session(shared).await;

    let (once_send, once_recv) = async_channel::bounded(1);
    let (deny_send, deny_recv) = async_channel::bounded(1);
    let (keep_send, keep_recv) = async_channel::bounded(1);
    {
        let session = shared.session(&sid).await.unwrap();
        let identity = prompt_identity(shared, &session);
        let mut view = lock(&session.view);
        for (id, send) in [
            ("tool-once", once_send),
            ("tool-deny", deny_send),
            ("tool-keep", keep_send),
        ] {
            view.approvals.insert(
                id.into(),
                Approval {
                    payload: json!({"prompt_id": id,"choices":["once","deny"]}),
                    action: ApprovalAction::Tool(send),
                    tool: Some("fixture_tool".into()),
                    expires_ms: i64::MAX,
                    timeout: CancellationToken::new(),
                    identity: Some(identity.clone()),
                },
            );
        }
        view.approvals.insert(
            "identity-review".into(),
            Approval {
                payload: json!({"prompt_id": "identity-review"}),
                action: ApprovalAction::Identity {
                    peer: "other-peer".into(),
                    apply: Box::new(|| Ok(())),
                },
                tool: None,
                expires_ms: i64::MAX,
                timeout: CancellationToken::new(),
                identity: None,
            },
        );
    }

    // A result without a choice, or with a choice this gateway does not
    // offer, refuses and leaves the approval pending.
    assert!(
        call("request.answer", json!({"id": "tool-once", "result": {}}))
            .await
            .is_err()
    );
    let refused = call(
        "request.answer",
        json!({"id": "tool-keep", "result": {"choice": "always"}}),
    )
    .await
    .unwrap_err();
    assert!(refused.message.contains("once and deny"), "{refused:?}");
    assert!(once_recv.try_recv().is_err());
    assert!(keep_recv.try_recv().is_err());

    let settled = call(
        "request.answer",
        json!({"id": "tool-once", "result": {"choice": "once"}}),
    )
    .await
    .unwrap();
    assert_eq!(settled, json!({"status": "ok"}));
    assert_eq!(once_recv.try_recv(), Ok(true));

    let declined = call(
        "request.answer",
        json!({"id": "tool-deny", "result": {"choice": "deny"}}),
    )
    .await
    .unwrap();
    assert_eq!(declined, json!({"status": "ok"}));
    assert_eq!(deny_recv.try_recv(), Ok(false));

    // Identity-review approvals are bound to the peer that opened them, so
    // they do not settle by id and stay pending for their owner.
    let review = call(
        "request.answer",
        json!({"id": "identity-review", "result": {"choice": "once"}}),
    )
    .await
    .unwrap();
    assert_eq!(review, json!({"status": "expired"}));

    // Closing the engine receiver during adapter persistence must leave the
    // request available to the one expiry handler, without a resolved event.
    let live = shared.session(&sid).await.unwrap();
    let generation = lock(&live.view).generation;
    let result = shared.answer_prompt_checked(&live, "tool-keep", generation, &crate::messaging::Response::Approve,
        None, &crate::EffectActor::operator(None), || {
            keep_recv.close();
            Ok(())
        });
    assert_eq!(result.unwrap_err().data["reason"], "prompt_stale");
    {
        let session = shared.session(&sid).await.unwrap();
        let mut view = lock(&session.view);
        assert!(view.approvals.contains_key("identity-review"));
        assert!(view.approvals.contains_key("tool-keep"));
        assert!(!view.approvals.contains_key("tool-once"));
        view.approvals.get_mut("tool-keep").unwrap().expires_ms = 0;
        shared.end_tool_approvals(&live, &sid, &mut view, &json!("complete"));
        shared.expire_tool_approval(&live, &sid, &mut view, "tool-keep");
        let decisions: Vec<_> = view.replay_after(0)
            .filter(|event| event["payload"]["request_id"] == "tool-keep").collect();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0]["payload"]["status"], "expired");
        view.running = false;
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
// The view guard below is held across awaits on purpose: it blocks the
// spawned handler inside its per-session scan so the test controls
// exactly when the stale-Arc race settles.
#[allow(clippy::await_holding_lock)]
async fn request_answer_expires_a_stale_session_arc_without_settling() {
    let (_dir, gateway) = started_gateway().await;
    let shared = &gateway.shared;
    let local = peer(true);
    let sid = created_session(shared).await;
    let other = created_session(shared).await;

    let (send, recv) = async_channel::bounded(1);
    let holder = shared.session(&sid).await.unwrap();
    let identity = prompt_identity(shared, &holder);
    lock(&holder.view).clarifications.insert(
        "req-stale-arc".into(),
        Clarification {
            identity,
            payload: json!({"kind": "clarification", "request_id": "req-stale-arc"}),
            expires_ms: i64::MAX,
            answer: send,
        },
    );

    // Hold the holder's view lock so the handler blocks inside its
    // per-session scan, then replace its live-table entry with another
    // session's Arc (the close + reopen shape): the handler's snapshot
    // Arc is stale by the time it would settle.
    let view_guard = lock(&holder.view);
    let shared_clone = shared.clone();
    let settle = tokio::spawn(async move {
        shared_clone
            .dispatch(
                "request.answer",
                &json!({"id": "req-stale-arc", "result": {"answer": "late"}}),
                &local,
            )
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let replacement = shared.session(&other).await.unwrap();
    shared.sessions.lock().await.insert(sid.clone(), replacement);
    drop(view_guard);

    let result = settle.await.unwrap().unwrap();
    assert_eq!(result, json!({"status": "expired"}));
    assert!(recv.try_recv().is_err(), "stale Arc prompt must not settle");
    gateway.shutdown().await.unwrap();
}
