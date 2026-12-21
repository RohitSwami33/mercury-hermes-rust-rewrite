use axum::{
    Json, Router,
    extract::{Multipart, Path, State},
    http::StatusCode,
    routing::{get, post},
};
use mercury_gateway_core::{
    RunningGateway,
    messaging::{
        EnrollmentCredential,
        test_support::{Model, dispatch},
        voice_codec,
    },
};
use mercury_telegram_plugin::STOCK_ADAPTER;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, task::JoinHandle, time::timeout};

pub(super) const BOT: i64 = 76012;
pub(super) const NAME: &str = "telegram-fixture";
const SECRET_HEADER: &str = "x-telegram-bot-api-secret-token";

#[derive(Default)]
pub(super) struct BotApi {
    calls: Vec<(String, Value)>,
    batches: VecDeque<Vec<Value>>,
    pub(super) webhook: String,
    secret: String,
    next_message: i64,
    pub(super) poll_conflict: bool,
    pub(super) lose_send: Option<i64>,
    pub(super) reject_rich: Option<(usize, &'static str)>,
    pub(super) files: BTreeMap<String, Vec<u8>>,
    sent: BTreeMap<i64, Value>,
}

pub(super) struct Fixture {
    pub(super) api: Arc<Mutex<BotApi>>,
    url: String,
    server: JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    pub(super) async fn start() -> Self {
        let api = Arc::new(Mutex::new(BotApi {
            next_message: 1_000,
            ..BotApi::default()
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let router = Router::new()
            .route("/{bot}/{method}", post(bot_api))
            .route("/{bot}/sendVoice", post(voice_upload))
            .route("/file/{bot}/documents/{file}", get(file_bytes))
            .with_state(api.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { api, url, server }
    }

    pub(super) fn settings(&self, webhook: bool) -> Value {
        let intake = if webhook {
            json!({"mode":"webhook","public_origin":"https://testing.invalid"})
        } else {
            json!({"mode":"polling"})
        };
        json!({
            "bot_id": BOT, "api_origin": self.url, "intake": intake,
            "access": {
                "users":["42","73"],"direct_tools":true,
                "rooms":{"-100123":{"mention_required":true,"tools":true}},
            },
        })
    }

    pub(super) async fn create(&self, gateway: &RunningGateway, settings: Value) {
        let request = json!({"name":NAME,"settings":settings});
        assert_eq!(
            dispatch(
                gateway,
                "messaging.profile.telegram.create",
                &request,
                false
            )
            .await,
            Err(4403)
        );
        dispatch(gateway, "messaging.profile.telegram.create", &request, true)
            .await
            .unwrap();
        self.enroll(gateway, 'a').await;
        status(gateway, |value| {
            value["connections"][0]["health"] == "ready"
        })
        .await;
    }

    pub(super) async fn enroll(&self, gateway: &RunningGateway, suffix: char) {
        let credential = format!("{BOT}:{}", suffix.to_string().repeat(40));
        let lease = gateway
            .begin_adapter_enrollment(NAME, Duration::from_secs(30))
            .await
            .unwrap();
        gateway
            .complete_adapter_enrollment(
                NAME,
                &lease.id,
                EnrollmentCredential::new(credential).unwrap(),
            )
            .await
            .unwrap();
    }

    pub(super) fn queue(&self, updates: Vec<Value>) {
        self.api.lock().unwrap().batches.push_back(updates);
    }

    pub(super) fn requests(&self, method: &str) -> Vec<Value> {
        self.api
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter_map(|(name, body)| (name == method).then(|| body.clone()))
            .collect()
    }

    pub(super) async fn receive(&self, gateway: &RunningGateway, update: &Value, secret: bool) -> StatusCode {
        let (url, token) = {
            let api = self.api.lock().unwrap();
            (
                reqwest::Url::parse(&api.webhook).unwrap(),
                api.secret.clone(),
            )
        };
        reqwest::Client::new()
            .post(format!("{}{}", gateway.http_url(), url.path()))
            .header(
                SECRET_HEADER,
                if secret { token.as_str() } else { "invalid" },
            )
            .json(update)
            .send()
            .await
            .unwrap()
            .status()
    }
}

fn answer(value: Value) -> (StatusCode, Json<Value>) {
    (StatusCode::OK, Json(json!({"ok":true,"result":value})))
}

async fn bot_api(
    State(api): State<Arc<Mutex<BotApi>>>,
    Path((_bot, method)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let mut api = api.lock().unwrap();
    api.calls.push((method.clone(), body.clone()));
    match method.as_str() {
        "getMe" => answer(json!({
            "id":BOT,"is_bot":true,"username":"fixture_bot","first_name":"Fixture",
            "can_join_groups":true,"can_read_all_group_messages":true,
            "has_topics_enabled":true,"allows_users_to_create_topics":true,
        })),
        "getWebhookInfo" => answer(json!({"url":api.webhook,"pending_update_count":0})),
        "setWebhook" => {
            assert_eq!(body["drop_pending_updates"], false);
            api.webhook = body["url"].as_str().unwrap().into();
            api.secret = body["secret_token"].as_str().unwrap().into();
            answer(json!(true))
        }
        "deleteWebhook" => {
            assert_eq!(body["drop_pending_updates"], false);
            api.webhook.clear();
            api.secret.clear();
            answer(json!(true))
        }
        "getUpdates" if std::mem::take(&mut api.poll_conflict) => (
            StatusCode::CONFLICT,
            Json(json!({"ok":false,"error_code":409,"description":"another poller"})),
        ),
        "getUpdates" => answer(json!(api.batches.pop_front().unwrap_or_default())),
        "sendMessage" | "sendRichMessage" | "editMessageText" | "editMessageReplyMarkup" => {
            if method == "sendRichMessage" && let Some((part, reason)) = api.reject_rich
                && api.calls.iter().filter(|(name, _)| name == &method).count() == part + 1
            {
                return (StatusCode::BAD_REQUEST, Json(json!({"ok":false,"error_code":400,"description":reason})));
            }
            let chat = body["chat_id"].as_i64().unwrap();
            if method == "sendMessage" && api.lose_send.take_if(|id| *id == chat).is_some() {
                return (StatusCode::BAD_GATEWAY, Json(json!({})));
            }
            api.next_message += 1;
            let id = body["message_id"].as_i64().unwrap_or(api.next_message);
            let mut message = api.sent.get(&id).cloned().unwrap_or_else(|| {
                json!({
                    "message_id":id,
                    "chat":{"id":chat,"type":if chat < 0 {"supergroup"} else {"private"}},
                })
            });
            if let Some(thread) = body.get("message_thread_id") {
                message["message_thread_id"] = thread.clone();
            }
            if let Some(topic) = body.get("direct_messages_topic_id") {
                message["direct_messages_topic"] = json!({"topic_id":topic});
            }
            api.sent.insert(id, message.clone());
            answer(message)
        }
        "getFile" => {
            let id = body["file_id"].as_str().unwrap();
            let bytes = &api.files[id];
            answer(
                json!({"file_id":id,"file_size":bytes.len(),"file_path":format!("documents/{id}")}),
            )
        }
        "getChat" => answer(json!({"id":body["chat_id"],"type":"private"})),
        "setMyCommands" | "answerCallbackQuery" | "sendMessageDraft" | "sendChatAction" => {
            answer(json!(true))
        }
        _ => (StatusCode::NOT_IMPLEMENTED, Json(json!({}))),
    }
}

async fn file_bytes(
    State(api): State<Arc<Mutex<BotApi>>>,
    Path((_bot, file)): Path<(String, String)>,
) -> Vec<u8> {
    api.lock().unwrap().files[&file].clone()
}

async fn voice_upload(
    State(api): State<Arc<Mutex<BotApi>>>,
    mut form: Multipart,
) -> (StatusCode, Json<Value>) {
    let mut chat = None;
    let mut voice = false;
    while let Some(field) = form.next_field().await.unwrap() {
        match field.name() {
            Some("chat_id") => chat = Some(field.text().await.unwrap().parse::<i64>().unwrap()),
            Some("voice") => {
                assert_eq!(field.content_type(), Some("audio/ogg"));
                let body = field.bytes().await.unwrap();
                assert!(body.starts_with(b"OggS"));
                assert!(voice_codec::decode_voice_note(&body).is_ok());
                voice = true;
            }
            _ => {}
        }
    }
    assert!(voice);
    let chat = chat.unwrap();
    let mut api = api.lock().unwrap();
    api.calls
        .push(("sendVoice".into(), json!({"chat_id":chat})));
    api.next_message += 1;
    answer(json!({"message_id":api.next_message,"chat":{"id":chat,"type":"private"}}))
}

pub(super) fn message(update: i64, user: i64, text: &str) -> Value {
    json!({
        "update_id": update,
        "message": {
            "message_id":update + 200,"from":{"id":user,"is_bot":false},
            "chat":{"id":user,"type":"private"},"text":text,
        },
    })
}

pub(super) fn forum_message(update: i64, thread: i64, text: &str) -> Value {
    let mut message = message(update, 42, text);
    message["message"]["chat"] = json!({"id":-100123,"type":"supergroup","is_forum":true});
    message["message"]["message_thread_id"] = json!(thread);
    message
}

pub(super) async fn until(mut ready: impl FnMut() -> bool) {
    timeout(Duration::from_secs(12), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("fixture condition");
}

pub(super) async fn status(gateway: &RunningGateway, test: impl Fn(&Value) -> bool) -> Value {
    let outcome = timeout(Duration::from_secs(12), async {
        loop {
            let status = gateway.messaging_status().await.unwrap();
            if test(&status) {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await;
    match outcome {
        Ok(value) => value,
        Err(_) => panic!(
            "gateway status condition: {}",
            gateway.messaging_status().await.unwrap()
        ),
    }
}

// The Bot API fixture records requests before the gateway saves their receipts.
pub(super) async fn wait_for_sent_replies(gateway: &RunningGateway, count: usize) {
    status(gateway, |value| {
        value["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| {
                row["part"] == 0
                    && row["state"] == "sent"
                    && row["id"]
                        .as_str()
                        .is_some_and(|id| id.starts_with("reply-"))
            })
            .count()
            >= count
    })
    .await;
}

pub(super) async fn opening() -> (tempfile::TempDir, Model, Fixture, RunningGateway) {
    let root = tempfile::tempdir().unwrap();
    let model = Model::new().await.with_stock_adapter(STOCK_ADAPTER);
    let fixture = Fixture::start().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    (root, model, fixture, gateway)
}
