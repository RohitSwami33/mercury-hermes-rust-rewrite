use super::*;
use mercury_engine::{
    CancellationToken, Entry, Session,
    cliproxyapi::BillingGateway,
    models::{self, GenerationOptions},
};
use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, task)
}

async fn reload(config: Config) -> Result<Vec<Model>> {
    register();
    models::discover(config).await
}

async fn report(config: Config, group: Option<&str>, detail: bool, live: bool) -> Result<String> {
    register();
    models::cliproxyapi_status(config, group, detail, live).await
}

#[tokio::test]
async fn cli_proxy_catalog_reopens_from_disk_without_crossing_client_keys() {
    let listings = Arc::new(AtomicUsize::new(0));
    let requests = listings.clone();
    let app = Router::new().route("/v1/models", axum::routing::get(move |headers: HeaderMap| {
        let extended = headers.contains_key("anthropic-version")
            || headers.get("user-agent").is_some_and(|ua| ua.as_bytes().ends_with(b"grok-shell-compatible"));
        let number = if extended { requests.load(Ordering::SeqCst) } else { requests.fetch_add(1, Ordering::SeqCst) };
        async move { Json(json!({"data":[{
            "id":"devin/cached","owned_by":"cognition","name":if number == 0 { "Cached Devin" } else { "Live Devin" },
            "context_length":262_144,
        }]})) }
    }));
    let (proxy, server) = serve(app).await;
    let mut config = fixture_config(proxy, CliproxyApiOptions::default());
    config.model = "devin/cached".into();
    let client = Client::builder().no_proxy().build().unwrap();
    let source = Source::new(&config, &client).unwrap();
    let (cache, key) = Cache::open(&source).await.unwrap();
    cache.fetch(&source, &key, false).await.unwrap();
    assert!(
        cached_catalog(&config).is_none(),
        "the inference lookup is only a partial catalog"
    );
    listings.store(0, Ordering::SeqCst);
    assert_eq!(
        reload(config.clone()).await.unwrap()[0].name,
        "Cached Devin"
    );
    let key = CatalogKey::new(&config, root(&config.base_url).unwrap()).unwrap();
    let initial = cache_for(&key);
    CATALOGS
        .lock()
        .unwrap()
        .retain(|(candidate, _)| *candidate != key);

    let catalog = cached_catalog(&config).unwrap();
    assert_eq!(catalog[0].name, "Cached Devin");
    assert_eq!(catalog[0].provider_groups, ["devin"]);
    let reopened = cache_for(&key);
    assert!(!Arc::ptr_eq(&initial, &reopened));
    assert_eq!(context_length(&config), Some(262_144));

    let other = Config {
        api_key: "unrecognized-client".into(),
        ..config.clone()
    };
    assert!(cached_catalog(&other).is_none());
    assert_eq!(listings.load(Ordering::SeqCst), 1);
    assert_eq!(
        reload(config.clone()).await.unwrap()[0].name,
        "Live Devin"
    );
    assert_eq!(listings.load(Ordering::SeqCst), 2);
    server.abort();
    let _ = server.await;
    assert!(reload(config.clone()).await.is_err());
    assert_eq!(
        cached_catalog(&config).unwrap()[0].context_length,
        Some(262_144)
    );

    let mut billed = config.clone();
    let options = Arc::make_mut(billed.cliproxyapi.as_mut().unwrap());
    options.billing = Some(BillingGateway {
        base_url: config.base_url.clone(),
        api_key: "route-fixture-key".into(),
    });
    options.groups.insert("cognition".into(), GroupOverride {
        models: vec!["devin/*".into()], ..Default::default()
    });
    let inherited = cached_catalog(&billed).unwrap();
    assert_eq!(inherited[0].id, "devin/cached");
    assert!(inherited[0].provider_groups.iter().any(|group| group == "cognition"));
    assert!(cached_catalog(&Config { api_key: other.api_key, ..billed }).is_none());
}

#[tokio::test]
async fn missing_imported_client_key_cannot_reuse_an_anonymous_listing() {
    use mercury_engine::cliproxyapi::ImportedProfile;

    let requests = Arc::new(AtomicUsize::new(0));
    let app = Router::new().route(
        "/v1/models",
        axum::routing::get({
            let requests = requests.clone();
            move |headers: HeaderMap| {
                assert!(!headers.contains_key("authorization"));
                requests.fetch_add(1, Ordering::SeqCst);
                async { Json(json!({"data": [{"id": "anonymous-model"}]})) }
            }
        }),
    );
    let (proxy, server) = serve(app).await;
    let mut config = fixture_config(proxy, CliproxyApiOptions::default());
    config.api_key.clear();
    reload(config.clone()).await.unwrap();
    assert_eq!(cached_catalog(&config).unwrap()[0].id, "anonymous-model");
    let requests_before_import = requests.load(Ordering::SeqCst);

    Arc::make_mut(config.cliproxyapi.as_mut().unwrap()).imported = Some(ImportedProfile {
        source_key_env: "CPA_CLIENT".into(),
        ..Default::default()
    });
    assert!(cached_catalog(&config).is_none());
    assert!(reload(config).await.unwrap_err().to_string().contains("CPA_CLIENT"));
    assert_eq!(requests.load(Ordering::SeqCst), requests_before_import);
    server.abort();
}

#[tokio::test]
async fn model_picker_persists_an_empty_catalog_and_ignores_invalid_listings() {
    use mercury_gateway::{Gateway, GatewayConfig, messaging::test_support::dispatch};

    register();
    let listing = Arc::new(Mutex::new(json!({
        "data": [{"id": "devin/cached", "owned_by": "cognition"}],
    })));
    let app = Router::new().route(
        "/v1/models",
        axum::routing::get({
            let listing = listing.clone();
            move || {
                let body = listing.lock().unwrap().clone();
                async { Json(body) }
            }
        }),
    );
    let (proxy, server) = serve(app).await;
    let profile = tempfile::tempdir().unwrap();
    let mut config = fixture_config(proxy, CliproxyApiOptions::default());
    config.model = "devin/cached".into();
    let gateway = Gateway::start(GatewayConfig::new(profile.path(), config.clone()))
        .await
        .unwrap();
    let refresh = json!({"refresh": true});
    let new = dispatch(&gateway, "model.options", &refresh, true).await.unwrap();
    assert_eq!(new["providers"][0]["models"], json!(["devin/cached"]));
    assert_eq!(new["providers"][0]["groups"][0]["slug"], "devin");

    for invalid_payload in [
        json!({"data": [{"id": null}]}),
        json!({"data": null, "models": []}),
    ] {
        *listing.lock().unwrap() = invalid_payload;
        let invalid = dispatch(&gateway, "model.options", &refresh, true).await.unwrap();
        assert_eq!(invalid["providers"][0]["models"], json!(["devin/cached"]));
        assert!(invalid["providers"][0]["warning"].is_string());
    }

    *listing.lock().unwrap() = json!({"data": []});
    let empty = dispatch(&gateway, "model.options", &refresh, true).await.unwrap();
    assert_eq!(empty["providers"][0]["models"], json!([]));
    assert_eq!(empty["providers"][0]["groups"], json!([]));
    assert!(empty["providers"][0]["warning"].is_null());

    gateway.shutdown().await.unwrap();
    server.abort();
    let _ = server.await;
    let key = CatalogKey::new(&config, root(&config.base_url).unwrap()).unwrap();
    CATALOGS.lock().unwrap().retain(|(candidate, _)| *candidate != key);
    assert!(cached_catalog(&config).unwrap().is_empty());
    assert!(context_length(&config).is_none());

    let gateway = Gateway::start(GatewayConfig::new(profile.path(), config))
        .await
        .unwrap();
    let offline = dispatch(&gateway, "model.options", &refresh, true).await.unwrap();
    assert_eq!(offline["providers"][0]["models"], json!([]));
    assert_eq!(offline["providers"][0]["groups"], json!([]));
    assert!(offline["providers"][0]["warning"].is_string());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn normal_catalog_refreshes_on_expiry_and_group_labels_keep_the_saved_snapshot() {
    register();
    let listings = Arc::new(AtomicUsize::new(0));
    let requests = listings.clone();
    let app = Router::new().route("/v1/models", axum::routing::get(move |headers: HeaderMap| {
        // Track the authoritative listing separately from the metadata probes.
        let extended = headers.contains_key("anthropic-version")
            || headers.get("user-agent").is_some_and(|ua| ua.as_bytes().ends_with(b"grok-shell-compatible"));
        let number = if extended { requests.load(Ordering::SeqCst) } else { requests.fetch_add(1, Ordering::SeqCst) };
        async move { Json(json!({"data":[{"id":if number == 0 { "devin/old" } else { "devin/new" }}]})) }
    }));
    let (url, server) = serve(app).await;
    let mut settings = CliproxyApiOptions::default();
    settings.groups.insert("devin".into(), GroupOverride { display_name: "Before".into(), ..Default::default() });
    let mut config = fixture_config(url, settings);
    let list = |config: Config| models::list_catalog(config, false);
    assert_eq!(list(config.clone()).await.unwrap()[0].id, "devin/old");
    assert_eq!(list(config.clone()).await.unwrap()[0].id, "devin/old");
    assert_eq!(listings.load(Ordering::SeqCst), 1);

    let key = CatalogKey::new(&config, root(&config.base_url).unwrap()).unwrap();
    cache_for(&key).state.lock().unwrap().retry_at = Some(Instant::now() - Duration::from_secs(1));
    assert_eq!(list(config.clone()).await.unwrap()[0].id, "devin/new");
    assert_eq!(listings.load(Ordering::SeqCst), 2);

    CATALOGS.lock().unwrap().retain(|(candidate, _)| *candidate != key);
    Arc::make_mut(config.cliproxyapi.as_mut().unwrap()).groups.get_mut("devin").unwrap().display_name = "Renamed".into();
    server.abort();
    let _ = server.await;
    assert_eq!(cached_catalog(&config).unwrap()[0].id, "devin/new");
    assert!(reload(config.clone()).await.is_err());
    assert_eq!(list(config).await.unwrap()[0].id, "devin/new");
}

#[test]
fn provider_preferences_patch_each_disclosed_metadata_field_in_its_own_group() {
    use mercury_engine::cliproxyapi::CatalogMetadataPreference;

    let id = "shared";
    let mut settings = CliproxyApiOptions::default();
    let preference = |model: Value| CatalogMetadataPreference {
        catalog_provider: Some("anthropic".into()),
        model_overrides: BTreeMap::from([(id.into(), model)]),
    };
    settings.metadata.insert("".into(), preference(json!({
        "context_window": 32000,
        "model_family": "custom-family",
    })));
    settings.metadata.insert("claude".into(), preference(json!({
        "max_output_tokens": 8192,
        "supports_reasoning": false,
    })));
    let registry = json!({"anthropic": {"models": {
        id: {
            "limit": {"context": 11000, "output": 3000},
            "modalities": {"input": ["text", "pdf"]},
            "reasoning": false,
            "structured_output": true,
        },
        "external-only": {"limit": {"context": 999999}},
    }}});
    let models = vec![Model {
        id: id.into(),
        provider_groups: vec!["claude".into(), "xai".into()],
        ..Default::default()
    }];
    let disclosed = HashMap::from([(id.into(), Metadata {
        context_length: Some(16000),
        max_output_tokens: Some(4096),
        supports_vision: Some(true),
        ..Metadata::default()
    })]);
    let management = management::Management {
        definitions: HashMap::from([(id.into(), Metadata {
            context_length: Some(24000),
            supports_reasoning: Some(true),
            reasoning_efforts: Some(vec!["low".into(), "high".into()]),
            ..Metadata::default()
        })]),
        ..Default::default()
    };
    let snapshot = snapshot(models, disclosed, management, Default::default(), &settings, Some(&registry), true).unwrap();
    assert_eq!(snapshot.models.len(), 1);
    let model = &snapshot.models[0];
    assert_eq!(model.context_length, Some(32000));
    assert_eq!(model.max_output_tokens, Some(4096));
    assert_eq!(model.supports_vision, Some(true));
    assert_eq!(model.supports_pdf, Some(true));
    assert_eq!(model.supports_structured_output, Some(true));
    assert_eq!(model.supports_reasoning, Some(true));
    assert_eq!(model.reasoning_efforts, ["low", "high"]);
    assert_eq!(model.model_family.as_deref(), Some("custom-family"));
    let claude = model.clone().for_provider_group(Some("claude"));
    assert_eq!(claude.context_length, Some(24000));
    assert_eq!(claude.max_output_tokens, Some(8192));
    assert_eq!(claude.supports_reasoning, Some(false));
    assert!(claude.reasoning_efforts.is_empty());
    assert!(!claude.supports("reasoning_effort"));
    let xai = model.clone().for_provider_group(Some("xai"));
    assert_eq!(xai.context_length, Some(24000));
    assert_eq!(xai.supports_pdf, None);
    assert_eq!(
        claude.max_output_tokens,
        snapshot.routes[id].group_metadata["claude"].max_output_tokens,
    );
}

#[tokio::test]
async fn imported_management_binding_keeps_its_projection_only_until_rejection() {
    let service = Arc::new(Proxy::default());
    let (proxy_url, server) = serve(
        Router::new().fallback(proxy).with_state(service.clone()),
    ).await;
    let mut settings = CliproxyApiOptions::default();
    settings.management_api_key = ADMIN_KEY.into();
    settings.management_binding = Some([23; 32]);
    let config = fixture_config(format!("{proxy_url}/proxy"), settings);
    let shared = |models: Vec<Model>| models.into_iter().find(|model| model.id == SHARED).unwrap();
    let observed = shared(reload(config.clone()).await.unwrap());
    assert_eq!(observed.provider_groups, ["codex", "xai"]);
    assert_eq!(observed.context_length, Some(325000));
    let requests = service.management_calls.load(Ordering::SeqCst);
    assert!(requests > 0);

    let mut unavailable = config.clone();
    Arc::make_mut(unavailable.cliproxyapi.as_mut().unwrap()).management_api_key.clear();
    let borrowed = shared(cached_catalog(&unavailable).unwrap());
    assert_eq!(borrowed.provider_groups, observed.provider_groups);
    assert_eq!(borrowed.context_length, observed.context_length);
    let reread = shared(reload(unavailable.clone()).await.unwrap());
    assert_eq!(reread.provider_groups, observed.provider_groups);
    assert_eq!(service.management_calls.load(Ordering::SeqCst), requests);

    let mut changed = unavailable.clone();
    Arc::make_mut(changed.cliproxyapi.as_mut().unwrap()).management_binding = Some([42; 32]);
    assert_eq!(
        shared(cached_catalog(&changed).unwrap()).provider_groups,
        ["claude"],
    );
    assert!(cached_catalog(&Config { api_key: "different-client".into(), ..changed }).is_none());

    management::OperatorGuard::acquire(root(&config.base_url).unwrap(), ADMIN_KEY.into())
        .await
        .unwrap()
        .reject()
        .await;
    for config in [&unavailable, &config] {
        let public = shared(cached_catalog(config).unwrap());
        assert_eq!(public.provider_groups, ["claude"]);
        assert_eq!(public.context_length, Some(200000));
    }
    assert_eq!(service.management_calls.load(Ordering::SeqCst), requests);
    server.abort();
}

#[tokio::test]
async fn cpa_operator_waits_for_catalog_and_coalesces_status() {
    let requests = Arc::new(AtomicUsize::new(0));
    let calls = requests.clone();
    let app = Router::new().route("/v8/management/credentials", axum::routing::get(move || {
        calls.fetch_add(1, Ordering::SeqCst);
        async { Json(json!({"files":[{"provider":"devin","status":"active"}]})) }
    }));
    let (url, server) = serve(app).await;
    let mut settings = CliproxyApiOptions::default();
    settings.management_api_key = ADMIN_KEY.into();
    let config = fixture_config(url, settings);
    let endpoint = root(&config.base_url).unwrap();
    let path = storage::index_path("cliproxyapi-management", &endpoint).unwrap();
    let discovery = storage::Disk::open(path).unwrap();
    let first = tokio::spawn(report(config.clone(), Some("devin"), true, false));
    let second = tokio::spawn(report(config, Some("devin"), true, false));
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(!first.is_finished() && !second.is_finished());
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    drop(discovery);
    for report in [first, second] {
        assert!(tokio::time::timeout(Duration::from_secs(3), report).await.unwrap().unwrap()
            .unwrap().contains("Devin · 1 account · 1 active"));
    }
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn cpa_status_reports_cached_and_live_devin_quota_with_shared_auth_latch() {
    let operations = Arc::new(Mutex::new(Vec::new()));
    let service = operations.clone();
    let app = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap, bytes: axum::body::Bytes| {
        let service = service.clone();
        async move {
            service.lock().unwrap().push(uri.path().to_owned());
            if uri.path() == "/v1/models" {
                assert_eq!(bearer(&headers), CLIENT_KEY);
                return Json(json!({"data":[{"id":SHARED,"owned_by":"google"}]})).into_response();
            }
            if bearer(&headers) == "rejected-management" {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            if bearer(&headers) == "rotated-management" && uri.path() == "/v8/management/requests/api-call" {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            assert!(matches!(bearer(&headers), ADMIN_KEY | "rotated-management"));
            match (method, uri.path()) {
                (Method::GET, "/v8/management/credentials") => (
                    [("x-cpa-version", "v8.1.8")],
                    Json(json!({"files":[
                        {"provider":"devin","name":"bravo@example.test","auth_index":"account-index-2","status":"active"},
                        {"provider":"devin","name":"out@example.test","auth_index":"account-index-out","status":"active"},
                        {"provider":"devin","label":"alice@example.test","auth_index":"account-index-1","status":"active",
                            "quota":{"observed_at":"2026-10-02T11:00:00Z","signals":{"plan":"pro","daily_quota_remaining_percent":"72%"}}},
                        {"provider":"devin","name":"disabled@example.test","auth_index":"account-index-disabled","status":"disabled"},
                        {"provider":"xai","name":"xai-account","auth_index":"account-index-xai","status":"active"},
                    ]})),
                ).into_response(),
                (Method::POST, "/v8/management/requests/api-call") => {
                    let request: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(request["method"], "POST");
                    assert_eq!(request["url"], "https://server.codeium.com/exa.seat_management_pb.SeatManagementService/GetUserStatus");
                    let input: Value = serde_json::from_str(request["data"].as_str().unwrap()).unwrap();
                    assert_eq!(input["metadata"]["apiKey"], "$TOKEN$");
                    match request["auth_index"].as_str().unwrap() {
                        "account-index-1" => Json(json!({"status_code":200,"body":json!({"userStatus":{"planStatus":{
                            "planInfo":{"planName":"Teams Pro"}, "dailyQuotaRemainingPercent":25,
                            "dailyQuotaResetAtUnix":(chrono::Utc::now().timestamp() + 3600).to_string(), "weeklyQuotaRemainingPercent":"77",
                        }}}).to_string()})).into_response(),
                        "account-index-2" => Json(json!({"status_code":401,"body":"private error from vendor"})).into_response(),
                        "account-index-out" => Json(json!({"status_code":200,"body":json!({"userStatus":{"planStatus":{
                            "dailyQuotaRemainingPercent":0, "dailyQuotaResetAtUnix":chrono::Utc::now().timestamp() + 600,
                        }}}).to_string()})).into_response(),
                        _ => panic!("Quota probe reached the wrong account"),
                    }
                }
                _ => panic!("Unexpected management operation"),
            }
        }
    });
    let (proxy, server) = serve(app).await;
    let mut settings = CliproxyApiOptions::default();
    settings.management_api_key = ADMIN_KEY.into();
    let mut config = fixture_config(format!("{proxy}/v1"), settings);
    let health = report(config.clone(), Some("devin"), true, false)
        .await
        .unwrap();
    assert!(
        health.contains("v8.1.8")
            && health.contains("day 28% used")
            && health.contains("disabled")
            && health.contains("last seen")
    );
    assert_eq!(
        operations.lock().unwrap().as_slice(),
        ["/v8/management/credentials"]
    );

    let quota = report(config.clone(), Some("devin"), true, true)
        .await
        .unwrap();
    assert!(
        quota.contains("teams_pro")
            && quota.contains("day 75% used")
            && !quota.contains("day 75% used →")
            && quota.contains("wk 23% used")
    );
    assert!(quota.contains("Devin · 3 accounts · 1 have room · 1 out (next free"));
    assert!(quota.contains("1 failed"));
    let positions = ["day 75% used", "day 100% used", "Devin rejected the account token"]
        .map(|marker| quota.find(marker).unwrap());
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{quota}");
    for text in [&health, &quota] {
        for private in [
            "alice@example.test",
            "account-index",
            ADMIN_KEY,
            "private error",
            "$TOKEN$",
        ] {
            assert!(!text.contains(private));
        }
    }
    assert_eq!(operations.lock().unwrap().len(), 4);
    let cached = report(config.clone(), Some("devin"), true, true).await.unwrap();
    assert!(cached.contains("Cached ") && cached.ends_with(&quota));
    assert_eq!(operations.lock().unwrap().len(), 4);

    Arc::make_mut(config.cliproxyapi.as_mut().unwrap()).management_api_key =
        "rejected-management".into();
    assert!(
        report(config.clone(), None, false, false)
            .await
            .unwrap_err()
            .to_string()
            .contains("rejected")
    );
    assert!(
        report(config.clone(), None, false, true)
            .await
            .unwrap_err()
            .to_string()
            .contains("rejected")
    );
    assert_eq!(
        reload(config).await.unwrap()[0].provider_groups,
        ["gemini"]
    );
    assert_eq!(
        operations
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.as_str() == "/v8/management/credentials")
            .count(),
        2
    );

    let mut rotated = fixture_config(format!("{proxy}/v1"), CliproxyApiOptions::default());
    Arc::make_mut(rotated.cliproxyapi.as_mut().unwrap()).management_api_key =
        "rotated-management".into();
    let before_rotation = operations.lock().unwrap().len();
    assert!(
        report(rotated.clone(), None, false, true)
            .await
            .unwrap_err()
            .to_string()
            .contains("rejected")
    );
    assert!(
        report(rotated, None, false, false)
            .await
            .unwrap_err()
            .to_string()
            .contains("rejected")
    );
    assert_eq!(
        &operations.lock().unwrap()[before_rotation..],
        [
            "/v8/management/credentials",
            "/v8/management/requests/api-call"
        ]
    );
    server.abort();
}

#[tokio::test]
async fn catalog_rejection_invalidates_cached_health_and_quota_for_that_key() {
    let revoked = Arc::new(AtomicBool::new(false));
    let revoke = revoked.clone();
    let rejections = Arc::new(AtomicUsize::new(0));
    let count_rejections = rejections.clone();
    let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let revoked = revoke.load(Ordering::SeqCst);
        let count_rejections = count_rejections.clone();
        async move {
            let key = bearer(&headers);
            if uri.path() == "/v1/models" {
                assert_eq!(key, CLIENT_KEY);
                return Json(json!({"data":[{"id":SHARED,"owned_by":"google"}]})).into_response();
            }
            if uri.path() == "/v1beta/models" {
                assert_eq!(key, CLIENT_KEY);
                return StatusCode::NOT_FOUND.into_response();
            }
            assert!(matches!(key, ADMIN_KEY | "independent-management"));
            if key == ADMIN_KEY && revoked {
                count_rejections.fetch_add(1, Ordering::SeqCst);
                return StatusCode::UNAUTHORIZED.into_response();
            }
            match uri.path() {
                "/v8/management/credentials" => Json(json!({"files":[
                    {"provider":"devin","auth_index":"fixture-index","status":"active"}
                ]})).into_response(),
                "/v8/management/requests/api-call" => Json(json!({
                    "status_code":200,
                    "body":json!({"userStatus":{"planStatus":{
                        "dailyQuotaRemainingPercent":if key == ADMIN_KEY { 70 } else { 55 },
                    }}}).to_string()
                })).into_response(),
                _ => panic!("Unexpected management operation"),
            }
        }
    });
    let (proxy, server) = serve(app).await;
    let mut settings = CliproxyApiOptions::default();
    settings.management_api_key = ADMIN_KEY.into();
    let config = fixture_config(proxy, settings);
    let mut independent = config.clone();
    Arc::make_mut(independent.cliproxyapi.as_mut().unwrap()).management_api_key =
        "independent-management".into();

    for (config, expected) in [(&config, "day 30% used"), (&independent, "day 45% used")] {
        let health = report(config.clone(), Some("devin"), true, false)
            .await
            .unwrap();
        assert!(health.contains("1 active"), "{health}");
        let quota = report(config.clone(), Some("devin"), true, true)
            .await
            .unwrap();
        assert!(quota.contains(expected), "{quota}");
    }
    revoked.store(true, Ordering::SeqCst);
    assert_eq!(
        reload(config.clone()).await.unwrap()[0].provider_groups,
        ["gemini"]
    );
    assert_eq!(rejections.load(Ordering::SeqCst), 1);

    for (live, expected) in [(false, "1 active"), (true, "day 45% used")] {
        let error = report(config.clone(), Some("devin"), true, live)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("rejected"), "{error}");
        let healthy = report(independent.clone(), Some("devin"), true, live)
            .await
            .unwrap();
        // The independent key can refresh normally when its report expires.
        assert!(healthy.contains(expected), "{healthy}");
    }
    assert_eq!(rejections.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn cpa_quota_probes_selected_vendors_and_plugin_without_disclosing_identifiers() {
    async fn fixtures(
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        bytes: axum::body::Bytes,
    ) -> Response {
        assert_eq!(bearer(&headers), ADMIN_KEY);
        if uri.path() == "/v8/management/credentials" {
            assert_eq!(method, Method::GET);
            return Json(json!({"files":[
                {"provider":"codex","auth_index":"codex-fixture-index","status":"active","name":"private@example.test",
                 "id_token":{"chatgpt_account_id":"private_codex_identifier",
                    "chatgpt_subscription_active_until":"2090-12-04T02:00:00Z"}},
                {"provider":"claude","auth_index":"claude-fixture-index","status":"active"},
                {"provider":"xai","auth_index":"xai-fixture-index","status":"active"},
                {"provider":"antigravity","auth_index":"antigravity-fixture-index","project_id":"private-project-fixture","status":"active"},
                {"provider":"kimi-ai","auth_index":"kimi-fixture-index","status":"active"},
                {"provider":"kiro","auth_index":"kiro-fixture-index","quota_plugin_id":"fixture-quota","supports_quota":true,"status":"active"},
                {"provider":"other","auth_index":"invalid-plugin-fixture","quota_plugin_id":"..","supports_quota":true,"status":"active"},
                {"provider":"meta","auth_index":"excluded-vendor-fixture","quota_plugin_id":"fixture-quota","supports_quota":true,"status":"active"},
            ]})).into_response();
        }
        if uri.path() == "/v8/management/plugins/fixture-quota/quota" {
            assert_eq!(method, Method::GET);
            assert_eq!(uri.query(), Some("auth_index=kiro-fixture-index"));
            return Json(json!({
                "subscription":{"tier_name":"Kiro Pro"},
                "groups":[{"display_name":"Credits","buckets":[{"window":"Plan","remaining_fraction":0.4}]}]
            })).into_response();
        }
        assert_eq!(uri.path(), "/v8/management/requests/api-call");
        assert_eq!(method, Method::POST);
        let command: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(command["header"]["Authorization"], "Bearer $TOKEN$");
        let vendor = command["url"].as_str().unwrap();
        let mut status = 200;
        let result = match vendor {
            "https://chatgpt.com/backend-api/wham/usage" => {
                assert_eq!(command["auth_index"], "codex-fixture-index");
                assert_eq!(
                    command["header"]["Chatgpt-Account-Id"],
                    "private_codex_identifier"
                );
                json!({
                    "plan_type":"pro-lite",
                    "rate_limit":{"primary_window":{"used_percent":24,"limit_window_seconds":604800},
                        "secondary_window":{"used_percent":8,"limit_window_seconds":18000}},
                    "additional_rate_limits":[{"limitName":"Codex Spark","rateLimit":{"primaryWindow":{"usedPercent":100,"limitWindowSeconds":604800}}}],
                    "credits":{"balance":"12.75"},"rate_limit_reset_credits":{"available_count":2}
                })
            }
            "https://api.anthropic.com/api/oauth/usage" => {
                assert_eq!(command["auth_index"], "claude-fixture-index");
                assert_eq!(command["header"]["anthropic-beta"], "oauth-2025-04-20");
                json!({
                    "five_hour":{"utilization":38},
                    "limits":[{"kind":"weekly_scoped","scope":{"model":{"display_name":"Fable 5"}},"percent":90,"is_active":true}],
                    "extra_usage":{"is_enabled":true,"used_credits":250,"monthly_limit":1000}
                })
            }
            "https://api.anthropic.com/api/oauth/profile" => json!({
                "organization":{"rate_limit_tier":"default_claude_max_20x","email":"private@example.test"}
            }),
            "https://cli-chat-proxy.grok.com/v1/billing?format=credits" => {
                assert_eq!(command["auth_index"], "xai-fixture-index");
                assert_eq!(command["header"]["x-xai-token-auth"], "xai-grok-cli");
                json!({"config":{"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY","end":"2090-12-04T02:00:00Z"},
                    "productUsage":[{"product":"GrokBuild","usagePercent":30}]}})
            }
            "https://cli-chat-proxy.grok.com/v1/billing" => json!({"config":{
                "monthlyLimit":{"val":15000},"used":{"val":"3000"},"onDemandCap":{"val":0},"prepaidBalance":{"val":1250}
            }}),
            "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary" => {
                assert_eq!(command["method"], "POST");
                let data: Value = serde_json::from_str(command["data"].as_str().unwrap()).unwrap();
                assert_eq!(data["project"], "private-project-fixture");
                status = 503;
                json!({})
            }
            "https://daily-cloudcode-pa.sandbox.googleapis.com/v1internal:retrieveUserQuotaSummary" => {
                json!({"groups":[
                    {"displayName":"Gemini Pro","buckets":[{"window":"5h","remainingFraction":0.0}]},
                    {"displayName":"Gemini Flash","buckets":[{"window":"weekly","remainingFraction":"20%"}]}
                ]})
            }
            "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist" => {
                json!({"paidTier":{"id":"g1-pro-tier"}})
            }
            "https://api.kimi.ai/coding/v1/usages" => {
                assert_eq!(command["auth_index"], "kimi-fixture-index");
                json!({"limits":[{"window":{"duration":300,"timeUnit":"TIME_UNIT_MINUTE"},"detail":{"limit":100,"remaining":75}}],
                       "usages":{"limit_month_total":{"used_ratio":0.55}}})
            }
            _ => panic!("Unsupported probe sent: {vendor}"),
        };
        Json(json!({"status_code":status,"body":result.to_string()})).into_response()
    }

    let operations = Arc::new(Mutex::new(Vec::new()));
    let service = operations.clone();
    let proxy = Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, bytes: axum::body::Bytes| {
            let service = service.clone();
            async move {
                service.lock().unwrap().push((
                    uri.path().to_owned(),
                    serde_json::from_slice::<Value>(&bytes)
                        .ok()
                        .and_then(|body| body["url"].as_str().map(str::to_owned)),
                ));
                fixtures(method, uri, headers, bytes).await
            }
        },
    );
    let (address, server) = serve(proxy).await;
    let mut settings = CliproxyApiOptions::default();
    settings.management_api_key = ADMIN_KEY.into();
    let config = fixture_config(address, settings);

    let codex = report(config.clone(), Some("codex"), true, true)
        .await
        .unwrap();
    assert!(codex.contains("Codex · 1 account · 1 have room"));
    assert!(
        codex.contains("wk 24% used")
            && codex.contains("5h 8% used")
            && codex.contains("codex spark wk 100% used")
    );
    assert!(
        codex.contains("credits 12.75")
            && codex.contains("2 resets banked")
            && codex.contains("subscription until Dec 04")
    );
    assert_eq!(operations.lock().unwrap().len(), 2);
    let cached = report(config.clone(), Some("codex"), true, true).await.unwrap();
    assert!(cached.contains("Cached ") && cached.ends_with(&codex));
    assert_eq!(operations.lock().unwrap().len(), 2);

    let output = report(config.clone(), None, true, true)
        .await
        .unwrap();
    for figure in [
        "max20",
        "fable 90% used",
        "extra on ($2.50/$10.00)",
        "wk no figure yet",
        "mo 20% used",
        "grokbuild 30%",
        "payg off",
        "prepaid $12.50",
        "Gemini Pro 5h 100% used",
        "Gemini Flash wk 80% used",
        "5h 25% used",
        "mo 55% used",
        "kiro_pro",
        "Credits Plan 60% used",
    ] {
        assert!(output.contains(figure), "missing {figure}: {output}");
    }
    assert!(output.contains("Antigravity · 1 account · 1 have room"));
    assert!(output.contains("out: Gemini Pro"), "{output}");
    for private in [
        "private@example.test",
        "private_codex_identifier",
        "private-project-fixture",
        "fixture-index",
        "fixture-quota",
        "Meta",
        "$TOKEN$",
    ] {
        assert!(
            !output.contains(private),
            "private quota output contained {private}"
        );
    }
    let before_plugin = operations.lock().unwrap().len();
    let plugin = report(config, Some("plugin"), true, true)
        .await
        .unwrap();
    assert!(plugin.contains("kiro_pro") && !plugin.contains("Codex"));
    assert_eq!(
        &operations.lock().unwrap()[before_plugin..],
        [("/v8/management/plugins/fixture-quota/quota".into(), None)]
    );
    server.abort();
}

const CLIENT_KEY: &str = "fixture-client";
const ADMIN_KEY: &str = "fixture-management";
const BILL_KEY: &str = "fixture-billing";
const GROUP_KEY: &str = "fixture-priority";
const EMPTY_KEY: &str = "fixture-no-models";
const SHARED: &str = "pool/shared";
const VISION: &str = "vision-model";
const GROUP_ONLY: &str = "grok-single";
const FABLE: &str = "claude-fable-5";

fn bearer(headers: &HeaderMap) -> &str {
    headers
        .get("authorization")
        .and_then(|header| header.to_str().ok())
        .and_then(|header| header.strip_prefix("Bearer "))
        .unwrap_or_default()
}

#[derive(Default)]
struct Proxy {
    management_calls: AtomicUsize,
}

async fn proxy(
    State(state): State<Arc<Proxy>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    assert_eq!(
        method,
        Method::GET,
        "direct inference bypassed the billing gateway"
    );
    let path = uri.path();
    if path.starts_with("/proxy/v8/management/") {
        assert_eq!(bearer(&headers), ADMIN_KEY);
        assert!(!headers.contains_key("x-api-key"));
        state.management_calls.fetch_add(1, Ordering::SeqCst);
        let payload = match path {
            "/proxy/v8/management/credentials" => json!({"files":[
                {"provider":"Codex","name":"codex & team.json","request_history":{"ignore":"opaque"}},
                {"type":"x-ai","id":"xai.json"},
                {"provider":"codex","name":"disabled.json","disabled":true},
            ]}),
            "/proxy/v8/management/credentials/models" => match query["name"].as_str() {
                "codex & team.json" => json!({"models":[{"id":SHARED},{"id":"management-only"}]}),
                "xai.json" => json!({"models":[{"id":SHARED},{"id":GROUP_ONLY}]}),
                _ => panic!("Selected an unexpected management credential"),
            },
            "/proxy/v8/management/routing/model-definitions/codex" => json!({"models":[
                {"id":"shared","context_length":325000,"max_completion_tokens":25000,
                 "thinking":{"levels":["high","low","invalid","low"]},"supportedInputModalities":["text"]},
            ]}),
            "/proxy/v8/management/routing/model-definitions/xai" => json!({"models":[
                {"id":GROUP_ONLY,"thinking":{},"outputTokenLimit":4148},
            ]}),
            _ => panic!("Unexpected management path"),
        };
        return Json(payload).into_response();
    }
    assert_eq!(bearer(&headers), CLIENT_KEY);
    let payload = match path {
        "/proxy/v1/models"
            if headers
                .get("user-agent")
                .is_some_and(|value| value.to_str().unwrap().contains("grok-shell-compatible")) =>
        {
            json!({"data":[
                {"id":SHARED,"context_window":200000,"reasoning_efforts":[{"value":"medium"},{"value":"max"}]},
                {"id":FABLE,"context_window":100000,"reasoning_efforts":[{"value":"high"}]},
                {"id":"supplement-only","context_window":8000},
            ]})
        }
        "/proxy/v1/models" if headers.contains_key("anthropic-version") => {
            assert_eq!(headers["anthropic-version"], "2023-06-01");
            json!({"data":[
                {"id":VISION,"max_tokens":64000},
                {"id":"claude-fable-5-dd-5-elbaf-edualc","max_tokens":7000},
            ]})
        }
        "/proxy/v1/models" => json!({"data":[
            {"id":SHARED,"owned_by":"anthropic"},
            {"id":VISION,"owned_by":"google"},
            {"id":GROUP_ONLY,"owned_by":"xai"},
            {"id":FABLE,"owned_by":"anthropic"},
            {"id":"unsold","owned_by":"google"},
        ]}),
        "/proxy/v1beta/models" => json!({"models":[
            {"name":format!("models/{VISION}"),"inputTokenLimit":50000,"outputTokenLimit":8000,"supportedInputModalities":["TEXT","IMAGE"]},
            {"name":format!("models/{SHARED}"),"outputTokenLimit":4000,"supportedInputModalities":["image"]},
        ]}),
        _ => panic!("Unexpected public path"),
    };
    Json(payload).into_response()
}

#[derive(Default)]
struct Billing {
    catalog_fails: AtomicBool,
    requests: Mutex<Vec<(String, String, Value)>>,
}

async fn billing(
    State(state): State<Arc<Billing>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let key = bearer(&headers);
    assert!([BILL_KEY, GROUP_KEY, EMPTY_KEY].contains(&key));
    let path = uri.path();
    if method == Method::GET {
        assert_eq!(path, "/paid/v1/models");
        if state.catalog_fails.load(Ordering::SeqCst) {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        let data = match key {
            BILL_KEY => json!([{"id":SHARED},{"id":VISION},{"id":FABLE},{"id":"billing-only"}]),
            GROUP_KEY => json!([{"id":SHARED},{"id":GROUP_ONLY}]),
            EMPTY_KEY => json!([]),
            _ => unreachable!(),
        };
        return Json(json!({"data":data})).into_response();
    }
    assert_eq!(method, Method::POST);
    let text = match path {
        "/paid/v1/chat/completions" => concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Chat\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ),
        "/paid/v1/responses" => concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Responses\"}\n\n",
            "data: {\"type\":\"response.completed\"}\n\n",
        ),
        "/paid/v1/messages" => {
            assert_eq!(headers["x-api-key"], key);
            assert_eq!(headers["anthropic-version"], "2023-06-01");
            include_str!("../../../engine/src/provider/fixtures/anthropic_text.sse")
        }
        _ => panic!("Unexpected billing inference path"),
    };
    state.requests.lock().unwrap().push((
        path.to_owned(),
        key.to_owned(),
        serde_json::from_slice(&body).unwrap(),
    ));
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        text,
    )
        .into_response()
}

fn fixture_config(base_url: String, settings: CliproxyApiOptions) -> Config {
    Config {
        base_url,
        model: SHARED.into(),
        kind: ProviderKind::CliProxyApi,
        api_key: CLIENT_KEY.into(),
        commandcode_env_zdr: None,
        cliproxyapi: Some(Arc::new(settings)),
    }
}

#[tokio::test]
async fn cliproxyapi_catalog_and_billing_use_three_credential_scopes() {
    let proxy_state = Arc::new(Proxy::default());
    let billing_state = Arc::new(Billing::default());
    let (proxy_url, proxy_server) = serve(
        Router::new()
            .fallback(proxy)
            .with_state(proxy_state.clone()),
    )
    .await;
    let (billing_url, billing_server) = serve(
        Router::new()
            .fallback(billing)
            .with_state(billing_state.clone()),
    )
    .await;
    let mut settings = CliproxyApiOptions::default();
    settings.management_api_key = ADMIN_KEY.into();
    settings.billing = Some(BillingGateway {
        base_url: format!("{billing_url}/paid/v1"),
        api_key: BILL_KEY.into(),
    });
    settings.groups.extend([
        (
            "xai".into(),
            GroupOverride {
                api_mode: Some(Wire::ChatCompletions),
                billing_api_key: GROUP_KEY.into(),
                ..Default::default()
            },
        ),
        (
            "vision".into(),
            GroupOverride {
                models: vec!["vision-[mM]odel".into()],
                display_name: "Image models".into(),
                ..Default::default()
            },
        ),
        (
            "empty".into(),
            GroupOverride {
                models: vec!["*".into()],
                billing_api_key: EMPTY_KEY.into(),
                ..Default::default()
            },
        ),
    ]);
    let config = fixture_config(format!("{proxy_url}/proxy/v1/responses"), settings);
    let models = reload(config.clone()).await.unwrap();
    assert_eq!(models.len(), 4);
    let find = |id| models.iter().find(|model| model.id == id).unwrap();
    let shared = find(SHARED);
    assert_eq!(shared.provider_groups, ["codex", "xai"]);
    assert_eq!(shared.context_length, Some(325000));
    assert_eq!(shared.max_output_tokens, Some(25000));
    assert_eq!(shared.supports_vision, Some(false));
    assert_eq!(shared.reasoning_efforts, ["low", "high"]);
    let vision = find(VISION);
    assert_eq!(vision.provider_groups, ["gemini", "vision"]);
    assert_eq!(vision.context_length, Some(50000));
    assert_eq!(vision.max_output_tokens, Some(8000));
    assert_eq!(vision.supports_vision, Some(true));
    assert_eq!(find(FABLE).max_output_tokens, Some(7000));
    assert!(find(GROUP_ONLY).group_only);
    assert!(find(GROUP_ONLY).supports("reasoning_effort"));
    assert!(find(GROUP_ONLY).reasoning_efforts.is_empty());

    billing_state.catalog_fails.store(true, Ordering::SeqCst);
    let after = reload(config.clone()).await.unwrap();
    assert_eq!(
        after
            .iter()
            .map(|model| (&model.id, &model.provider_groups))
            .collect::<Vec<_>>(),
        models
            .iter()
            .map(|model| (&model.id, &model.provider_groups))
            .collect::<Vec<_>>()
    );
    // Changing the display configuration creates a cold in-memory catalog.
    // The last billing lists remain usable while the gateway is unavailable.
    let mut cold = config.clone();
    Arc::make_mut(cold.cliproxyapi.as_mut().unwrap())
        .groups
        .get_mut("vision")
        .unwrap()
        .display_name = "Vision models".into();
    let restored = reload(cold).await.unwrap();
    assert_eq!(
        restored
            .iter()
            .map(|model| (&model.id, &model.provider_groups))
            .collect::<Vec<_>>(),
        models
            .iter()
            .map(|model| (&model.id, &model.provider_groups))
            .collect::<Vec<_>>()
    );
    assert_eq!(proxy_state.management_calls.load(Ordering::SeqCst), 5);

    for (model, group, effort, expected) in [
        (SHARED, None, "medium", "Chat"),
        (SHARED, Some("codex"), "high", "Responses"),
        (SHARED, Some("xai"), "xhigh", "Chat"),
        (FABLE, Some("claude"), "high", "Hello 🌏"),
        (GROUP_ONLY, Some("xai"), "low", "Chat"),
    ] {
        let config = Config {
            model: model.into(),
            ..config.clone()
        };
        let profile = tempfile::tempdir().unwrap();
        let mut session = Session::open_for_profile(profile.path(), None, profile.path()).unwrap();
        let (events, _receive) = async_channel::unbounded();
        session.turn_with_options(config, GenerationOptions {
            provider_group: group.map(str::to_owned),
            reasoning_effort: Some(effort.into()),
            ..Default::default()
        }, "Test the configured route".into(), vec![], events, CancellationToken::new()).await.unwrap();
        let turn = session.history().turns.last().unwrap();
        let text: String = turn.entries.iter().filter_map(|entry| match entry {
            Entry::Assistant { text, .. } => Some(text.as_str()),
            _ => None,
        }).collect();
        assert_eq!(text, expected, "{:?}", turn.status);
    }
    let requests = billing_state.requests.lock().unwrap();
    assert_eq!(requests[0].0, "/paid/v1/chat/completions");
    assert_eq!(requests[0].1, BILL_KEY);
    assert_eq!(requests[0].2["reasoning_effort"], "low");
    assert_eq!(requests[1].0, "/paid/v1/responses");
    assert_eq!(requests[1].1, BILL_KEY);
    assert_eq!(requests[1].2["reasoning"], json!({"effort":"high"}));
    assert_eq!(requests[2].1, GROUP_KEY);
    assert_eq!(requests[2].2["model"], SHARED);
    assert_eq!(requests[2].2["reasoning_effort"], "high");
    assert_eq!(requests[3].2["output_config"]["effort"], "high");
    assert_eq!(requests[3].2["max_tokens"], 7000);
    assert_eq!(requests[4].1, GROUP_KEY);
    proxy_server.abort();
    billing_server.abort();
}

#[tokio::test]
async fn cliproxyapi_stops_rejected_management_key_and_supports_legacy_api() {
    let denied = Arc::new(AtomicUsize::new(0));
    let state = denied.clone();
    let router = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let state = state.clone();
        async move {
            let payload = match uri.path() {
                "/v1/models" => {
                    assert!(["fixture-client", "another-client"].contains(&bearer(&headers)));
                    json!({"data":[{"id":SHARED,"owned_by":"google"}]})
                }
                "/v8/management/credentials" => {
                    if bearer(&headers) == ADMIN_KEY {
                        state.fetch_add(1, Ordering::SeqCst);
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    assert_eq!(bearer(&headers), "rotated-management");
                    return StatusCode::NOT_FOUND.into_response();
                }
                "/v0/management/auth-files" => {
                    json!({"files":[{"provider":"kiro","name":"kiro.json"}]})
                }
                "/v0/management/auth-files/models" => json!({"models":[{"id":SHARED}]}),
                "/v0/management/model-definitions/kiro" => {
                    json!({"models":[{"id":SHARED,"context_length":200000}]})
                }
                _ => return StatusCode::NOT_FOUND.into_response(),
            };
            Json(payload).into_response()
        }
    });
    let (url, server) = serve(router).await;
    let mut settings = CliproxyApiOptions::default();
    settings.management_api_key = ADMIN_KEY.into();
    let config = fixture_config(format!("{url}/v1"), settings);
    for token in [CLIENT_KEY, "another-client"] {
        let config = Config {
            api_key: token.to_owned(),
            ..config.clone()
        };
        assert_eq!(
            reload(config).await.unwrap()[0].provider_groups,
            ["gemini"]
        );
    }
    assert_eq!(denied.load(Ordering::SeqCst), 1);
    let mut config = config;
    Arc::make_mut(config.cliproxyapi.as_mut().unwrap()).management_api_key =
        "rotated-management".into();
    let models = reload(config).await.unwrap();
    assert_eq!(models[0].provider_groups, ["kiro"]);
    assert_eq!(models[0].context_length, Some(200000));
    server.abort();
}

#[tokio::test]
async fn cliproxyapi_groups_catalog_models_and_routes_each_model() {
    use axum::{
        body::{Body, Bytes},
        http::Uri,
        routing::{get, post},
    };
    use std::convert::Infallible;
    register();

    const OPENAI_TEXT: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    const ANTHROPIC_TEXT: &str = include_str!("../../../engine/src/provider/fixtures/anthropic_text.sse");

    fn sse(text: &'static str) -> Response {
        let chunks = text.as_bytes().chunks(7)
            .map(|part| Ok::<_, Infallible>(Bytes::copy_from_slice(part))).collect::<Vec<_>>();
        Response::builder()
            .header("content-type", "text/event-stream; charset=utf-8")
            .body(Body::from_stream(futures_util::stream::iter(chunks)))
            .unwrap()
    }

    let catalog_calls = Arc::new(AtomicUsize::new(0));
    let seen = catalog_calls.clone();
    let app = Router::new()
        .route("/proxy/v1/models", get(move |headers: HeaderMap, uri: Uri| {
            let seen = seen.clone();
            async move {
                seen.fetch_add(1, Ordering::SeqCst);
                assert!(uri.query().is_none());
                let models = match headers["authorization"].to_str().unwrap() {
                    "Bearer catalog-test-key" => json!([
                        {"id":"shared-model","owned_by":"openai"},
                        {"id":"messages-model","owned_by":"anthropic"},
                        {"id":"chat-model","owned_by":"google"},
                        {"id":"devin/claude-opus-5","owned_by":"anthropic"},
                        {"id":"devin/gpt-5-5","owned_by":"openai"},
                        {"id":"devin/swe-2","owned_by":"cognition"},
                        {"id":"team/devin/claude-fable-5-2","owned_by":"anthropic"},
                    ]),
                    "Bearer second-test-key" => json!([{"id":"shared-model","owned_by":"google"}]),
                    key => panic!("Unexpected test key {key}"),
                };
                Json(json!({"data":models}))
            }
        }))
        .route("/proxy/v1/chat/completions", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            let key = if body["model"] == "shared-model" { "second-test-key" } else { "catalog-test-key" };
            assert_eq!(headers["authorization"], format!("Bearer {key}").as_str());
            assert!(body["messages"].is_array());
            sse(OPENAI_TEXT)
        }))
        .route("/proxy/v1/messages", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["x-api-key"], "catalog-test-key");
            assert_eq!(headers["anthropic-version"], "2023-06-01");
            assert_eq!(body["model"], "messages-model");
            sse(ANTHROPIC_TEXT)
        }))
        .route("/proxy/v1/responses", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["authorization"], "Bearer catalog-test-key");
            assert!(!headers.contains_key("originator"));
            assert_eq!(body["model"], "shared-model");
            assert!(body["input"].is_array());
            sse(concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Responses\"}\n\n",
                "data: {\"type\":\"response.completed\"}\n\n",
            ))
        }));
    let (base, server) = serve(app).await;
    let config = Config {
        base_url: format!("{base}/proxy"),
        model: String::new(),
        api_key: "catalog-test-key".into(),
        kind: ProviderKind::CliProxyApi,
        commandcode_env_zdr: None,
        cliproxyapi: None,
    };
    let models = models::discover(config.clone()).await.unwrap();
    let groups = models.iter().map(|model| (model.id.as_str(), model.provider_groups[0].as_str())).collect::<Vec<_>>();
    assert_eq!(groups, [
        ("chat-model", "gemini"),
        ("devin/claude-opus-5", "devin"),
        ("devin/gpt-5-5", "devin"),
        ("devin/swe-2", "devin"),
        ("messages-model", "claude"),
        ("shared-model", "codex"),
        ("team/devin/claude-fable-5-2", "devin"),
    ]);
    for (model, text) in [
        ("chat-model", "Hello"),
        ("devin/claude-opus-5", "Hello"),
        ("devin/gpt-5-5", "Hello"),
        ("devin/swe-2", "Hello"),
        ("team/devin/claude-fable-5-2", "Hello"),
        ("messages-model", "Hello 🌏"),
        ("shared-model", "Responses"),
        ("unlisted-model", "Hello"),
    ] {
        let config = Config { model: model.into(), ..config.clone() };
        let reply = mercury_engine::oneshot(config, "Be brief.", "Hello").await
            .unwrap_or_else(|error| panic!("{model}: {error}"));
        assert_eq!(reply, text);
    }
    assert_eq!(catalog_calls.load(Ordering::SeqCst), 3);

    // A second key at the same URL sees a different owner for the same model.
    let config = Config { model: "shared-model".into(), api_key: "second-test-key".into(), ..config };
    assert_eq!(mercury_engine::oneshot(config, "Be brief.", "Hello").await.unwrap(), "Hello");
    assert_eq!(catalog_calls.load(Ordering::SeqCst), 4);
    server.abort();
}
