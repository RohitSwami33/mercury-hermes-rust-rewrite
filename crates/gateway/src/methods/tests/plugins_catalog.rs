use super::super::plugins_catalog::catalog_lookup_value;
use super::*;

async fn start_gateway(dir: &tempfile::TempDir) -> (RunningGateway, PathBuf) {
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let root = gateway.shared.library.root().to_owned();
    (gateway, root)
}

#[test]
fn catalog_lookup_decision_covers_every_status() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = plugins::updates::catalog(dir.path());
    let offered = catalog.first().expect("the bundled catalog offers a plugin");
    let entry = &offered.entry;

    let found = catalog_lookup_value(&catalog, &entry.name);
    assert_eq!(found["status"], "found");
    assert_eq!(found["entry"]["name"], entry.name);
    assert_eq!(found["entry"]["repo"], entry.repo);
    assert_eq!(found["entry"]["sha"], entry.sha);
    assert_eq!(found["entry"]["subdir"], entry.subdir);
    // The engine catalog stores no tier, so none is promised.
    assert!(found["entry"].get("tier").is_none());
    assert_eq!(found["entry"].as_object().unwrap().len(), 4);
    assert_eq!(found.as_object().unwrap().len(), 2);

    let unknown = catalog_lookup_value(&catalog, "no-such-plugin-xyz");
    assert_eq!(unknown, json!({"status": "unknown", "entry": Value::Null}));

    for malformed in ["", "NoSuch", "has space", "a..b", "a--b", "-leading", "_hidden"] {
        let invalid = catalog_lookup_value(&catalog, malformed);
        assert_eq!(invalid, json!({"status": "invalid_name", "entry": Value::Null}));
    }
    let long = "a".repeat(65);
    assert_eq!(
        catalog_lookup_value(&catalog, &long),
        json!({"status": "invalid_name", "entry": Value::Null})
    );

    // No readable catalog offers entries; validity still wins first.
    assert_eq!(
        catalog_lookup_value(&[], &entry.name),
        json!({"status": "unavailable", "entry": Value::Null})
    );
    assert_eq!(
        catalog_lookup_value(&[], "NoSuch"),
        json!({"status": "invalid_name", "entry": Value::Null})
    );
}

#[tokio::test]
async fn plugins_catalog_lookup_answers_found_unknown_and_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, root) = start_gateway(&dir).await;
    assert!(METHODS.contains(&"plugins.catalog.lookup"));
    let offered = plugins::updates::catalog(&root);
    let entry = &offered.first().expect("the bundled catalog offers a plugin").entry;
    let local = peer(true);
    let call = async |params: Value| {
        gateway
            .shared
            .dispatch("plugins.catalog.lookup", &params, &local)
            .await
    };

    let found = call(json!({"name": entry.name})).await.unwrap();
    assert_eq!(found["status"], "found");
    assert_eq!(found["entry"]["name"], entry.name);
    assert_eq!(found["entry"]["repo"], entry.repo);
    assert_eq!(found["entry"]["sha"], entry.sha);
    assert_eq!(found["entry"]["subdir"], entry.subdir);
    assert!(found["entry"].get("tier").is_none());

    // A padded name trims like a catalog_name does.
    let padded = call(json!({"name": format!("  {}  ", entry.name)})).await.unwrap();
    assert_eq!(padded["status"], "found");
    let null_profile = call(json!({"name": entry.name, "profile": null})).await.unwrap();
    assert_eq!(null_profile["status"], "found");

    let unknown = call(json!({"name": "no-such-plugin-xyz"})).await.unwrap();
    assert_eq!(unknown, json!({"status": "unknown", "entry": Value::Null}));
    for malformed in ["", "  ", "../escape", "NoSuch"] {
        let invalid = call(json!({"name": malformed})).await.unwrap();
        assert_eq!(invalid, json!({"status": "invalid_name", "entry": Value::Null}));
    }

    // A remote canonical peer reads like plugins.list; no write gate.
    let remote = peer(false);
    let read = gateway
        .shared
        .dispatch("plugins.catalog.lookup", &json!({"name": entry.name}), &remote)
        .await
        .unwrap();
    assert_eq!(read["status"], "found");

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugins_catalog_lookup_withdrawn_name_answers_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, root) = start_gateway(&dir).await;
    let offered = plugins::updates::catalog(&root);
    let withdrawn_entry = &offered.first().expect("the bundled catalog offers a plugin").entry;
    let kept_entry = &offered.get(1).expect("the bundled catalog offers more than one plugin").entry;
    plugins::updates::save_status(
        &root,
        &plugins::updates::Status {
            withdrawn: vec![plugins::updates::Withdrawn {
                name: withdrawn_entry.name.clone(),
                reason: "withdrawn for this test".into(),
            }],
            ..Default::default()
        },
    )
    .unwrap();
    let local = peer(true);
    let gone = gateway
        .shared
        .dispatch("plugins.catalog.lookup", &json!({"name": withdrawn_entry.name}), &local)
        .await
        .unwrap();
    assert_eq!(gone, json!({"status": "unknown", "entry": Value::Null}));
    let kept = gateway
        .shared
        .dispatch("plugins.catalog.lookup", &json!({"name": kept_entry.name}), &local)
        .await
        .unwrap();
    assert_eq!(kept["status"], "found");
    assert_eq!(kept["entry"]["sha"], kept_entry.sha);

    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugins_catalog_lookup_refuses_mistyped_params() {
    let dir = tempfile::tempdir().unwrap();
    let (gateway, root) = start_gateway(&dir).await;
    let _ = root;
    let local = peer(true);
    let call = async |params: Value| {
        gateway
            .shared
            .dispatch("plugins.catalog.lookup", &params, &local)
            .await
    };

    for params in [json!({}), json!({"name": null}), json!({"name": 42})] {
        let refused = call(params).await.unwrap_err();
        assert!(refused.message.contains("must be a string"));
    }
    // A well-typed foreign profile refuses at the dispatch gate, as
    // for every profile-scoped method.
    let foreign = call(json!({"name": "example", "profile": "other-profile"})).await.unwrap_err();
    assert_eq!(foreign.code, 4001);
    let bad_profile = call(json!({"name": "example", "profile": 42})).await.unwrap_err();
    assert!(bad_profile.message.contains("must be a string"));
    let unknown_param = call(json!({"name": "example", "bogus": 1})).await.unwrap_err();
    assert_eq!(unknown_param.message, "Unknown plugins.catalog.lookup parameter");
    let array_params = call(json!(["example"])).await.unwrap_err();
    assert_eq!(array_params.message, "params must be an object");

    gateway.shutdown().await.unwrap();
}

