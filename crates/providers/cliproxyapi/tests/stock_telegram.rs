#[allow(dead_code)]
#[path = "../../../plugins/telegram/tests/fixtures/mod.rs"]
mod fixtures;

use axum::{Json, Router, extract::Path, http::StatusCode, routing::{get, post}};
use fixtures::{BOT, Fixture, message, opening, status, until, wait_for_sent_replies};
use mercury_gateway_core::RunningGateway;
use mercury_telegram_plugin::STOCK_ADAPTER;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

#[tokio::test]
async fn telegram_cpa_replies_to_the_operator_without_a_model_turn() {
    mercury_cliproxyapi_plugin::register();
    let (_root, model, fixture, gateway) = opening().await;
    let mut settings = fixture.settings(true);
    settings["access"]["operators"] = json!(["42"]);
    fixture.create(&gateway, settings).await;
    let denied = message(77, 73, "/cpa quota");
    let allowed = message(78, 42, "/cpa quota");
    assert_eq!(fixture.receive(&gateway, &denied, true).await, StatusCode::NO_CONTENT);
    assert_eq!(fixture.receive(&gateway, &allowed, true).await, StatusCode::NO_CONTENT);
    until(|| !fixture.requests("sendMessage").is_empty()).await;
    let messages = fixture.requests("sendMessage");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["chat_id"], 42);
    assert_eq!(messages[0]["reply_parameters"]["message_id"], 278);
    assert!(messages[0]["text"].as_str().unwrap().contains("Use /cpa quota ENDPOINT"));
    assert!(model.requests().is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn telegram_model_picker_keeps_an_authoritative_empty_catalog() {
    mercury_cliproxyapi_plugin::register();
    use axum::response::IntoResponse;
    use mercury_engine::{Config, ProviderKind};
    use mercury_gateway_core::{Gateway, GatewayConfig, messaging::test_support::dispatch};

    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let listing = Arc::new(Mutex::new(None::<Value>));
    let catalog = listing.clone();
    let router = Router::new().route("/v1/models", get(move || {
        let response = catalog.lock().unwrap().clone();
        async move {
            match response {
                Some(body) => Json(body).into_response(),
                None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut config = GatewayConfig::new(root.path(), Config {
        base_url,
        model: "devin/retired".into(),
        api_key: format!("fixture-{}", root.path().file_name().unwrap().to_string_lossy()),
        kind: ProviderKind::CliProxyApi,
        ..Default::default()
    });
    config.stock_adapters.push(STOCK_ADAPTER);
    let gateway = Gateway::start(config).await.unwrap();
    let mut settings = fixture.settings(true);
    settings["access"]["operators"] = json!(["42"]);
    fixture.create(&gateway, settings).await;

    let ask = async |update, text: &str| {
        let index = fixture.requests("sendMessage").len();
        assert_eq!(fixture.receive(&gateway, &message(update, 42, text), true).await, StatusCode::NO_CONTENT);
        until(|| fixture.requests("sendMessage").len() > index).await;
        fixture.requests("sendMessage")[index].clone()
    };
    let unavailable = ask(100, "/model show current - --refresh").await;
    assert!(unavailable["reply_markup"].to_string().contains("devin/retired"));
    *listing.lock().unwrap() = Some(json!({"data":[{"id":"devin/retired","owned_by":"cognition"}]}));
    let populated = ask(101, "/model show current - --refresh").await;
    assert!(populated["reply_markup"].to_string().contains("devin/retired"));

    *listing.lock().unwrap() = Some(json!({"data":[]}));
    let empty = ask(102, "/model show current - --refresh").await;
    assert!(empty["text"].as_str().unwrap().contains("No matching models."));
    assert!(!empty["reply_markup"].to_string().contains("devin/retired"));
    let options = dispatch(&gateway, "model.options", &json!({}), true).await.unwrap();
    assert_eq!(options["providers"][0]["models"], json!([]));
    let rejected = ask(103, "/model devin/retired").await;
    assert!(rejected["text"].as_str().unwrap().contains("This model is unavailable"));

    *listing.lock().unwrap() = None;
    let cached = ask(104, "/model show current - --refresh").await;
    let text = cached["text"].as_str().unwrap();
    assert!(text.contains("Could not refresh the catalog"));
    assert!(text.contains("No matching models."));
    assert!(!cached["reply_markup"].to_string().contains("devin/retired"));
    let rejected = ask(105, "/model devin/retired").await;
    assert!(rejected["text"].as_str().unwrap().contains("This model is unavailable"));

    gateway.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn telegram_model_refresh_and_picker_route_to_a_named_cpa_group() {
    mercury_cliproxyapi_plugin::register();
    use axum::http::{HeaderMap, header};
    use mercury_engine::{Config, ProviderKind};
    use mercury_gateway_core::{Gateway, GatewayConfig};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let changed = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let saved_reads = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (catalog, reads_count, saved_count, inference) =
        (changed.clone(), reads.clone(), saved_reads.clone(), requests.clone());
    let router = Router::new()
        .route("/{pool}/v1/models", get(move |Path(pool): Path<String>, headers: HeaderMap| {
            let auth = headers["authorization"].to_str().unwrap();
            let primary_listing = !headers.contains_key("anthropic-version")
                && !headers["user-agent"].to_str().unwrap().ends_with("grok-shell-compatible");
            let id = match (pool.as_str(), auth) {
                ("active", "Bearer active-proxy-fixture") => {
                    if primary_listing { reads_count.fetch_add(1, Ordering::SeqCst); }
                    if catalog.load(Ordering::SeqCst) { "devin/new" } else { "devin/old" }
                }
                ("saved", "Bearer saved-proxy-fixture") => {
                    if primary_listing { saved_count.fetch_add(1, Ordering::SeqCst); }
                    "devin/cognition"
                }
                ("billing", "Bearer scoped-fixture") => "devin/cognition",
                ("billing", "Bearer default-fixture") => "devin/default",
                _ => panic!("unexpected catalog credential"),
            };
            async move { Json(json!({"data":[{"id":id,"owned_by":"cognition"}]})) }
        }))
        .route("/{pool}/v1/chat/completions", post(move |Path(pool): Path<String>, headers: HeaderMap, Json(body): Json<Value>| {
            inference.lock().unwrap().push((pool, headers["authorization"].to_str().unwrap().to_owned(), body));
            async {
                ([(header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Cognition reply\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
            }
        }));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut provider = GatewayConfig::new(root.path(), Config {
        base_url: format!("{proxy}/active/v1"), model: "devin/old".into(),
        api_key: "active-proxy-fixture".into(), kind: ProviderKind::CliProxyApi, ..Default::default()
    });
    provider.stock_adapters.push(STOCK_ADAPTER);
    std::fs::write(root.path().join("config.yaml"), format!(r#"
cliproxyapi:
  instances:
    cognition:
      display_name: Cognition
      base_url: {proxy}/saved/v1
      key_env: TEST_TELEGRAM_CPA_CLIENT
      route_via: {proxy}/billing/v1
      route_key_env: TEST_TELEGRAM_CPA_BILLING
      groups:
        devin:
          route_key_env: TEST_TELEGRAM_CPA_DEVIN
"#)).unwrap();
    let secrets = "TEST_TELEGRAM_CPA_CLIENT=saved-proxy-fixture\nTEST_TELEGRAM_CPA_BILLING=default-fixture\nTEST_TELEGRAM_CPA_DEVIN=scoped-fixture\n";
    let dotenv = root.path().join(".env");
    std::fs::write(&dotenv, secrets).unwrap();
    let gateway = Gateway::start(provider).await.unwrap();
    let mut settings = fixture.settings(true);
    settings["access"]["operators"] = json!(["42"]);
    fixture.create(&gateway, settings).await;

    async fn menu(gateway: &RunningGateway, fixture: &Fixture, count: usize) -> Value {
        status(gateway, |value| value["deliveries"].as_array().unwrap().iter().filter(|row| {
            row["part"] == 0 && row["state"] == "sent"
                && row["id"].as_str().is_some_and(|id| id.starts_with("model-menu-"))
        }).count() >= count).await;
        fixture.requests("sendMessage")[count - 1].clone()
    }

    fn token_for(menu: &Value, label: &str) -> String {
        menu["reply_markup"]["inline_keyboard"].as_array().unwrap().iter().map(|row| &row[0])
            .find(|button| button["text"] == label).unwrap_or_else(|| panic!("missing {label} in {menu}"))
            ["callback_data"].as_str().unwrap().to_owned()
    }

    async fn tap(fixture: &Fixture, gateway: &RunningGateway, card: &Value, label: &str, update: i64, current_menu: i64) {
        let data = token_for(card, label);
        let callback = json!({"update_id":update,"callback_query":{
            "id":format!("tap-{update}"),"data":data,"from":{"id":42,"is_bot":false},
            "message":{"message_id":1000+current_menu,"from":{"id":BOT,"is_bot":true},"chat":{"id":42,"type":"private"}},
        }});
        assert_eq!(fixture.receive(gateway, &callback, true).await, StatusCode::NO_CONTENT);
    }

    assert_eq!(fixture.receive(&gateway, &message(80, 42, "/model"), true).await, StatusCode::NO_CONTENT);
    let roots = menu(&gateway, &fixture, 1).await;
    tap(&fixture, &gateway, &roots, "CLIProxyAPI", 81, 1).await;
    let groups = menu(&gateway, &fixture, 2).await;
    tap(&fixture, &gateway, &groups, "Devin", 82, 2).await;
    let catalog = menu(&gateway, &fixture, 3).await;
    token_for(&catalog, "devin/old");
    assert_eq!(reads.load(Ordering::SeqCst), 1);

    assert_eq!(fixture.receive(&gateway, &message(83, 42, "/model show cpa-cognition"), true).await, StatusCode::NO_CONTENT);
    let _ = menu(&gateway, &fixture, 4).await;
    assert_eq!(saved_reads.load(Ordering::SeqCst), 1);

    changed.store(true, Ordering::SeqCst);
    assert_eq!(fixture.receive(&gateway, &message(84, 42, "/model --refresh"), true).await, StatusCode::NO_CONTENT);
    let roots = menu(&gateway, &fixture, 5).await;
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    tap(&fixture, &gateway, &roots, "CLIProxyAPI", 85, 5).await;
    let groups = menu(&gateway, &fixture, 6).await;
    tap(&fixture, &gateway, &groups, "Devin", 86, 6).await;
    let catalog = menu(&gateway, &fixture, 7).await;
    token_for(&catalog, "devin/new");
    assert!(!catalog.to_string().contains("devin/old"));
    assert!(requests.lock().unwrap().is_empty());

    tap(&fixture, &gateway, &roots, "Cognition", 87, 5).await;
    let groups = menu(&gateway, &fixture, 8).await;
    assert_eq!(saved_reads.load(Ordering::SeqCst), 2);
    tap(&fixture, &gateway, &groups, "Devin", 88, 8).await;
    let catalog = menu(&gateway, &fixture, 9).await;
    tap(&fixture, &gateway, &catalog, "devin/cognition", 89, 9).await;
    assert_eq!(menu(&gateway, &fixture, 10).await["text"], "Model set to devin/cognition");

    assert_eq!(fixture.receive(&gateway, &message(90, 42, "Use the subscription"), true).await, StatusCode::NO_CONTENT);
    wait_for_sent_replies(&gateway, 1).await;
    {
        let calls = requests.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "billing");
        assert_eq!(calls[0].1, "Bearer scoped-fixture");
        assert_eq!(calls[0].2["model"], "devin/cognition");
    }

    let select = message(91, 42, "/model devin/cognition --provider cpa-cognition-devin --global");
    assert_eq!(fixture.receive(&gateway, &select, true).await, StatusCode::NO_CONTENT);
    until(|| fixture.requests("sendMessage").iter().any(|message| {
        message["text"] == "Model set to devin/cognition for this profile"
    })).await;
    let session = mercury_gateway_core::messaging::test_support::dispatch(
        &gateway, "session.create", &json!({"provider":"current"}), true,
    ).await.unwrap();
    assert_eq!(session["info"]["provider"], "cpa-cognition-devin");
    assert_eq!(session["info"]["model"], "devin/cognition");

    std::fs::write(dotenv, secrets.replace("saved-proxy-fixture", "rotated-proxy-fixture")).unwrap();
    assert_eq!(fixture.receive(&gateway, &message(92, 42, "Check the saved route"), true).await, StatusCode::NO_CONTENT);
    wait_for_sent_replies(&gateway, 2).await;
    assert!(fixture.requests("sendMessage").last().unwrap()["text"].as_str().unwrap().contains("selected model endpoint changed"));
    assert_eq!(requests.lock().unwrap().len(), 1);
    gateway.shutdown().await.unwrap();
    server.abort();
}
