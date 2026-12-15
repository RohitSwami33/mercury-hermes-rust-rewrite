use super::*;

async fn groups_gateway() -> (tempfile::TempDir, RunningGateway) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config))
        .await
        .unwrap();
    (dir, gateway)
}

#[tokio::test]
async fn groups_capabilities_describe_the_local_gateway_honestly() {
    let (_dir, gateway) = groups_gateway().await;
    let local = peer(true);
    let caps = gateway
        .shared
        .dispatch("groups.capabilities", &json!({}), &local)
        .await
        .unwrap();
    assert_eq!(caps["protocol_version"], 0);
    assert_eq!(caps["driver"], false);
    assert_eq!(caps["persistent_process"], false);
    assert_eq!(
        caps["authority_gateway_id"],
        gateway.shared.profile_id.as_str()
    );
    assert_eq!(caps["room_link"]["enabled"], false);
    assert_eq!(caps["features"], json!([]));
    let methods: Vec<&str> = caps["methods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|method| method.as_str().unwrap())
        .collect();
    assert!(methods.contains(&"groups.capabilities"));
    assert!(!methods.contains(&"groups.send"));
    assert_eq!(caps["max_log_limit"], 0);
    assert_eq!(caps["seatable_profiles"], Value::Null);

    // The hosted-room verbs stay refused: no room log, authority or task
    // substrate exists behind the local group registry.
    for method in [
        "groups.send",
        "groups.state",
        "groups.context",
        "groups.log",
        "groups.stop",
        "groups.continue",
        "groups.retry",
        "groups.rename",
        "groups.disband",
        "groups.approve",
        "groups.promote",
        "groups.demote",
        "groups.discard",
        "groups.replicate",
        "groups.replica_state",
    ] {
        let error = gateway
            .shared
            .dispatch(method, &json!({"room_id": "room-1"}), &local)
            .await
            .unwrap_err();
        assert_eq!(error.code, -32601, "{method}: {error:?}");
    }
}
