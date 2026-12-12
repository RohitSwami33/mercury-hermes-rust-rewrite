use super::*;

#[tokio::test]
async fn browser_status_reports_no_browser_and_actions_error_typed() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let remote = peer(false);
    let call = async |method: &str, params: Value, peer: &Peer| shared.dispatch(method, &params, peer).await;

    // Status is truthful on either owner connection: Mercury holds no
    // CDP browser, so nothing is ever connected.
    for peer in [&local, &remote] {
        for params in [json!({}), json!({"action": "status"}), json!({"action": null})] {
            let status = call("browser.manage", params, peer).await.unwrap();
            assert_eq!(status, json!({"connected": false, "url": null, "messages": null}), "{status}");
        }
    }

    // Connect and disconnect never fake success, and never echo the
    // caller-supplied URL back in the refusal.
    for action in ["connect", "disconnect"] {
        let refused = call(
            "browser.manage",
            json!({"action": action, "url": "http://127.0.0.1:9222/devtools/browser/secret-fixture", "session_id": "s1"}),
            &local,
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code, 4001, "{action}: {refused:?}");
        assert_eq!(refused.data["reason"], "unsupported_control", "{refused:?}");
        assert!(!refused.message.contains("secret-fixture"), "{refused:?}");
        assert!(refused.message.contains("no CDP browser"), "{refused:?}");
    }

    for params in [
        json!({"action": "attach"}),
        json!({"action": 42}),
        json!({"url": 42}),
        json!({"session_id": 42}),
        json!({"profile": 42}),
        json!({"bogus": 1}),
        json!("nope"),
    ] {
        let refused = call("browser.manage", params.clone(), &local).await.unwrap_err();
        assert_eq!(refused.code, -32602, "{params}: {refused:?}");
    }
    gateway.shutdown().await.unwrap();
}
