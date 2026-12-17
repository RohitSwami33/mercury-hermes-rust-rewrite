use mercury_engine::{Config, credentials::EndpointStore};
use std::{fs, sync::Arc};

#[test]
fn a_configured_endpoint_accepts_model_selection_and_rejects_instance_edits() {
    mercury_cliproxyapi_plugin::register();
    let profile = tempfile::tempdir().unwrap();
    fs::write(
        profile.path().join(".env"),
        "CPA_IMPORTED_KEY=imported-key\n",
    )
    .unwrap();
    fs::write(
        profile.path().join("config.yaml"),
        "cliproxyapi:\n  instances:\n    home:\n      base_url: http://127.0.0.1:1\n      key_env: CPA_IMPORTED_KEY\n",
    )
    .unwrap();
    let providers = profile.path().join("providers");
    let store = EndpointStore::open(&providers).unwrap();
    let endpoint = store
        .list()
        .unwrap()
        .into_iter()
        .find(|endpoint| endpoint.id == "cpa-home")
        .expect("configured instance is listed");
    let local = Config {
        base_url: "http://127.0.0.1:3/v1".into(),
        model: "custom-model".into(),
        ..Default::default()
    };
    store
        .save(Some("custom"), "Custom endpoint", &local)
        .unwrap();
    let document = providers.join("endpoints.json");
    let stored_before = fs::read(&document).unwrap();
    assert!(mercury_engine::models::configured_cliproxyapi(std::path::Path::new("")).is_empty());
    let (id, selected, group) = store.model_route(&endpoint.id).unwrap();
    assert_eq!(id, endpoint.id);
    assert!(group.is_none());
    assert!(selected.api_key == "imported-key");
    let mut selection = store.config(&endpoint.id).unwrap();
    selection.model = "another-model".into();
    let saved = store
        .save(Some(&endpoint.id), &endpoint.name, &selection)
        .unwrap();
    assert_eq!(saved.model, "another-model");
    assert_eq!(saved.id, endpoint.id);
    assert_eq!(saved.has_key, endpoint.has_key);
    assert_eq!(store.config(&endpoint.id).unwrap().model, endpoint.model);

    let mut changed_url = selection.clone();
    changed_url.base_url = "http://127.0.0.1:2/v1".into();
    let mut changed_key = selection.clone();
    changed_key.api_key = "another-client-key".into();
    let mut changed_management_key = selection.clone();
    Arc::make_mut(changed_management_key.cliproxyapi.as_mut().unwrap()).management_api_key =
        "another-management-key".into();
    for (name, candidate) in [
        ("Renamed", &selection),
        (&endpoint.name, &changed_url),
        (&endpoint.name, &changed_key),
        (&endpoint.name, &changed_management_key),
    ] {
        let error = store.save(Some(&endpoint.id), name, candidate).unwrap_err();
        assert!(error.to_string().contains("config.yaml"), "{error}");
    }
    assert_eq!(fs::read(document).unwrap(), stored_before);
}

#[tokio::test]
async fn completion_identity_uses_the_selected_cliproxyapi_group_and_wire() {
    use axum::{Json, Router, routing::get};
    use mercury_engine::{
        ProviderKind,
        cliproxyapi::{CliproxyApiOptions, GroupOverride, Wire},
        inference::{CompletionInference, InferenceTarget},
    };
    use serde_json::json;

    mercury_cliproxyapi_plugin::register();
    let router = Router::new().route("/v1/models", get(|| async {
        Json(json!({"data":[{"id":"model-b","owned_by":"fixture"}]}))
    }));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let profile = tempfile::tempdir().unwrap();
    let mut options = CliproxyApiOptions::default();
    options.groups.insert("team".into(), GroupOverride {
        api_mode: Some(Wire::AnthropicMessages),
        ..Default::default()
    });
    let config = Config {
        kind: ProviderKind::CliProxyApi,
        base_url,
        model: "model-a".into(),
        api_key: "fixture-key".into(),
        cliproxyapi: Some(Arc::new(options)),
        ..Default::default()
    };
    EndpointStore::open(&profile.path().join("providers")).unwrap()
        .save(Some("proxy"), "Proxy", &config).unwrap();
    let target = InferenceTarget::parse("endpoint:proxy:team").unwrap();
    let completion = CompletionInference::open(
        profile.path(), &config, &target, Some("model-b"), None,
    ).await.unwrap();
    assert_eq!(completion.route().model, "model-b");
    assert_eq!(completion.route().group.as_deref(), Some("team"));
    assert_eq!(completion.route().wire, Some(Wire::AnthropicMessages));
    server.abort();
}
