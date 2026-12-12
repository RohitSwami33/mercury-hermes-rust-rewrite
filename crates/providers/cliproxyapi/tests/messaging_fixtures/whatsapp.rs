use super::*;
use axum::{
    extract::{Path as UrlPath, State},
    http::HeaderMap,
};
use mercury_gateway_core::messaging::{EnrollmentCredential, runtime::now};
use ring::hmac;
use std::sync::Mutex;

const APP: &str = "90001";
const ACCOUNT: &str = "91001";
const PHONE: &str = "92001";
const ACTOR: &str = "15550001111";
const NON_OPERATOR: &str = "15550002222";
const APP_SECRET: &str = "fixture-whatsapp-app-secret-test-only";
const ACCESS_TOKEN: &str = "fixture-whatsapp-access-token-test-only";
const VERIFY_TOKEN: &str = "fixture-whatsapp-verify-token-test-only";

fn bearer(headers: &HeaderMap) {
    assert_eq!(headers[AUTHORIZATION], format!("Bearer {ACCESS_TOKEN}"));
}

async fn identity(headers: HeaderMap) -> Json<Value> {
    assert_eq!(headers[AUTHORIZATION], format!("Bearer {APP}|{APP_SECRET}"));
    Json(json!({"data":{"app_id":APP,"is_valid":true,
        "scopes":["whatsapp_business_management","whatsapp_business_messaging"]}}))
}

async fn phones(UrlPath(account): UrlPath<String>, headers: HeaderMap) -> Json<Value> {
    assert_eq!(account, ACCOUNT);
    bearer(&headers);
    Json(json!({"data":[{"id":PHONE}]}))
}

async fn subscriptions(UrlPath(account): UrlPath<String>, headers: HeaderMap) -> Json<Value> {
    assert_eq!(account, ACCOUNT);
    bearer(&headers);
    Json(json!({"data":[{"whatsapp_business_api_data":{"id":APP}}]}))
}

async fn send(
    State(replies): State<Arc<Mutex<Vec<Value>>>>,
    UrlPath(phone): UrlPath<String>,
    headers: HeaderMap,
    Json(message): Json<Value>,
) -> Json<Value> {
    assert_eq!(phone, PHONE);
    bearer(&headers);
    if message["status"] == "read" {
        return Json(json!({"success":true}));
    }
    let recipient = message["to"].as_str().unwrap().to_owned();
    let mut replies = replies.lock().unwrap();
    replies.push(message);
    Json(
        json!({"messaging_product":"whatsapp","contacts":[{"input":recipient}],
        "messages":[{"id":format!("wamid.reply-{}", replies.len())}]}),
    )
}

async fn deliver(url: &str, actor: &str, id: &str, command: &str) {
    let payload = json!({"object":"whatsapp_business_account","entry":[{"id":ACCOUNT,"changes":[{
        "field":"messages","value":{"messaging_product":"whatsapp","metadata":{"phone_number_id":PHONE},
        "messages":[{"type":"text","id":format!("wamid.{id}"),"timestamp":(now()/1000).to_string(),
            "from":actor,"text":{"body":command}}],"statuses":[]}}]}]}).to_string();
    let mac = hmac::sign(
        &hmac::Key::new(hmac::HMAC_SHA256, APP_SECRET.as_bytes()),
        payload.as_bytes(),
    );
    let digest: String = mac
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let response = reqwest::Client::new()
        .post(url)
        .header("x-hub-signature-256", format!("sha256={digest}"))
        .body(payload)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn health_and_quota_follow_the_authorized_whatsapp_conversation() {
    let root = tempfile::tempdir().unwrap();
    let proxy = Proxy::install(root.path()).await;
    let model = Model::new()
        .await
        .with_stock_adapter(mercury_whatsapp_plugin::CLOUD_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let replies = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/v27.0/debug_token", get(identity))
        .route("/v27.0/{account}/phone_numbers", get(phones))
        .route("/v27.0/{account}/subscribed_apps", get(subscriptions))
        .route("/v27.0/{phone}/messages", post(send))
        .with_state(replies.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let settings = json!({"app_id":APP,"waba_id":ACCOUNT,"phone_id":PHONE,"receiver_owner":true,
        "graph_origin":format!("http://{address}/"),"access":{"users":[ACTOR,NON_OPERATOR],"operators":[ACTOR]}});
    dispatch(
        &gateway,
        "messaging.profile.whatsapp_cloud.create",
        &json!({"name":"cloud-one","settings":settings}),
        true,
    )
    .await
    .unwrap();
    let lease = gateway
        .begin_adapter_enrollment("cloud-one", Duration::from_secs(15))
        .await
        .unwrap();
    gateway
        .complete_adapter_enrollment(
            "cloud-one",
            &lease.id,
            EnrollmentCredential::new(
                json!({
                    "access_token":ACCESS_TOKEN,"app_secret":APP_SECRET,"verify_token":VERIFY_TOKEN,
                })
                .to_string(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let state = slack::state(&gateway, |state| {
        state["verification"]["cloud-one"]["registration"] == "ready"
            && state["verification"]["cloud-one"]["webhook_path"].is_string()
    })
    .await;
    let url = format!(
        "{}{}",
        gateway.http_url(),
        state["verification"]["cloud-one"]["webhook_path"]
            .as_str()
            .unwrap()
    );

    deliver(&url, NON_OPERATOR, "denied", "/cpa quota fixture-cpa devin").await;
    assert_eq!(proxy.counts(), (0, 0));
    deliver(&url, ACTOR, "health", "/cpa fixture-cpa devin").await;
    wait(|| replies.lock().unwrap().len() == 1).await;
    {
        let messages = replies.lock().unwrap();
        assert_eq!(messages[0]["to"], ACTOR);
        assert_eq!(messages[0]["context"]["message_id"], "wamid.health");
        health(messages[0]["text"]["body"].as_str().unwrap());
    }
    assert_eq!(proxy.counts(), (1, 0));

    for _ in 0..2 {
        deliver(&url, ACTOR, "quota", "/cpa quota fixture-cpa devin").await;
    }
    wait(|| replies.lock().unwrap().len() == 2).await;
    {
        let messages = replies.lock().unwrap();
        assert_eq!(messages[1]["to"], ACTOR);
        assert_eq!(messages[1]["context"]["message_id"], "wamid.quota");
        quota(messages[1]["text"]["body"].as_str().unwrap());
    }
    assert_eq!(proxy.counts(), (1, 1));
    assert!(model.requests().is_empty());
    gateway.shutdown().await.unwrap();
    task.abort();
}

#[tokio::test]
async fn linked_whatsapp_quotes_the_authorized_health_and_quota_request() {
    let root = tempfile::tempdir().unwrap();
    let proxy = Proxy::install(root.path()).await;
    let bridge = tempfile::tempdir().unwrap();
    let pending = bridge.path().join("pending");
    std::fs::create_dir(&pending).unwrap();
    let script = bridge.path().join("fixture.mjs");
    std::fs::write(
        &script,
        include_str!("../../../../plugins/whatsapp/tests/bridge_fixture.mjs"),
    )
    .unwrap();
    let write = |sequence, kind, data| {
        let temporary = pending.join(format!("{sequence:06}.tmp"));
        std::fs::write(&temporary, json!({"type":kind,"data":data}).to_string()).unwrap();
        std::fs::rename(temporary, pending.join(format!("{sequence:06}.json"))).unwrap();
    };
    let trace = |kind| -> Vec<Value> {
        std::fs::read_to_string(bridge.path().join("trace.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|frame| frame["type"] == kind)
            .map(|frame| frame["data"].clone())
            .collect()
    };

    let actor = format!("{ACTOR}@s.whatsapp.net");
    let non_operator = format!("{NON_OPERATOR}@s.whatsapp.net");
    let model = Model::new()
        .await
        .with_stock_adapter(mercury_whatsapp_plugin::LINKED_ADAPTER);
    let adapter = mercury_whatsapp_plugin::fixture_linked_adapter(
        root.path(),
        "linked",
        json!({"account":"15550000000@s.whatsapp.net","mode":"bot",
            "access":{"users":[actor,non_operator],"operators":[actor],"direct_tools":true}}),
        script,
    )
    .unwrap();
    let gateway = model.gateway(root.path(), vec![adapter]).await;
    let lease = gateway
        .begin_adapter_enrollment("linked", Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&lease.prompt).unwrap(),
        json!({"kind":"qr","payload":"test-fixture-qr"})
    );
    write(1, "pair", json!({}));
    gateway
        .complete_adapter_enrollment(
            "linked",
            &lease.id,
            EnrollmentCredential::new(lease.id.clone()).unwrap(),
        )
        .await
        .unwrap();
    slack::state(&gateway, |state| {
        state["verification"]["linked"]["bridge"] == "ready"
    })
    .await;

    let inbound = |id: &str, chat: &str, command: &str| {
        json!({"id":id,"chat":chat,"actor":chat,
        "text":command,"origin":"peer","live":true,"member":true})
    };
    write(
        2,
        "handoff",
        json!({"id":"denied","items":[
            inbound("denied-cpa", &non_operator, "/cpa quota fixture-cpa devin"),
        ]}),
    );
    wait(|| trace("commit").len() == 1).await;
    assert!(trace("send").is_empty());
    assert_eq!(proxy.counts(), (0, 0));

    write(
        3,
        "handoff",
        json!({"id":"health","items":[
            inbound("observed-cpa", &actor, "/cpa fixture-cpa devin"),
        ]}),
    );
    wait(|| trace("send").len() == 1).await;
    let observed = &trace("send")[0];
    assert_eq!(observed["chat"], actor);
    assert_eq!(observed["content"]["quote"]["id"], "observed-cpa");
    health(observed["content"]["text"].as_str().unwrap());
    assert_eq!(proxy.counts(), (1, 0));

    write(
        4,
        "handoff",
        json!({"id":"quota","items":[
            inbound("live-cpa", &actor, "/cpa quota fixture-cpa devin"),
        ]}),
    );
    wait(|| trace("send").len() == 2).await;
    let live = &trace("send")[1];
    assert_eq!(live["chat"], actor);
    assert_eq!(live["content"]["quote"]["id"], "live-cpa");
    quota(live["content"]["text"].as_str().unwrap());
    assert_eq!(proxy.counts(), (1, 1));
    assert!(model.requests().is_empty());
    gateway.shutdown().await.unwrap();
}
