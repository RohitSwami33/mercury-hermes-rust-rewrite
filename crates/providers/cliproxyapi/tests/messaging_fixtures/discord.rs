use super::*;
use axum::{
    body::to_bytes,
    extract::{
        Request, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::{IntoResponse, Response},
};
use mercury_gateway_core::messaging::{EnrollmentCredential, runtime::now};
use tokio::sync::mpsc;

const BOT_TOKEN: &str = "fixture-discord-token";

#[derive(Clone)]
struct Server {
    gateway: String,
    wire: mpsc::Sender<Wire>,
    writes: mpsc::Sender<(String, Value)>,
}

struct Wire {
    to_bot: mpsc::Sender<Value>,
    from_bot: mpsc::Receiver<Value>,
}

impl Wire {
    async fn dispatch(&self, sequence: u64, kind: &str, data: Value) {
        self.to_bot
            .send(json!({"op":0,"t":kind,"s":sequence,"d":data}))
            .await
            .unwrap();
    }
}

async fn serve_wire(State(state): State<Server>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |mut socket| async move {
        let (to_bot, mut outbound) = mpsc::channel(8);
        let (inbound, from_bot) = mpsc::channel(8);
        state.wire.send(Wire { to_bot, from_bot }).await.unwrap();
        let hello = json!({"op":10,"d":{"heartbeat_interval":5000}});
        socket
            .send(Message::Text(hello.to_string().into()))
            .await
            .unwrap();
        drive_wire(&mut socket, &mut outbound, &inbound).await;
    })
}

async fn drive_wire(
    socket: &mut WebSocket,
    outbound: &mut mpsc::Receiver<Value>,
    inbound: &mpsc::Sender<Value>,
) {
    loop {
        tokio::select! {
            message = outbound.recv() => {
                let Some(message) = message else { return };
                if socket.send(Message::Text(message.to_string().into())).await.is_err() { return; }
            }
            message = socket.recv() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        let value: Value = serde_json::from_str(&text).unwrap();
                        if value["op"] == 1 {
                            if socket.send(Message::Text(r#"{"op":11,"d":null}"#.into())).await.is_err() { return; }
                        } else if inbound.send(value).await.is_err() {
                            return;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                    _ => {}
                }
            }
        }
    }
}

async fn api(State(state): State<Server>, request: Request) -> Response {
    let path = request
        .uri()
        .path()
        .trim_start_matches("/api/v10/")
        .to_owned();
    if path.starts_with("interactions/") || path.starts_with("webhooks/") {
        assert!(request.headers().get(AUTHORIZATION).is_none());
        let body = to_bytes(request.into_body(), 16 * 1024).await.unwrap();
        state
            .writes
            .send((path, serde_json::from_slice(&body).unwrap()))
            .await
            .unwrap();
        return StatusCode::NO_CONTENT.into_response();
    }
    assert_eq!(request.headers()[AUTHORIZATION], format!("Bot {BOT_TOKEN}"));
    let reply = match path.as_str() {
        "users/@me" => json!({"id":"9","bot":true}),
        "applications/@me" => json!({"id":"90","bot":{"id":"9"},"flags":835584}),
        "gateway/bot" => json!({"url":state.gateway,"shards":1,
            "session_start_limit":{"total":1000,"remaining":1000,"reset_after":1000,"max_concurrency":1}}),
        "channels/20" => json!({"id":"20","type":1,"recipients":[{"id":"7"}]}),
        "channels/21" => json!({"id":"21","type":0,"guild_id":"11","permission_overwrites":[]}),
        "guilds/11" => json!({"id":"11","owner_id":"99"}),
        "guilds/11/threads/active" => json!({"threads":[],"members":[]}),
        "guilds/11/members/9" => json!({"user":{"id":"9","bot":true},"roles":["80"]}),
        "guilds/11/members/8" => json!({"user":{"id":"8","bot":false},"roles":[]}),
        "guilds/11/roles" => json!([{"id":"11","permissions":"8"},{"id":"80","permissions":"8"}]),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    Json(reply).into_response()
}

fn interaction(sequence: u64, actor: &str, channel: &str, args: &str) -> Value {
    let id = (((now() - 1_420_070_400_000) as u64) << 22) + sequence;
    let mut event = json!({"id":id.to_string(),"application_id":"90","type":2,
        "token":format!("fixture-{sequence}"),"channel_id":channel,
        "data":{"name":"cpa","options":[{"name":"args","value":args}]}});
    if channel == "20" {
        event["user"] = json!({"id":actor});
    } else {
        event["guild_id"] = json!("11");
        event["member"] = json!({"roles":[],"user":{"id":actor}});
    }
    event
}

async fn write(writes: &mut mpsc::Receiver<(String, Value)>) -> (String, Value) {
    tokio::time::timeout(Duration::from_secs(12), writes.recv())
        .await
        .expect("Discord did not publish a callback")
        .unwrap()
}

#[tokio::test]
async fn health_and_quota_return_only_as_private_discord_interactions() {
    let root = tempfile::tempdir().unwrap();
    let proxy = Proxy::install(root.path()).await;
    let model = Model::new()
        .await
        .with_stock_adapter(mercury_discord_plugin::STOCK_ADAPTER);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (wire, mut wires) = mpsc::channel(8);
    let (output, mut writes) = mpsc::channel(8);
    let server = Server {
        gateway: format!("ws://{address}/"),
        wire,
        writes: output,
    };
    let app = Router::new()
        .route("/", get(serve_wire))
        .fallback(api)
        .with_state(server.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let settings = serde_json::from_value(json!({
        "grants":{"users":["7","8"]}, "operators":["7"], "commands":{"sync":false},
        "guilds":{"11":{"channels":{"21":{}}}},
    }))
    .unwrap();
    let adapter = mercury_discord_plugin::fixture_adapter(
        root.path(),
        "discord-fixture",
        settings,
        format!("http://{address}/api/v10/").parse().unwrap(),
    )
    .unwrap();
    let gateway = model.gateway(root.path(), vec![adapter]).await;
    let lease = gateway
        .begin_adapter_enrollment("discord-fixture", Duration::from_secs(15))
        .await
        .unwrap();
    gateway
        .complete_adapter_enrollment(
            "discord-fixture",
            &lease.id,
            EnrollmentCredential::new(BOT_TOKEN.into()).unwrap(),
        )
        .await
        .unwrap();
    let mut wire = match tokio::time::timeout(Duration::from_secs(12), wires.recv()).await {
        Ok(Some(wire)) => wire,
        _ => panic!(
            "Discord did not connect: {}",
            gateway.messaging_status().await.unwrap()
        ),
    };
    let identify = tokio::time::timeout(Duration::from_secs(12), wire.from_bot.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(identify["op"], 2);
    wire.dispatch(
        1,
        "READY",
        json!({"user":{"id":"9","bot":true},"application":{"id":"90"},
        "session_id":"fixture","resume_gateway_url":server.gateway}),
    )
    .await;

    wire.dispatch(
        2,
        "INTERACTION_CREATE",
        interaction(2, "8", "21", "quota fixture-cpa devin"),
    )
    .await;
    let (_, denied) = write(&mut writes).await;
    assert_eq!(denied["type"], 4);
    assert_eq!(denied["data"]["flags"], 64);
    assert!(
        denied["data"]["content"]
            .as_str()
            .unwrap()
            .contains("refused")
    );
    assert_eq!(proxy.counts(), (0, 0));

    for (sequence, args, check) in [
        (3, "fixture-cpa devin", health as fn(&str)),
        (4, "quota fixture-cpa devin", quota),
    ] {
        wire.dispatch(
            sequence,
            "INTERACTION_CREATE",
            interaction(sequence, "7", "20", args),
        )
        .await;
        let (path, ack) = write(&mut writes).await;
        assert!(path.starts_with("interactions/"));
        assert_eq!(ack["type"], 5);
        assert_eq!(ack["data"]["flags"], 64);
        let (path, reply) = write(&mut writes).await;
        assert!(path.starts_with(&format!("webhooks/90/fixture-{sequence}")));
        let text = reply["content"].as_str().unwrap();
        assert!(text.starts_with("```\n"));
        check(text);
        assert_eq!(proxy.counts(), (1, (sequence == 4) as usize));
    }
    assert!(model.requests().is_empty());
    gateway.shutdown().await.unwrap();
    task.abort();
}
