use super::*;
use axum::{
    Json, Router,
    extract::State,
    routing::{get, post},
};
use chrono::TimeDelta;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

async fn serve(router: Router) -> (Url, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, task)
}

#[test]
fn version_shape_and_order_match_the_reference() {
    assert_eq!(Version::parse("v8.2").unwrap().order, [8, 2, 0]);
    assert_eq!(Version::parse("8.2.0.99-dev.4").unwrap().order, [8, 2, 0]);
    assert_eq!(Version::parse("8.2.1+edge").unwrap().order, [8, 2, 1]);
    for invalid in [
        "8",
        "vv8.2",
        "8.2-",
        "8..2",
        "8.2.0.1.3",
        " 8.2",
        "8.2+abc/jwt",
    ] {
        assert!(Version::parse(invalid).is_none(), "{invalid}");
    }
}

#[test]
fn account_health_reports_renewal_and_cooldown_without_private_data() {
    let now = Utc::now();
    let retry = now + TimeDelta::minutes(11);
    let expires = now + TimeDelta::minutes(37);
    let error = account(
        &json!({
            "provider":"devin",
            "status":"error",
            "name":"devin-example@example.com",
            "auth_index":"private-index",
            "status_message":"Subscription expired at https://internal.test for user@example.com on ::1. Renew private-index.",
        }),
        1,
        now,
        &["private-admin-key"],
    );
    let cooling = account(
        &json!({
            "provider":"devin",
            "status":"active",
            "requires_sign_in":true,
            "renewal_state":"sign_in_required",
            "access_token_expires_at":expires.to_rfc3339(),
            "cooldowns":[
                {"scope":"credential", "retry_at":(now + TimeDelta::minutes(3)).to_rfc3339(), "reason":"transient_error"},
                {"scope":"credential", "retry_at":retry.to_rfc3339(), "reason":"quota"}
            ],
        }),
        2,
        now,
        &[],
    );
    let limited = account(
        &json!({
            "provider":"devin",
            "status":"active",
            "quota":{
                "observed_at":(now - TimeDelta::minutes(5)).to_rfc3339(),
                "signals":{
                    "daily_quota_remaining_percent":"0%",
                    "daily_quota_reset_at":retry.to_rfc3339()
                }
            }
        }),
        3,
        now,
        &[],
    );

    let error_text = account_row(&error, now, false);
    assert!(error_text.contains("Subscription expired"), "missing subscription status");
    assert!(error_text.contains("Renew"), "missing renewal guidance");
    for secret in [
        "internal.test",
        "user@example.com",
        "private-index",
        "devin-example@example.com",
        "::1",
    ] {
        assert!(!error_text.contains(secret), "health report exposes a private field");
    }
    let cooling_text = account_row(&cooling, now, false);
    assert!(cooling_text.contains(&format!("cooling until {}", utc(retry))));
    assert!(cooling_text.contains("vendor limit reached"));
    assert!(cooling_text.contains(&format!("token valid until {}", utc(expires))));
    assert_eq!(cooling.state(retry + TimeDelta::seconds(1)), "active");
    assert_eq!(cooling.state(expires + TimeDelta::seconds(1)), "error");
    let summary = health_summary("Devin".into(), &[&error, &cooling, &limited], now, true);
    for marker in ["next retry", "next free", "1 requires sign-in"] {
        assert!(summary.contains(marker), "health summary is missing {marker}");
    }
    let limited_text = account_row(&limited, now, false);
    assert!(limited_text.contains("day 100% used"));
    assert!(limited_text.contains("5m ago"));
    assert!(
        masked_diagnostic(
            &json!("Authorization: Bearer forbidden-value\nlookup internal"),
            &[],
        )
        .is_none()
    );
}

#[derive(Default)]
struct Calls {
    v8: AtomicUsize,
    v0: AtomicUsize,
    plugin: AtomicUsize,
}

#[tokio::test]
async fn header_only_legacy_release_skips_devin_and_checks_other_providers() {
    let probes = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(V0_LIST, get(|| async {
            ([("x-cpa-version", "v7.3.1")], Json(json!({"files":[
                {"provider":"devin","status":"active","auth_index":"devin-fixture","quota":{
                    "signals":{"daily_quota_remaining_percent":"77%"}
                }},
                {"provider":"codex","status":"active","auth_index":"codex-fixture"},
            ]})))
        }))
        .route("/v0/management/api-call", post(
            |State(probes): State<Arc<Mutex<Vec<String>>>>, Json(body): Json<Value>| async move {
                let index = body["auth_index"].as_str().unwrap();
                probes.lock().unwrap().push(index.to_owned());
                if index == "codex-fixture" {
                    Json(json!({
                        "status_code":200,
                        "body":json!({"rate_limit":{"primary_window":{"used_percent":24}}}).to_string(),
                    }))
                } else {
                    Json(json!({"status_code":401,"body":"{}"}))
                }
            },
        ))
        .with_state(probes.clone());
    let (endpoint, server) = serve(app).await;
    let mut settings = mercury_engine::cliproxyapi::CliproxyApiOptions::default();
    settings.management_api_key = "legacy-devin-fixture".into();
    let config = Config {
        kind: mercury_engine::ProviderKind::CliProxyApi,
        base_url: endpoint.to_string(),
        cliproxyapi: Some(Arc::new(settings)),
        ..Default::default()
    };
    let client = Client::builder().no_proxy().build().unwrap();

    let health = report(&config, &client, Some("devin"), true, false)
        .await
        .unwrap();
    assert!(health.contains("day 23% used"), "{health}");
    assert!(probes.lock().unwrap().is_empty());
    let quota = report(&config, &client, None, true, true).await.unwrap();
    assert!(
        quota.contains("Devin live quota requires CLIProxyAPI v7.3.2 or newer"),
        "{quota}"
    );
    assert!(quota.contains("5h 24% used"), "{quota}");
    assert_eq!(probes.lock().unwrap().as_slice(), ["codex-fixture"]);
    server.abort();
}

#[tokio::test]
async fn health_reads_recorded_claude_and_codex_quota_from_the_listing() {
    let observed = Utc::now() - TimeDelta::minutes(5);
    let claude_reset = observed + TimeDelta::hours(4);
    let codex_reset = observed + TimeDelta::hours(2);
    let accounts = json!({"files":[
        {"provider":"claude","status":"active","quota":{
            "observed_at":observed.to_rfc3339(),
            "signals":{
                "Anthropic-Ratelimit-Unified-5h-Utilization":"0.75",
                "Anthropic-Ratelimit-Unified-7d-Utilization":"1.0",
                "Anthropic-Ratelimit-Unified-7d-Reset":claude_reset.timestamp().to_string()
            }
        }},
        {"provider":"codex","status":"active","quota":{
            "observed_at":observed.to_rfc3339(),
            "signals":{
                "X-Codex-Primary-Used-Percent":"100",
                "X-Codex-Primary-Window-Minutes":"300",
                "X-Codex-Primary-Reset-After-Seconds":"7200",
                "X-Codex-Secondary-Used-Percent":"29",
                "X-Codex-Secondary-Window-Minutes":"10080"
            }
        }}
    ]});
    let listings = Arc::new(AtomicUsize::new(0));
    let count = listings.clone();
    let unexpected = Arc::new(AtomicUsize::new(0));
    let unexpected_requests = unexpected.clone();
    let app = Router::new()
        .route(V8_LIST, get(move || async move {
            count.fetch_add(1, Ordering::Relaxed);
            Json(accounts)
        }))
        .fallback(move || async move {
            unexpected_requests.fetch_add(1, Ordering::Relaxed);
            StatusCode::NOT_FOUND
        });
    let (endpoint, server) = serve(app).await;
    let key = "recorded-quota-fixture";
    let pool = Pool { endpoint, credential: key_digest(key) };
    let client = Client::builder().no_proxy().build().unwrap();

    for (provider, markers) in [
        ("claude", ["5h 75% used".into(), format!("wk 100% used → {}", utc(claude_reset))]),
        ("codex", [format!("5h 100% used → {}", utc(codex_reset)), "wk 29% used".into()]),
    ] {
        let view = fetch(&client, &pool, key, Some(provider), false, &[key])
            .await
            .ok()
            .unwrap();
        let text = render(&view, Some(provider), true, false, false, None);
        for marker in markers {
            assert!(text.contains(&marker), "{text}");
        }
        assert!(text.contains("last seen") && text.contains("5m ago"), "{text}");
    }
    assert_eq!(listings.load(Ordering::Relaxed), 1);
    assert_eq!(unexpected.load(Ordering::Relaxed), 0);
    server.abort();
}

#[tokio::test]
async fn quota_stops_after_both_api_routes_are_missing_even_after_plugin_auth() {
    let calls = Arc::new(Calls::default());
    let app = Router::new()
        .route(V8_LIST, get(|| async {
            Json(json!({"files":[
                {"provider":"kiro","status":"active","auth_index":"kept","supports_quota":true,"quota_plugin_id":"kiro"},
                {"provider":"codex","status":"active","auth_index":"first"},
                {"provider":"codex","status":"active","auth_index":"second"},
                {"provider":"codex","status":"active","auth_index":"third"}
            ]}))
        }))
        .route("/v8/management/plugins/kiro/quota", get(|State(calls): State<Arc<Calls>>| async move {
            calls.plugin.fetch_add(1, Ordering::Relaxed);
            Json(json!({"groups":[{"displayName":"Weekly","buckets":[{"window":"weekly","remainingFraction":0.5}]}]}))
        }))
        .route("/v8/management/requests/api-call", post(|State(calls): State<Arc<Calls>>| async move {
            calls.v8.fetch_add(1, Ordering::Relaxed);
            StatusCode::NOT_FOUND
        }))
        .route("/v0/management/api-call", post(|State(calls): State<Arc<Calls>>| async move {
            calls.v0.fetch_add(1, Ordering::Relaxed);
            StatusCode::NOT_FOUND
        }))
        .with_state(calls.clone());
    let (endpoint, server) = serve(app).await;
    let key = "dual-route-fixture";
    let pool = Pool {
        endpoint,
        credential: key_digest(key),
    };
    let client = Client::builder().no_proxy().build().unwrap();

    let result = fetch(&client, &pool, key, None, true, &[key]).await;
    assert!(matches!(result, Err(FetchError::MissingApiCall)));
    assert_eq!(calls.plugin.load(Ordering::Relaxed), 1);
    assert_eq!(calls.v8.load(Ordering::Relaxed), 1);
    assert_eq!(calls.v0.load(Ordering::Relaxed), 1);

    let plugin = fetch(&client, &pool, key, Some("plugin"), true, &[key])
        .await
        .ok()
        .unwrap();
    let plugin_text = render(&plugin, Some("plugin"), true, true, false, None);
    assert!(plugin_text.contains("Weekly wk 50% used"), "{plugin_text}");
    assert_eq!(calls.plugin.load(Ordering::Relaxed), 2);
    assert_eq!(calls.v8.load(Ordering::Relaxed), 1);
    assert_eq!(calls.v0.load(Ordering::Relaxed), 1);
    server.abort();
}

#[tokio::test]
async fn command_distinguishes_aliases_and_reports_no_data_without_stale_quota() {
    let calls = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            V8_LIST,
            get(|| async {
                Json(json!({"files":[
                    {"provider":"xai","status":"active","auth_index":"grok-fixture"},
                    {"provider":"devin","status":"active","auth_index":"plan-only","quota":{
                        "signals":{"daily_quota_remaining_percent":"24%"}
                    }},
                    {"provider":"devin","status":"active","auth_index":"almost-full"}
                ]}))
            }),
        )
        .route(
            "/v8/management/requests/api-call",
            post(
                |State(calls): State<Arc<AtomicUsize>>, Json(body): Json<Value>| async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    let scope = &body["auth_index"];
                    let response = if scope == "plan-only" {
                        json!({"userStatus":{"planStatus":{"planInfo":{"planName":"Teams Pro"}}}})
                    } else {
                        assert_eq!(scope, "almost-full");
                        json!({"userStatus":{"planStatus":{"dailyQuotaRemainingPercent":0.4}}})
                    };
                    Json(json!({"status_code":200, "body":response.to_string()}))
                },
            ),
        )
        .with_state(calls.clone());
    let (endpoint, server) = serve(app).await;
    let profile = tempfile::tempdir().unwrap();
    let mut cpa = mercury_engine::cliproxyapi::CliproxyApiOptions::default();
    cpa.management_api_key = "status-fixture-key".into();
    let config = Config {
        kind: mercury_engine::ProviderKind::CliProxyApi,
        base_url: endpoint.to_string(),
        api_key: "source-fixture-key".into(),
        cliproxyapi: Some(Arc::new(cpa)),
        ..Default::default()
    };

    super::super::register();
    let check = |args| super::super::command::run(profile.path(), config.clone(), args);
    let selection = check("current grok").await.unwrap();
    assert!(selection.contains("xAI · 1 account"), "{selection}");
    let hint = check("quota kimi.ai").await.unwrap();
    assert!(hint.contains("Specify an endpoint"), "{hint}");
    let unknown = check("quota current unknown").await.unwrap();
    assert!(
        unknown.contains("Available providers") && unknown.contains("xai"),
        "{unknown}"
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    let quota = check("quota current devin").await.unwrap();
    assert!(
        quota.contains("1 have room") && quota.contains("1 failed"),
        "{quota}"
    );
    assert!(quota.contains("day 99% used"), "{quota}");
    assert!(
        quota.contains("Vendor returned no quota figures"),
        "{quota}"
    );
    assert!(
        !quota.contains("day 100%") && !quota.contains("76% used"),
        "{quota}"
    );
    server.abort();
}
