//! Drive native profile notes through the same gateway and model boundary as a chat.
use super::*;
use mercury_engine::settings::ProfileSettings;
use mercury_gateway::{
    client::{ClientOptions, GatewayClient},
    owner,
};
use std::{fs, path::Path};

const FIRST: &str = "Use the voice of a cartographer.";
const SECOND: &str = "Use the voice of a botanist.";

async fn probe(
    client: &mut Client,
    provider: &Provider,
    id: &str,
    submission: &str,
    visible: bool,
    tool: bool,
    persona: Option<&str>,
) {
    client
        .ok(
            "prompt.submit",
            json!({
                "session_id": id, "submission_id": submission, "text": CONTEXT_PROBE,
            }),
        )
        .await;
    let report = context_report(&client.event("message.complete").await);
    assert_eq!(report["notes_visible"], visible, "{submission}");
    assert_eq!(report["notes_tool"], tool, "{submission}");
    assert_eq!(report["query_tool"], false, "{submission}");
    let requests = provider.observed_requests.as_ref().unwrap().lock().unwrap();
    let messages = requests.last().unwrap()["messages"].as_array().unwrap();
    let system = messages
        .iter()
        .filter(|m| m["role"] == "system")
        .map(|m| m["content"].as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    for marker in [FIRST, SECOND] {
        assert_eq!(
            system.contains(marker),
            persona == Some(marker),
            "{submission}: {marker}"
        );
    }
}

#[tokio::test]
async fn profile_notes_and_persona_follow_refresh_and_opt_out_across_restart() {
    let provider = Provider::start_observing_requests().await;
    let binary = Path::new(env!("CARGO_BIN_EXE_mercury-gateway"));
    let home = TempDir::new().unwrap();
    let notes = home.path().join("memories");
    fs::create_dir(&notes).unwrap();
    fs::write(notes.join("MEMORY.md"), PROFILE_NOTE).unwrap();
    let soul = home.path().join("SOUL.md");
    fs::write(&soul, FIRST).unwrap();
    let select = |mode| {
        ProfileSettings::update(
            home.path(),
            json!({"memory_provider":mode}).as_object().unwrap(),
        )
        .unwrap();
    };
    select("notes");
    let gateway = PortableGateway::start(binary, home.path(), &provider.config()).await;
    let mut client = gateway.client().await;
    let first = client.ok("session.create", json!({"title":"First"})).await;
    let id = first["session_id"].as_str().unwrap();
    probe(&mut client, &provider, id, "first", true, true, Some(FIRST)).await;
    fs::write(&soul, SECOND).unwrap();
    probe(
        &mut client,
        &provider,
        id,
        "pinned",
        true,
        true,
        Some(FIRST),
    )
    .await;
    let control = owner::discover(home.path()).await.unwrap().unwrap();
    let private = GatewayClient::new(ClientOptions::default());
    control.connect(&private).await.unwrap();
    private
        .request("session.resume", json!({"session_id":id}))
        .await
        .unwrap();
    let result = private
        .request("session.context.refresh", json!({"session_id":id}))
        .await
        .unwrap();
    assert_eq!(result["status"], "refresh_pending");
    private.close();
    probe(
        &mut client,
        &provider,
        id,
        "refresh",
        true,
        true,
        Some(SECOND),
    )
    .await;
    let tools = |enabled| {
        ProfileSettings::update(
            home.path(),
            json!({"memory_tool":enabled}).as_object().unwrap(),
        )
        .unwrap();
    };
    tools(false);
    probe(
        &mut client,
        &provider,
        id,
        "read-only",
        true,
        false,
        Some(SECOND),
    )
    .await;
    tools(true);
    probe(
        &mut client,
        &provider,
        id,
        "enabled",
        true,
        true,
        Some(SECOND),
    )
    .await;
    let second = client.ok("session.create", json!({"title":"Second"})).await;
    probe(
        &mut client,
        &provider,
        second["session_id"].as_str().unwrap(),
        "second",
        true,
        true,
        Some(SECOND),
    )
    .await;
    drop(client);
    gateway.shutdown().await;

    let sibling = TempDir::new().unwrap();
    let gateway = PortableGateway::start(binary, sibling.path(), &provider.config()).await;
    let mut client = gateway.client().await;
    let chat = client.ok("session.create", json!({"title":"First"})).await;
    probe(
        &mut client,
        &provider,
        chat["session_id"].as_str().unwrap(),
        "sibling",
        false,
        true,
        None,
    )
    .await;
    drop(client);
    gateway.shutdown().await;

    select("off");
    let gateway = PortableGateway::start(binary, home.path(), &provider.config()).await;
    let mut client = gateway.client().await;
    client.ok("session.resume", json!({"session_id":id})).await;
    probe(
        &mut client,
        &provider,
        id,
        "restart",
        false,
        false,
        Some(SECOND),
    )
    .await;
    drop(client);
    gateway.shutdown().await;
    assert_eq!(
        fs::read_to_string(notes.join("MEMORY.md")).unwrap(),
        PROFILE_NOTE
    );
    assert_eq!(provider.memory_requests.load(Ordering::Relaxed), 0);
}
