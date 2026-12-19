use super::*;
use crate::{
    ClientTurn as Scope, Peer, client_mcp_enabled as enabled, client_scope as scope, new_id,
};
use tokio::time::{Duration, timeout};

fn local() -> Peer {
    let peer = Peer {
        id: new_id(),
        events: Arc::default(),
        stop: CancellationToken::new(),
        canonical: true,
        local_native: true,
        provider_admin: true,
        verified_identity: None,
        member: None,
        principal: None,
        allow_unattached: false,
    };
    peer.events.ensure_attached("first");
    peer
}

fn server(name: &str) -> Value {
    json!({"name":name,"fingerprint":"a".repeat(64)})
}

fn params() -> Value {
    json!({"session_id":"first","client_mcp":[server("docs")]})
}

fn grant(peer: &Peer) -> Scope {
    scope(Some(peer), &params(), Some("turn")).unwrap().unwrap()
}

#[test]
fn only_a_private_attached_submit_can_bind_a_client() {
    let mut peer = local();
    assert!(enabled(&peer));
    assert!(scope(None, &json!({}), None).unwrap().is_none());
    assert!(scope(None, &params(), Some("turn")).is_err());
    assert!(scope(Some(&peer), &params(), None).is_err());
    for field in [
        json!({"queued":true}),
        json!({"session_id":"elsewhere"}),
        json!({"client_mcp":"invalid"}),
    ] {
        let mut data = params();
        data.as_object_mut()
            .unwrap()
            .extend(field.as_object().unwrap().clone());
        assert!(scope(Some(&peer), &data, Some("turn")).is_err());
    }
    peer.canonical = false;
    assert!(!enabled(&peer));
    peer.canonical = true;
    peer.local_native = false;
    assert!(scope(Some(&peer), &params(), Some("turn")).is_err());
    peer.local_native = true;
    peer.principal = Some(crate::permissions::Principal::scoped(
        "home".into(),
        crate::SessionGrant {
            actor: "reader".into(),
            sessions: ["first".into()].into_iter().collect(),
            operations: [crate::SessionOperation::Read].into_iter().collect(),
        },
    ));
    assert!(!enabled(&peer));
}

#[test]
fn names_are_bounded_and_no_transport_credentials_are_accepted() {
    let peer = local();
    let parse = |config: Value| {
        scope(
            Some(&peer),
            &json!({"session_id":"first","client_mcp":config}),
            Some("turn"),
        )
    };
    let eight: Vec<_> = (0..8).map(|n| server(&format!("docs-{n}"))).collect();
    assert_eq!(parse(json!(eight)).unwrap().unwrap().tools.len(), 8);
    assert!(
        parse(json!(
            (0..9).map(|n| server(&format!("s{n}"))).collect::<Vec<_>>()
        ))
        .is_err()
    );
    let mut command = server("tool");
    command["command"] = json!("run");
    for bad in [
        command,
        server(""),
        server("a/b"),
        server("a__b"),
        server("abcdefghijklmnopqrstu"),
        json!({"name":"a","fingerprint":"cafe"}),
        json!({"name":"a","fingerprint":"g".repeat(64)}),
    ] {
        assert!(parse(json!([bad])).is_err());
    }
    assert!(parse(json!([server("a"), server("a")])).is_err());
    assert!(parse(json!([server("abcdefghijklmnopqrst")])).is_ok());
    assert!(parse(json!([])).unwrap().unwrap().tools.is_empty());
}

#[tokio::test]
async fn only_the_same_socket_can_answer_and_every_request_is_single_use() {
    let owner = local();
    let other = local();
    let events = &owner.events;
    let binding = grant(&owner);
    let tool = &binding.tools[0];
    assert!((tool.active)());
    assert_eq!(tool.name, "docs");
    assert_eq!(tool.fingerprint, "a".repeat(64));
    let request = (tool.send)("tools/call".into(), json!({"name":"read"}));
    let handle = tokio::spawn(request);
    let next = timeout(Duration::from_secs(1), events.next())
        .await
        .unwrap();
    let call: Value = serde_json::from_str(&next).unwrap();
    assert_eq!(call["method"], "client.mcp");
    assert_eq!(
        call["params"],
        json!({"session_id":"first","submission_id":"turn","server":"docs","method":"tools/call","params":{"name":"read"}})
    );
    let mut reply = json!({"jsonrpc":"2.0","id":call["id"],"result":42});
    assert!(other.events.consume_client_reply(&reply));
    assert!(events.consume_client_reply(&json!({})));
    for invalid in [
        json!({"id":call["id"],"jsonrpc":"1.0"}),
        json!({"id":"other","jsonrpc":"2.0"}),
        json!({"jsonrpc":"2.0","method":"ping","id":call["id"]}),
    ] {
        assert!(!events.consume_client_reply(&invalid));
    }
    assert!(events.consume_client_reply(&reply));
    reply["result"] = json!(17);
    assert!(events.consume_client_reply(&reply));
    assert_eq!(handle.await.unwrap().unwrap(), 42);

    let failed = tokio::spawn((tool.send)("tools/list".into(), json!({})));
    let call: Value = serde_json::from_str(&events.next().await).unwrap();
    let error = json!({"jsonrpc":"2.0","id":call["id"],"error":{"code":-1},"result":"ignored"});
    assert!(events.consume_client_reply(&error));
    assert!(failed.await.unwrap().is_err());
}

#[tokio::test]
async fn replacement_or_disconnect_revokes_the_pending_tool_and_its_turn() {
    for disconnect in [true, false] {
        let peer = local();
        let scope = grant(&peer);
        let turn = CancellationToken::new();
        let _watch = scope.watch(turn.clone());
        let tool = &scope.tools[0];
        let response = tokio::spawn((tool.send)("tools/list".into(), json!({})));
        let _ = peer.events.next().await;
        if disconnect {
            peer.stop.cancel();
        } else {
            assert!(peer.events.attach("first", vec![]));
        }
        timeout(Duration::from_secs(1), turn.cancelled())
            .await
            .unwrap();
        assert!(
            timeout(Duration::from_secs(1), response)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert!(!(tool.active)());
        assert!((tool.send)("tools/list".into(), json!({})).await.is_err());
        let later = CancellationToken::new();
        let _watch = scope.watch(later.clone());
        assert!(later.is_cancelled());
    }
}

#[tokio::test]
async fn dropped_and_oversized_requests_never_consume_reply_capacity() {
    let peer = local();
    let scope = grant(&peer);
    let tool = &scope.tools[0];
    assert!(
        (tool.send)("tools/list".into(), json!("x".repeat(600_000)))
            .await
            .is_err()
    );
    let mut calls = Vec::new();
    for _ in 0..8 {
        calls.push(tokio::spawn((tool.send)("tools/list".into(), json!({}))));
        let _ = peer.events.next().await;
    }
    assert!((tool.send)("tools/list".into(), json!({})).await.is_err());
    for handle in calls {
        handle.abort();
        let _ = handle.await;
    }
    let state = lock(&peer.events.state);
    let stream = &state.streams["first"];
    assert!(stream.requests.pending.is_empty());
    assert_eq!(stream.bytes, 0);
}
