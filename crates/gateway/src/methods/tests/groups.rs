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

#[tokio::test]
async fn i18n_catalog_resolves_unknown_languages_to_en_with_an_empty_layer() {
    let (_dir, gateway) = groups_gateway().await;
    let local = peer(true);
    let call = async |params: Value| {
        gateway
            .shared
            .dispatch("i18n.catalog", &params, &local)
            .await
    };
    let english = call(json!({"lang": "en"})).await.unwrap();
    assert_eq!(english, json!({"lang": "en", "surface": "core", "messages": {}}));
    let upper = call(json!({"lang": "EN", "surface": "desktop"})).await.unwrap();
    assert_eq!(upper["lang"], "en");
    assert_eq!(upper["surface"], "desktop");
    // Unknown ids resolve to en with an empty layer, per the contract.
    let unknown = call(json!({"lang": "pt-BR", "surface": "tui"})).await.unwrap();
    assert_eq!(unknown, json!({"lang": "en", "surface": "tui", "messages": {}}));
    let bad_surface = call(json!({"lang": "en", "surface": "web"})).await.unwrap_err();
    assert_eq!(bad_surface.code, -32602);
    let missing = call(json!({})).await.unwrap_err();
    assert_eq!(missing.code, -32602);
}
