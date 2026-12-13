use super::*;

/// Full dispatch path against a loopback stub Portal (no live network):
/// the child process carries the fixture profile + stub base via env, so
/// no real Portal sign-in on the host can leak into the test.
// Multi-thread: the parent blocks in `Command::status` waiting for the
// child, so the stub listener needs a second worker to answer it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn billing_dispatch_reads_the_stub_portal() {
    const CHILD: &str = "MERCURY_TEST_BILLING_DISPATCH";
    const FIXTURE: &str = "MERCURY_TEST_BILLING_FIXTURE";
    if std::env::var_os(CHILD).is_none() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let home = tempfile::tempdir().unwrap();
        let token = json!({
            "access_token": "fixture-access",
            "refresh_token": "fixture-refresh",
            "inference_base_url": mercury_engine::portal::INFERENCE,
            "expires_at": chrono::Utc::now().timestamp() + 3600,
            "scope": "inference:invoke",
        });
        std::fs::write(home.path().join("portal-oauth.json"), token.to_string()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let _ = socket.read(&mut buf).await.unwrap_or(0);
                    let body = r#"{"org":{"name":"Stub Org","slug":"stub","role":"OWNER"},"balanceUsd":"12.50","cliBillingEnabled":true,"card":{"brand":"Visa","last4":"4242","resolvedVia":"subPin"}}"#;
                    let response = format!(
                        "HTTP/1.1 200 Stub\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "methods::tests::billing::billing_dispatch_reads_the_stub_portal",
            ])
            .env(CHILD, "1")
            .env(FIXTURE, home.path())
            .env("MERCURY_DATA_DIR", home.path())
            .env("MERCURY_PORTAL_BASE_URL", &base)
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let home = std::path::PathBuf::from(std::env::var_os(FIXTURE).unwrap());
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(&home, config))
        .await
        .unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let billing = shared
        .dispatch("billing.state", &json!({}), &local)
        .await
        .unwrap();
    assert_eq!(billing["ok"], true);
    assert_eq!(billing["logged_in"], true);
    assert_eq!(billing["org_name"], "Stub Org");
    assert_eq!(billing["balance_display"], "$12.50");
    assert_eq!(billing["can_charge"], true);
    // Only the validated last4 is exposed, never credential material.
    assert_eq!(billing["card"]["last4"], "4242");
    assert_eq!(billing["card"]["masked"], "Visa ····4242");
    assert!(
        !billing.to_string().contains("fixture-access"),
        "access token leaked into billing.state result"
    );
    assert!(shared
        .dispatch("billing.state", &json!({"profile": 5}), &local)
        .await
        .is_err());
    // Only `profile` is an accepted param; unknown keys refuse like the
    // sibling verbs instead of being silently ignored.
    let unknown = shared
        .dispatch("billing.state", &json!({"bogus": 1}), &local)
        .await
        .unwrap_err();
    assert_eq!(unknown.code, -32602, "{unknown:?}");
    assert!(shared
        .dispatch("billing.state", &json!({"profile": null}), &local)
        .await
        .is_ok());
    gateway.shutdown().await.unwrap();
}
