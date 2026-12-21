use super::*;
use axum::{Json, Router, routing::post};
use mercury_engine::credentials::EndpointStore;
use serde_json::Value;
use std::sync::{Arc, Mutex};

struct Fixture {
    home: tempfile::TempDir,
    route: String,
    calls: Arc<Mutex<Vec<Value>>>,
    cancel: CancellationToken,
}

impl Fixture {
    async fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let cancel = CancellationToken::new();
        let seen = calls.clone();
        let token = cancel.clone();
        let router = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let token = token.clone();
                let seen = seen.clone();
                async move {
                    let model = body["model"].as_str().unwrap().to_owned();
                    seen.lock().unwrap().push(body);
                    if model == "slow" {
                        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                    }
                    if model == "cancel" {
                        token.cancel();
                        std::future::pending::<()>().await;
                    }
                    let response = match model.as_str() {
                        "invalid" => json!({"detail":"private diagnostics"}),
                        "large" => json!({"answer":"x".repeat(16385)}),
                        _ => json!({"answer":format!("from {model}")}),
                    };
                    Json(json!({"choices":[{"message":{"content":response.to_string()}}]}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let saved = EndpointStore::open(&home.path().join("providers"))
            .unwrap()
            .save(
                None,
                "fixture",
                &Config {
                    base_url,
                    model: "default".into(),
                    api_key: "fixture".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        Self {
            home,
            calls,
            route: format!("endpoint:{}", saved.id),
            cancel,
        }
    }

    fn presets(&self, advisors: &[&str], aggregator: &str) -> Presets {
        let slot = |model: &str| json!({"provider":self.route,"model":model});
        serde_json::from_value(json!({"default_preset":"research","presets":{"research":{
            "reference_models":advisors.iter().map(|model|slot(model)).collect::<Vec<_>>(),
            "aggregator":slot(aggregator)
        }}}))
        .unwrap()
    }
}

#[tokio::test]
async fn aggregates_successful_answers_in_preset_order_without_exposing_errors_or_tools() {
    let f = Fixture::new().await;
    let preset = f.presets(&["slow", "invalid", "fast"], "summary");
    let result = preset
        .run(f.home.path(), Some("research"), "compare", &f.cancel)
        .await
        .unwrap();
    assert_eq!(
        result.advisors,
        [Outcome::Completed, Outcome::Failed, Outcome::Completed]
    );
    assert_eq!(result.aggregator, Outcome::Completed);
    assert_eq!(result.answer.as_deref(), Some("from summary"));
    let calls = f.calls.lock().unwrap();
    assert_eq!(calls.len(), 4);
    assert!(calls.iter().all(|call| call.get("tools").is_none()));
    let last = calls.last().unwrap();
    let input: Value =
        serde_json::from_str(last["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(
        input,
        json!({"question":"compare","advisors":[{"slot":0,"answer":"from slow"},{"slot":2,"answer":"from fast"}]})
    );
}

#[tokio::test]
async fn no_aggregate_request_after_all_failures_or_cancellation() {
    let f = Fixture::new().await;
    let result = f
        .presets(&["invalid", "large"], "summary")
        .run(f.home.path(), None, "test", &f.cancel)
        .await
        .unwrap();
    assert_eq!(result.advisors, [Outcome::Failed; 2]);
    assert_eq!(result.aggregator, Outcome::Skipped);
    let preset = f.presets(&["cancel"], "summary");
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        preset.run(f.home.path(), None, "test", &f.cancel),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.advisors, [Outcome::Cancelled]);
    assert_eq!(result.aggregator, Outcome::Skipped);
    assert!(
        preset
            .run(f.home.path(), None, "test", &f.cancel)
            .await
            .is_err()
    );
    assert_eq!(f.calls.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn wrong_profile_bad_preset_and_invalid_aggregator_send_nothing() {
    let f = Fixture::new().await;
    let other = tempfile::tempdir().unwrap();
    let mut preset = f.presets(&["one"], "summary");
    assert!(
        preset
            .run(other.path(), None, "test", &f.cancel)
            .await
            .is_err()
    );
    assert!(
        preset
            .run(f.home.path(), Some("missing"), "test", &f.cancel)
            .await
            .is_err()
    );
    preset
        .presets
        .get_mut("research")
        .unwrap()
        .aggregator
        .provider = "chat".into();
    assert!(
        preset
            .run(f.home.path(), None, "test", &f.cancel)
            .await
            .is_err()
    );
    for members in [vec![], vec!["one", "one"], vec!["one"; 9]] {
        assert!(
            f.presets(&members, "summary")
                .run(f.home.path(), None, "test", &f.cancel)
                .await
                .is_err()
        );
    }
    let store = EndpointStore::open(&f.home.path().join("providers")).unwrap();
    let config = store
        .config(f.route.strip_prefix("endpoint:").unwrap())
        .unwrap();
    store
        .save(Some("cpa-secondary"), "secondary", &config)
        .unwrap();
    let mut duplicate = f.presets(&["one", "one"], "summary");
    let slots = &mut duplicate
        .presets
        .get_mut("research")
        .unwrap()
        .reference_models;
    slots[0].provider = "endpoint:cpa-secondary".into();
    slots[1].provider = "cpa-secondary".into();
    assert!(
        duplicate
            .run(f.home.path(), None, "test", &f.cancel)
            .await
            .is_err()
    );
    let keyless = store
        .save(
            None,
            "keyless",
            &Config {
                api_key: String::new(),
                ..config
            },
        )
        .unwrap();
    let mut unavailable = f.presets(&["one"], "summary");
    unavailable
        .presets
        .get_mut("research")
        .unwrap()
        .aggregator
        .provider = format!("endpoint:{}", keyless.id);
    assert!(
        unavailable
            .run(f.home.path(), None, "test", &f.cancel)
            .await
            .is_err()
    );
    for alias in ["opencode/foo", "opencode-go/foo"] {
        assert!(
            f.presets(&["foo", alias], "summary")
                .run(f.home.path(), None, "test", &f.cancel)
                .await
                .is_err()
        );
    }
    assert!(f.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancellation_during_aggregation_preserves_the_advisor_outcome() {
    let f = Fixture::new().await;
    let preset = f.presets(&["one"], "cancel");
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        preset.run(f.home.path(), None, "test", &f.cancel),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.advisors, [Outcome::Completed]);
    assert_eq!(result.aggregator, Outcome::Cancelled);
    assert!(result.answer.is_none());
    assert_eq!(f.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn failed_aggregator_keeps_member_outcomes_and_returns_no_answer() {
    let f = Fixture::new().await;
    let result = f
        .presets(&["one"], "invalid")
        .run(f.home.path(), None, "test", &f.cancel)
        .await
        .unwrap();
    assert_eq!(result.advisors, [Outcome::Completed]);
    assert_eq!(result.aggregator, Outcome::Failed);
    assert!(result.answer.is_none());
}
