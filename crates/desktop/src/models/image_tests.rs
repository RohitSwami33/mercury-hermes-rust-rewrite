use super::{Action, CatalogRequest, Config, Mercury, Message, Model, ProviderKind, Session, State, portal, scope_for};
use mercury_engine::{
    cliproxyapi::{BillingGateway, CliproxyApiOptions, ImportedProfile, ImportedSelection},
    models::ModelMetadata,
};

fn config() -> Config {
    Config {
        base_url: "https://first.example.test/v1".into(),
        model: "shared".into(),
        ..Default::default()
    }
}

fn text_only_catalog(config: &Config) -> State {
    let scope = scope_for(&config.base_url, config.kind).unwrap();
    State {
        catalog: vec![Model {
            id: config.model.clone(),
            supports_vision: Some(false),
            ..Default::default()
        }],
        catalog_scope: Some(scope.clone()),
        catalog_endpoint: Some(scope),
        ..Default::default()
    }
}

fn verdict(state: &State, config: &Config) -> Option<bool> {
    state.selected_image_support(config).map(|(_, supported)| supported)
}

#[test]
fn a_cached_proxy_catalog_restores_its_endpoint_scope() {
    crate::interaction_tests::isolated_ui_test(|| {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            mercury_cliproxyapi_plugin::register();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut config = Config {
                base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
                kind: ProviderKind::CliProxyApi,
                api_key: "fixture-key".into(),
                ..config()
            };
            let app = axum::Router::new().route("/v1/models", axum::routing::get(|| async {
                axum::Json(serde_json::json!({"data":[{"id":"shared","name":"Cached model",
                    "architecture":{"input_modalities":["text"]}}]}))
            }));
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            mercury_engine::models::discover(config.clone()).await.unwrap();
            server.abort();
            let _ = server.await;

            let state = State::open(&mut config, None);
            let scope = scope_for(&config.base_url, config.kind).unwrap();
            assert_eq!(state.model_label(&config), "Cached model");
            assert_eq!(state.catalog[0].supports_vision, Some(false));
            assert_eq!(state.catalog_scope.as_ref(), Some(&scope));
            assert_eq!(state.catalog_endpoint.as_ref(), Some(&scope));
        });
    });
}

#[test]
fn image_support_uses_the_selected_groups_own_verdict() {
    let config = config();
    let mut state = text_only_catalog(&config);
    let model = &mut state.catalog[0];
    for (group, supports_vision) in [("image", Some(true)), ("text", Some(false)), ("unknown", None)] {
        model.provider_groups.push(group.into());
        model.group_metadata.insert(group.into(), ModelMetadata { supports_vision, ..Default::default() });
    }
    for (group, expected) in [
        (Some("image"), Some(true)), (Some("text"), Some(false)),
        (Some("unknown"), None), (Some("other"), None), (None, None),
    ] {
        state.options.provider_group = group.map(str::to_owned);
        assert_eq!(verdict(&state, &config), expected, "{group:?}");
    }

    state.catalog[0].provider_groups = vec!["image".into()];
    state.options.provider_group = Some("image".into());
    assert_eq!(verdict(&state, &config), Some(true));
    state.options.provider_group = Some("text".into());
    assert_eq!(verdict(&state, &config), None, "metadata cannot substitute for group membership");

    state.catalog[0].group_metadata.clear();
    state.options.provider_group = None;
    assert_eq!(verdict(&state, &config), None, "a grouped model needs a selected group for an image verdict");
}

#[test]
fn a_catalog_from_the_previous_endpoint_never_decides_image_support() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        app.config = config();
        app.models = text_only_catalog(&app.config);
        let first = scope_for(&app.config.base_url, app.config.kind).unwrap();
        let first_generation = app.models.generation;
        let mut model = Model { id: app.config.model.clone(), supports_vision: Some(true), ..Default::default() };
        app.config.base_url = "https://second.example.test/v1".into();
        app.models.invalidate();
        assert_ne!(app.models.generation, first_generation);
        assert!(app.models.catalog.is_empty());
        assert!(app.models.catalog_scope.is_none() && app.models.catalog_endpoint.is_none());
        for generation in [first_generation, app.models.generation] {
            let request = CatalogRequest { generation, scope: first.clone(), owner: app.catalog_owner() };
            let _ = app.update(Message::Models(Action::Loaded(
                request, Ok((first.clone(), vec![model.clone()])),
            )));
            assert!(app.models.catalog.is_empty(), "generation {generation} leaked the first endpoint's catalog");
        }
        let second = scope_for(&app.config.base_url, app.config.kind).unwrap();
        model.supports_vision = Some(false);
        let request = CatalogRequest { generation: app.models.generation, scope: second.clone(), owner: app.catalog_owner() };
        let _ = app.update(Message::Models(Action::Loaded(
            request, Ok((second, vec![model])),
        )));
        assert_eq!(verdict(&app.models, &app.config), Some(false));
    });
}

#[test]
fn a_failed_refresh_leaves_picker_rows_without_an_attachment_verdict() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        app.config = config();
        app.models = text_only_catalog(&app.config);
        assert_eq!(verdict(&app.models, &app.config), Some(false));
        let source = scope_for(&app.config.base_url, app.config.kind).unwrap();
        let request = CatalogRequest { generation: app.models.generation, scope: source, owner: app.catalog_owner() };
        let _ = app.update(Message::Models(Action::Loaded(
            request, Err("Catalog temporarily unavailable".into()),
        )));
        assert_eq!(app.models.catalog[0].id, app.config.model);
        assert_eq!(verdict(&app.models, &app.config), None);
    });
}

#[test]
fn automatic_portal_selection_does_not_use_the_auto_rows_verdict() {
    let config = Config {
        base_url: portal::INFERENCE.into(),
        model: portal::AUTO_MODEL.into(),
        api_key: "fixture-key".into(),
        ..Default::default()
    };
    let state = text_only_catalog(&config);
    assert_eq!(verdict(&state, &config), None);
}

#[test]
fn a_different_native_api_endpoint_has_no_attachment_verdict() {
    let config = config();
    let mut state = text_only_catalog(&config);
    state.options.api_base_url = Some(format!("{}/", config.base_url));
    assert_eq!(verdict(&state, &config), Some(false));
    state.options.api_base_url = Some("https://second.example.test/v1".into());
    assert_eq!(verdict(&state, &config), None);
}

#[test]
fn duplicate_model_ids_have_no_attachment_verdict() {
    let config = config();
    let mut state = text_only_catalog(&config);
    assert_eq!(verdict(&state, &config), Some(false));
    state.catalog.push(Model {
        id: config.model.clone(),
        supports_vision: Some(true),
        ..Default::default()
    });
    assert_eq!(verdict(&state, &config), None);
}

#[test]
fn proxy_imported_and_billing_routes_have_no_attachment_verdict() {
    let mut config = Config { kind: ProviderKind::CliProxyApi, ..config() };
    let state = text_only_catalog(&config);
    config.cliproxyapi = Some(CliproxyApiOptions::default().into());
    assert_eq!(verdict(&state, &config), Some(false));
    let mut imported = CliproxyApiOptions::default();
    imported.imported = Some(ImportedProfile {
        source_base: Some(config.base_url.clone()),
        selected: Some(ImportedSelection {
            model: Some(config.model.clone()),
            base_url: Some("https://selected.example.test/v1".into()),
            ..Default::default()
        }),
        ..Default::default()
    });
    let mut billing = CliproxyApiOptions::default();
    billing.billing = Some(BillingGateway {
        base_url: "https://billing.example.test/v1".into(),
        api_key: "fixture-key".into(),
    });
    for options in [imported, billing] {
        config.cliproxyapi = Some(options.into());
        assert_eq!(verdict(&state, &config), None);
    }
}

#[test]
fn only_a_fixed_portal_model_route_can_use_the_catalog_verdict() {
    crate::interaction_tests::isolated_ui_test(|| {
        let mut config = Config { base_url: portal::INFERENCE.into(), ..config() };
        let mut state = text_only_catalog(&config);
        let path = Session::default_dir().unwrap().join("portal-oauth.json");
        let save_cached_session = |endpoint| {
            let token = serde_json::json!({
                "access_token": "fixture-token",
                "inference_base_url": endpoint,
                "expires_at": chrono::Utc::now().timestamp() + 3600,
                "scope": "inference:invoke",
            });
            std::fs::write(&path, token.to_string()).unwrap();
        };

        save_cached_session(portal::INFERENCE);
        assert_eq!(verdict(&state, &config), Some(false));
        for kind in [ProviderKind::CliProxyApi, ProviderKind::OpenCodeGo] {
            config.kind = kind;
            assert_eq!(scope_for(&config.base_url, kind).unwrap(), portal::INFERENCE);
            assert_eq!(verdict(&state, &config), None, "{kind:?}");
        }
        config.kind = ProviderKind::Auto;
        save_cached_session(portal::WELCOME);
        state.catalog_endpoint = Some(portal::WELCOME.into());
        assert_eq!(verdict(&state, &config), None);
    });
}
