use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    routing::{get, post},
};
use mercury_engine::{
    Config, ProviderKind, cliproxyapi::CliproxyApiOptions, credentials::EndpointStore,
};
use mercury_gateway_core::{
    RunningGateway,
    messaging::test_support::{Model, dispatch},
};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{net::TcpListener, task::JoinHandle};

#[path = "messaging_fixtures/discord.rs"]
mod discord;
#[allow(dead_code)]
#[path = "../../../plugins/slack/tests/conformance/fixtures/mod.rs"]
mod slack;
#[allow(dead_code)]
#[path = "../../../plugins/telegram/tests/fixtures/mod.rs"]
mod telegram;
#[path = "messaging_fixtures/whatsapp.rs"]
mod whatsapp;

struct Proxy {
    listings: Arc<AtomicUsize>,
    probes: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Proxy {
    async fn install(profile: &Path) -> Self {
        mercury_cliproxyapi_plugin::register();
        let listings = Arc::new(AtomicUsize::new(0));
        let probes = Arc::new(AtomicUsize::new(0));
        let list_count = listings.clone();
        let probe_count = probes.clone();
        // One credential per installed proxy: the status cache keys listings
        // by (endpoint, credential), and an ephemeral port reused by a later
        // test in this process would otherwise serve the earlier test's
        // cached listing without touching this proxy's counters.
        static PROXY_KEYS: AtomicUsize = AtomicUsize::new(0);
        let key = format!("fixture-management-key-{}-{}", std::process::id(), PROXY_KEYS.fetch_add(1, Ordering::SeqCst));
        let list_key = key.clone();
        let probe_key = key.clone();
        let app = Router::new()
            .route("/v8/management/credentials", get(move |headers: HeaderMap| {
                assert_eq!(headers[AUTHORIZATION], format!("Bearer {list_key}"));
                list_count.fetch_add(1, Ordering::SeqCst);
                async {
                    Json(json!({"files":[{
                        "provider":"devin","status":"active","auth_index":"private-fixture-index",
                        "name":"hidden@example.test","quota":{"signals":{"daily_quota_remaining_percent":"80%"}},
                    }]}))
                }
            }))
            .route("/v8/management/requests/api-call", post(move |headers: HeaderMap, Json(body): Json<Value>| {
                assert_eq!(headers[AUTHORIZATION], format!("Bearer {probe_key}"));
                assert_eq!(body["auth_index"], "private-fixture-index");
                probe_count.fetch_add(1, Ordering::SeqCst);
                async {
                    Json(json!({"status_code":200,"body":json!({"userStatus":{"planStatus":{
                        "planInfo":{"planName":"Teams Pro"},
                        "dailyQuotaRemainingPercent":55,"weeklyQuotaRemainingPercent":12,
                    }}}).to_string()}))
                }
            }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut options = CliproxyApiOptions::default();
        options.management_api_key = key;
        EndpointStore::open(&profile.join("providers"))
            .unwrap()
            .save(
                None,
                "Fixture CPA",
                &Config {
                    base_url: format!("http://{address}/v1"),
                    model: "devin/test".into(),
                    api_key: "fixture-client-key".into(),
                    kind: ProviderKind::CliProxyApi,
                    commandcode_env_zdr: None,
                    cliproxyapi: Some(Arc::new(options)),
                },
            )
            .unwrap();
        Self {
            listings,
            probes,
            task,
        }
    }

    fn counts(&self) -> (usize, usize) {
        (
            self.listings.load(Ordering::SeqCst),
            self.probes.load(Ordering::SeqCst),
        )
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn health(text: &str) {
    assert!(
        text.contains("20%"),
        "missing observed health meter: {text}"
    );
    assert_private(text);
}

fn quota(text: &str) {
    assert!(
        text.contains("45%") && text.contains("88%"),
        "missing live quota meters: {text}"
    );
    assert_private(text);
}

fn assert_private(text: &str) {
    assert!(!text.contains("fixture-management-key"));
    assert!(!text.contains("private-fixture-index"));
    assert!(!text.contains("hidden@example.test"));
}

async fn wait(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(12), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("channel fixture did not settle");
}

async fn native(gateway: &RunningGateway, session: &str, command: &str) -> Value {
    dispatch(
        gateway,
        "slash.exec",
        &json!({"session_id":session,"command":command}),
        true,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn telegram_health_and_quota_follow_the_authorized_source_reply() {
    let (root, model, fixture, gateway) = telegram::opening().await;
    let proxy = Proxy::install(root.path()).await;
    let mut settings = fixture.settings(true);
    settings["access"]["users"] = json!(["42", "73"]);
    settings["access"]["operators"] = json!(["42"]);
    fixture.create(&gateway, settings).await;

    for (id, user, command) in [
        (81, 73, "/cpa quota fixture-cpa devin"),
        (82, 42, "/cpa fixture-cpa devin"),
    ] {
        assert_eq!(
            fixture
                .receive(&gateway, &telegram::message(id, user, command), true)
                .await,
            StatusCode::NO_CONTENT
        );
    }
    wait(|| fixture.requests("sendMessage").len() == 1).await;
    let observed = &fixture.requests("sendMessage")[0];
    assert_eq!(observed["chat_id"], 42);
    assert_eq!(observed["reply_parameters"]["message_id"], 282);
    health(observed["text"].as_str().unwrap());
    assert_eq!(proxy.counts(), (1, 0));

    let live = telegram::message(83, 42, "/cpa quota fixture-cpa devin");
    for _ in 0..2 {
        assert_eq!(
            fixture.receive(&gateway, &live, true).await,
            StatusCode::NO_CONTENT
        );
    }
    wait(|| fixture.requests("sendMessage").len() == 2).await;
    let reply = &fixture.requests("sendMessage")[1];
    assert_eq!(reply["chat_id"], 42);
    assert_eq!(reply["reply_parameters"]["message_id"], 283);
    quota(reply["text"].as_str().unwrap());
    assert_eq!(proxy.counts(), (1, 1));
    assert!(model.requests().is_empty());

    let held = telegram::message(84, 42, "steer wait");
    assert_eq!(
        fixture.receive(&gateway, &held, true).await,
        StatusCode::NO_CONTENT
    );
    wait(|| !model.requests().is_empty()).await;
    let busy = telegram::message(85, 42, "/cpa quota fixture-cpa devin");
    assert_eq!(
        fixture.receive(&gateway, &busy, true).await,
        StatusCode::NO_CONTENT
    );
    wait(|| {
        fixture.requests("sendMessage").iter().any(|reply| {
            reply["reply_parameters"]["message_id"] == 285
                && reply["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("Retry /cpa after it settles"))
        })
    })
    .await;
    assert_eq!(proxy.counts(), (1, 1));
    assert_eq!(model.requests().len(), 1);
    model.release_waiting_turn();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn slack_text_health_stays_in_thread_and_slash_quota_is_private() {
    let root = tempfile::tempdir().unwrap();
    let proxy = Proxy::install(root.path()).await;
    let model = Model::new()
        .await
        .with_stock_adapter(mercury_slack_plugin::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let fixture = slack::Fixture::start().await;
    let mut settings = fixture.settings(slack::FIRST, true);
    settings["access"]["users"] = json!([slack::ACTOR, "UPEER"]);
    fixture
        .create(&gateway, "slack-one", slack::FIRST, true, settings)
        .await;
    let mut peer = fixture.peer().await;
    slack::state(&gateway, |state| {
        state["verification"]["slack-one"]["socket"] == "ready"
    })
    .await;

    let endpoint = format!("{}actions/cpa-test", fixture.origin);
    let slash = |actor, envelope, trigger| {
        json!({
            "type":"slash_commands","envelope_id":envelope,"accepts_response_payload":true,
            "payload":{"api_app_id":slack::APP,"team_id":slack::FIRST,"channel_id":"DROOM",
                "user_id":actor,"trigger_id":trigger,"command":"/cpa","text":"quota fixture-cpa devin",
                "response_url":endpoint}
        })
    };
    let denied = peer.ack(slash("UPEER", "denied", "cpa-0")).await;
    assert_eq!(
        denied["payload"]["text"],
        "This Mercury command is unavailable here."
    );
    assert_eq!(proxy.counts(), (0, 0));

    let observed = slack::event(
        slack::FIRST,
        "health",
        "EvCpaHealth",
        "CPUBLIC",
        23,
        "<@UBOT1> !cpa fixture-cpa devin",
    );
    peer.ack(observed).await;
    wait(|| !fixture.calls("chat.postMessage").is_empty()).await;
    let posts = fixture.calls("chat.postMessage");
    assert_eq!(posts[0].body["channel"], "CPUBLIC");
    assert_eq!(posts[0].body["thread_ts"], "1730000000.000023");
    health(posts[0].body["text"].as_str().unwrap());
    assert_eq!(proxy.counts(), (1, 0));

    let ack = peer.ack(slash(slack::ACTOR, "quota", "cpa-1")).await;
    assert_eq!(ack["payload"]["response_type"], "ephemeral");
    wait(|| !fixture.calls("response_url").is_empty()).await;
    let outcomes = fixture.calls("response_url");
    assert_eq!(outcomes[0].body["response_type"], "ephemeral");
    assert_eq!(outcomes[0].body["replace_original"], false);
    let text = outcomes[0].body["text"].as_str().unwrap();
    assert!(text.starts_with("```\n"));
    quota(text);
    assert_eq!(fixture.calls("chat.postMessage").len(), 1);
    assert_eq!(proxy.counts(), (1, 1));
    assert!(model.requests().is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn disabled_profile_hides_cpa_and_rejects_stock_manifests_without_requests() {
    let (root, model, fixture, gateway) = telegram::opening().await;
    let proxy = Proxy::install(root.path()).await;
    let mut settings = fixture.settings(true);
    settings["sync_commands"] = json!(true);
    settings["access"]["operators"] = json!(["42"]);
    std::fs::write(
        root.path().join("config.yaml"),
        "cliproxyapi:\n  status_enabled: false\n",
    )
    .unwrap();
    fixture.create(&gateway, settings).await;
    wait(|| !fixture.requests("setMyCommands").is_empty()).await;
    assert!(
        fixture.requests("setMyCommands")[0]["commands"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["command"] != "cpa")
    );

    let catalog = dispatch(&gateway, "commands.catalog", &json!({}), true)
        .await
        .unwrap();
    assert!(catalog["canon"].get("/cpa").is_none());
    let session = dispatch(&gateway, "session.create", &json!({"source":"gui"}), true)
        .await
        .unwrap();
    let id = session["session_id"]
        .as_str()
        .or_else(|| session["stored_session_id"].as_str())
        .unwrap();
    assert!(
        dispatch(
            &gateway,
            "slash.exec",
            &json!({"session_id":id,"command":"/cpa quota fixture-cpa devin"}),
            true
        )
        .await
        .is_err()
    );
    assert_eq!(
        fixture
            .receive(
                &gateway,
                &telegram::message(89, 42, "/cpa quota fixture-cpa devin"),
                true
            )
            .await,
        StatusCode::NO_CONTENT
    );
    telegram::status(&gateway, |state| {
        state["input"]
            .as_array()
            .is_some_and(|inputs| inputs.iter().any(|row| row["state"] == "refused"))
    })
    .await;
    assert!(fixture.requests("sendMessage").is_empty());
    assert_eq!(proxy.counts(), (0, 0));
    assert!(model.requests().is_empty());

    std::fs::write(
        root.path().join("config.yaml"),
        "cliproxyapi:\n  status_enabled: true\n",
    )
    .unwrap();
    let catalog = dispatch(&gateway, "commands.catalog", &json!({}), true)
        .await
        .unwrap();
    assert_eq!(catalog["canon"]["/cpa"], "/cpa");
    let output = native(&gateway, id, "/cpa fixture-cpa devin").await;
    health(output["output"].as_str().unwrap());
    assert_eq!(proxy.counts(), (1, 0));
    gateway.shutdown().await.unwrap();
}
