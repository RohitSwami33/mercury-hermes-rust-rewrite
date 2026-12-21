use super::*;
use mercury_gateway_core::{Gateway, GatewayConfig};
use reqwest::StatusCode;
use serde_json::json;

const BASE: &str = "http://127.0.0.1:1234/profiles/local/";
const HEX: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191A1B1C1D1E1F";

fn binding(session: &str, generation: u64) -> Value {
    json!({"session_id": session, "route_generation": generation, "token_sha256": HEX})
}

fn configured(home: &Path, settings: Value) -> Result<Adapter> {
    fs::write(home.join("a2a.json"), settings.to_string())?;
    load(home, BASE)
}

#[test]
fn bindings_decode_exactly_32_hex_bytes() {
    let mut peer = binding("chat", 2);
    let parsed: Binding = serde_json::from_value(peer.clone()).unwrap();
    assert_eq!(parsed.token_sha256, std::array::from_fn(|i| i as u8));
    assert!(!parsed.hosted_room);
    for invalid in [
        HEX[..62].to_owned(),
        format!("{HEX}00"),
        format!("{}gg", &HEX[..62]),
        format!("€{}", &HEX[3..]),
    ] {
        peer["token_sha256"] = json!(invalid);
        assert!(serde_json::from_value::<Binding>(peer.clone()).is_err());
    }
}

#[test]
fn missing_or_empty_settings_disable_both_directions_but_load_errors_propagate() -> Result<()> {
    let home = tempfile::tempdir()?;
    for adapter in [
        load(home.path(), BASE)?,
        configured(home.path(), json!({}))?,
    ] {
        assert!(!adapter.routes.has_routes());
        assert!(adapter.forward.is_none());
    }
    // An embedded NUL makes open fail even when the test runs with elevated permissions.
    let invalid_path = load(Path::new("bad\0profile"), BASE).err().unwrap();
    let error = invalid_path.downcast::<std::io::Error>()?;
    assert_ne!(error.kind(), std::io::ErrorKind::NotFound);
    let invalid = configured(home.path(), json!({"unexpected": true}));
    assert_eq!(
        invalid.err().unwrap().to_string(),
        "Invalid A2A profile settings"
    );
    Ok(())
}

#[test]
fn inbound_requires_a_handoff_and_distinct_peer_digests() -> Result<()> {
    let home = tempfile::tempdir()?;
    let inbound = |peers: Value| configured(home.path(), json!({"inbound": peers}));
    for peer in [binding("  ", 2), binding("chat", 1), binding("chat", 0)] {
        let error = inbound(json!([peer])).err().unwrap();
        assert_eq!(error.to_string(), "A2A requires a handed-off session");
    }
    let mut other = binding("other", 3);
    other["token_sha256"] = json!(HEX.to_lowercase());
    let duplicate = inbound(json!([binding("chat", 2), other])).err().unwrap();
    assert_eq!(
        duplicate.to_string(),
        "A2A tokens must identify a single peer route"
    );
    other["token_sha256"] = json!("ab".repeat(32));
    let adapter = inbound(json!([binding("chat", 2), other]))?;
    assert!(adapter.routes.has_routes());
    assert!(adapter.forward.is_none());
    Ok(())
}

#[tokio::test]
async fn outbound_only_validates_names_and_dispatches_configured_peers() -> Result<()> {
    let home = tempfile::tempdir()?;
    let remote = json!({"url": BASE, "token_file": "worker.token"});
    let outbound = |peers: Value| configured(home.path(), json!({"outbound": peers}));
    let unnamed = outbound(json!({" ": remote})).err().unwrap();
    assert_eq!(unnamed.to_string(), "Missing A2A peer name");
    assert!(outbound(json!({"worker": {"url":"invalid", "token_file":"worker.token"}})).is_err());

    let adapter = outbound(json!({"worker": remote}))?;
    assert!(!adapter.routes.has_routes());
    let forward = adapter.forward.unwrap();
    for (request, reason) in [
        (json!({}), "Missing peer"),
        (json!({"peer": "other"}), "Unknown peer"),
        (json!({"peer": "worker"}), "Missing method"),
        (
            json!({"peer": "worker", "method": "Discover", "params": 1}),
            "invalid discovery parameters",
        ),
        (
            json!({"peer": "worker", "method": "Discover"}),
            "A2A token unavailable",
        ),
    ] {
        assert_eq!(forward(&request).await.unwrap_err().to_string(), reason);
    }
    Ok(())
}

#[test]
fn card_keeps_the_profile_mount_and_requires_a_clean_https_override() -> Result<()> {
    let local = card(BASE, None)?;
    assert_eq!(local.supported_interfaces[0].url, format!("{BASE}a2a"));
    for invalid in [
        "http://example.test/profile",
        "https://user@example.test/profile",
        "https://:pass@example.test/profile",
        "https://example.test/profile?q=1",
        "https://example.test/profile#fragment",
    ] {
        assert!(card(BASE, Some(invalid)).is_err(), "{invalid}");
    }
    Ok(())
}

#[tokio::test]
async fn mounted_card_and_rpc_enforce_the_configured_profile_and_512_kib_limit() -> Result<()> {
    let home = tempfile::tempdir()?;
    let profile = "https://example.test/profiles/worker/";
    fs::write(
        home.path().join("a2a.json"),
        json!({"inbound": [binding("chat", 2)], "public_url": profile}).to_string(),
    )?;
    let mut config = GatewayConfig::new(home.path(), Default::default());
    config.provider.base_url = "http://127.0.0.1:1/v1".into();
    config.peer_adapter = Some(load);
    let gateway = Gateway::start(config).await?;
    let base = gateway.http_url();
    let client = reqwest::Client::builder().no_proxy().build()?;
    let card: Value = client
        .get(format!("{base}/.well-known/agent-card.json"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let interface = &card["supportedInterfaces"][0];
    assert_eq!(interface["url"], format!("{profile}a2a"));
    assert_eq!(interface["protocolBinding"], "JSONRPC");
    assert_eq!(card["skills"][0]["id"], "chat");
    assert_eq!(
        card["securitySchemes"]["bearer"]["httpAuthSecurityScheme"]["scheme"],
        "bearer"
    );

    // At the limit the request reaches the handler. One more byte is rejected by the router.
    for (size, status) in [
        (524_288, StatusCode::UNAUTHORIZED),
        (524_289, StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let response = client
            .post(format!("{base}/a2a"))
            .body(vec![b' '; size])
            .send()
            .await?;
        assert_eq!(response.status(), status, "{size} bytes");
    }
    gateway.shutdown().await
}
