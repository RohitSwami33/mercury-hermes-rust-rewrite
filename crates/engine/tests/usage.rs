use axum::{
    Json, Router,
    extract::State,
    response::{Sse, sse::Event as SseEvent},
    routing::post,
};
use futures_util::stream;
use hermes_engine::{CancellationToken, Config, Event, Session, Status, usage};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    sync::{Arc, Mutex},
};
use tempfile::tempdir;

type Requests = Arc<Mutex<Vec<Value>>>;

/// The first request asks for a tool and reports no usage; later ones answer and report it.
async fn model(
    State(requests): State<Requests>,
    Json(body): Json<Value>,
) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
    let count = {
        let mut requests = requests.lock().unwrap();
        requests.push(body.clone());
        requests.len()
    };
    let mut frames = vec![];
    if count == 1 {
        frames.push(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"clock-1","type":"function",
            "function":{"name":"clock","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}));
    } else {
        frames.push(
            json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]}),
        );
        frames.push(
            json!({"choices":[],"usage":{"prompt_tokens":100 * count,"completion_tokens":count,
            "prompt_tokens_details":{"cached_tokens":50 * count}}}),
        );
    }
    let events = frames
        .into_iter()
        .map(|frame| Ok(SseEvent::default().data(frame.to_string())))
        .chain([Ok(SseEvent::default().data("[DONE]"))]);
    Sse::new(stream::iter(events.collect::<Vec<_>>()))
}

#[tokio::test]
async fn each_reported_request_is_kept_with_its_turn_and_route_and_sent_to_the_client() {
    let requests = Requests::default();
    let server = Router::new()
        .route("/v1/chat/completions", post(model))
        .with_state(requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, server).await.unwrap();
    });
    let profile = tempdir().unwrap();
    let chat = tempdir().unwrap();
    let patch = json!({"approval_mode":"off"});
    hermes_engine::settings::ProfileSettings::update(profile.path(), patch.as_object().unwrap())
        .unwrap();
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: format!("{origin}/v1"),
        model: "fixture".into(),
        api_key: String::new(),
    };
    let mut session = Session::open_for_profile(chat.path(), None, profile.path()).unwrap();
    let (events, received) = async_channel::unbounded();
    for prompt in ["What time is it?", "Again"] {
        session
            .turn(
                config.clone(),
                prompt.into(),
                events.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            session.history().turns.last().unwrap().status,
            Status::Complete
        );
    }
    assert_eq!(
        requests.lock().unwrap().len(),
        3,
        "a tool round, its answer, then the second turn"
    );

    let sent: Vec<usage::Record> = std::iter::from_fn(|| received.try_recv().ok())
        .filter_map(|event| match event {
            Event::Usage(record) => Some(record),
            _ => None,
        })
        .collect();
    let saved = usage::read(chat.path()).unwrap();
    assert_eq!(sent, saved, "the client hears what was saved");
    let shape: Vec<_> = saved
        .iter()
        .map(|record| (record.turn, record.model.as_str(), record.usage))
        .collect();
    assert_eq!(
        shape,
        [
            (
                0,
                "fixture",
                usage::Usage {
                    input: 100,
                    output: 2,
                    cache_read: 100,
                    cache_write: 0
                }
            ),
            (
                1,
                "fixture",
                usage::Usage {
                    input: 150,
                    output: 3,
                    cache_read: 150,
                    cache_write: 0
                }
            ),
        ]
    );
    assert!(
        saved
            .iter()
            .all(|record| !record.route.is_empty() && record.at_ms > 0)
    );
    assert_eq!(usage::total(&saved).cache_hit_percent(), Some(50));
    std::fs::remove_file(chat.path().join("usage.jsonl")).unwrap();
    std::fs::create_dir(chat.path().join("usage.jsonl")).unwrap();
    session
        .turn(config, "Once more".into(), events, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        session.history().turns.last().unwrap().status,
        Status::Complete
    );
    assert!(std::iter::from_fn(|| received.try_recv().ok()).any(|event|
        matches!(event, Event::Warning(message) if message.contains("Could not record token usage"))));
    server.abort();
}
