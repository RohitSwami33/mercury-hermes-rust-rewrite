use axum::{Json, Router, extract::State, http::StatusCode, response::{IntoResponse, Response, Sse, sse::Event as SseEvent}, routing::post};
use futures_util::stream;
use mercury_engine::{CancellationToken, Config, Session, Status};
use serde_json::{Value, json};
use std::{convert::Infallible, sync::{Arc, Mutex}};
use tempfile::tempdir;

type Requests = Arc<Mutex<Vec<Value>>>;

/// One second of 8 kHz mono 16-bit silence.
fn silence() -> Vec<u8> {
    let mut wav = b"RIFF".to_vec();
    wav.extend(16036u32.to_le_bytes());
    wav.extend(b"WAVEfmt ");
    for field in [16u32, 0x0001_0001, 8000, 16000, 0x0010_0002] {
        wav.extend(field.to_le_bytes());
    }
    wav.extend(b"data");
    wav.extend(16000u32.to_le_bytes());
    wav.resize(wav.len() + 16000, 0);
    wav
}

/// Records each request. The model named `primary` is unavailable, and every other model answers.
async fn model(State(requests): State<Requests>, Json(body): Json<Value>) -> Response {
    let unavailable = body["model"] == "primary";
    requests.lock().unwrap().push(body);
    if unavailable {
        return (StatusCode::SERVICE_UNAVAILABLE, "Unavailable").into_response();
    }
    let data = json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]});
    Sse::new(stream::iter([
        Ok::<_, Infallible>(SseEvent::default().data(data.to_string())),
        Ok(SseEvent::default().data("[DONE]")),
    ])).into_response()
}

/// A provider whose catalog lists `hearing` as models that accept audio, and its first model.
async fn provider(seen: &Requests, hearing: &[&str], model_id: &str) -> (Config, tokio::task::JoinHandle<()>) {
    let catalog = json!({"data": hearing.iter().map(|id| json!({
        "id": id, "architecture": {"input_modalities": ["text", "audio"]},
    })).chain([
        json!({"id":"reads","architecture":{"input_modalities":["text"]}}),
        json!({"id":"vision","architecture":{"input_modalities":["text","image"]}}),
        json!({"id":"documents","architecture":{"input_modalities":["text","application/pdf"]}}),
    ]).collect::<Vec<_>>()});
    let app = Router::new()
        .route("/v1/models", axum::routing::get(move || { let catalog = catalog.clone(); async move { Json(catalog) } }))
        .route("/v1/chat/completions", post(model)).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, model: model_id.into(),
        api_key: String::new(), base_url: format!("http://{}/v1", listener.local_addr().unwrap()) };
    (config, tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); }))
}

#[tokio::test]
async fn a_resumed_tool_pdf_skips_unlisted_and_image_only_fallbacks() {
    use mercury_engine::{Entry, History, ToolCall, Turn};
    let seen = Requests::default();
    let (primary, server) = provider(&seen, &[], "primary").await;
    let profile = tempdir().unwrap();
    let settings = json!({"fallback_providers": [
        {"provider":"chat","model":"unlisted"},
        {"provider":"chat","model":"vision"},
        {"provider":"chat","model":"documents"}
    ]});
    mercury_engine::settings::ProfileSettings::update(profile.path(), settings.as_object().unwrap()).unwrap();
    let dir = profile.path().join("chat");
    let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"%PDF-1.7\nfixture");
    let result = json!({"content":[{"type":"resource","resource":{
        "uri":"file:///report.pdf","mimeType":"application/pdf","blob":encoded
    }}]});
    let call = ToolCall { id: "report".into(), name: "files__read".into(), arguments: "{}".into() };
    let mut history = History::default();
    history.turns.push(Turn {
        attachments: vec![], prompt: "Read the report".into(), context: String::new(),
        model: "primary".into(), status: Status::Complete, message_times: vec![],
        entries: vec![
            Entry::Assistant { text: String::new(), calls: vec![call.clone()], continuation: None },
            Entry::Tool { id: call.id, name: call.name, approved: true, result: result.to_string(), content: None },
            Entry::Assistant { text: "Read".into(), calls: vec![], continuation: None },
        ],
    });
    std::fs::create_dir_all(&dir).unwrap();
    mercury_engine::create_conversation(&dir, &history).unwrap();
    let mut session = Session::open_for_profile(&dir, None, profile.path()).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    session.turn(primary, "Summarize".into(), tx, CancellationToken::new()).await.unwrap();
    server.abort();
    let requests = seen.lock().unwrap();
    assert!(requests.iter().any(|body| body["model"] == "primary"));
    assert!(requests.iter().all(|body| body["model"] == "primary" || body["model"] == "documents"));
    let last = requests.last().unwrap();
    assert_eq!(last["model"], "documents");
    assert_eq!(last.to_string().matches(&format!("data:application/pdf;base64,{encoded}")).count(), 1);
    assert_eq!(session.history().turns.last().unwrap().status, Status::Complete);
}

/// How many copies of the clip each request carries.
fn copies(bodies: &[Value], encoded: &str) -> Vec<usize> {
    bodies.iter().map(|body| body.to_string().matches(encoded).count()).collect()
}

/// One turn with the clip attached, sent to an unavailable primary under `settings`.
async fn clip_turn_through_fallbacks(settings: Value) -> (Session, Vec<Value>, String) {
    let wav = silence();
    let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &wav);
    let seen = Requests::default();
    let (primary, server) = provider(&seen, &["primary", "hears"], "primary").await;
    let profile = tempdir().unwrap();
    mercury_engine::settings::ProfileSettings::update(profile.path(), settings.as_object().unwrap()).unwrap();
    let dir = profile.path().join("chat");
    let mut session = Session::open_for_profile(&dir, None, profile.path()).unwrap();
    let clip = mercury_engine::Attachment::capture_bytes(&dir, "memo.wav".into(), &wav).unwrap();
    let (tx, _rx) = async_channel::unbounded();
    session.turn_with_attachments(primary, "Listen".into(), vec![clip], tx, CancellationToken::new()).await.unwrap();
    server.abort();
    let requests = std::mem::take(&mut *seen.lock().unwrap());
    (session, requests, encoded)
}

#[tokio::test]
async fn a_text_only_profile_sends_no_clip_to_any_fallback() {
    let (session, requests, encoded) = clip_turn_through_fallbacks(json!({
        "audio_input": "text",
        "fallback_providers": [{"provider":"chat","model":"hears"}],
    })).await;
    assert_eq!(session.history().turns[0].status, Status::Complete);
    assert_eq!(session.history().turns[0].model, "hears");
    assert_eq!(requests.last().unwrap()["model"], "hears", "the fallback that hears audio answered");
    assert!(requests.len() >= 2, "the primary was tried first");
    assert!(copies(&requests, &encoded).iter().all(|count| *count == 0), "text never sends the clip, on any attempt");
    for request in &requests {
        assert!(request.to_string().contains("[audio omitted: audio input is set to text for this profile]"), "{}", request["model"]);
    }
}

#[tokio::test]
async fn a_clip_skips_a_fallback_its_catalog_does_not_list_and_reaches_the_one_that_hears() {
    let (session, requests, encoded) = clip_turn_through_fallbacks(json!({
        "fallback_providers": [
            {"provider":"chat","model":"unlisted"},
            {"provider":"chat","model":"reads"},
            {"provider":"chat","model":"hears"},
        ],
    })).await;
    assert_eq!(session.history().turns[0].status, Status::Complete);
    assert_eq!(session.history().turns[0].model, "hears");
    let models = requests.iter().map(|request| request["model"].as_str().unwrap()).collect::<Vec<_>>();
    assert!(!models.contains(&"unlisted") && !models.contains(&"reads"), "{models:?}");
    assert_eq!(models.last(), Some(&"hears"));
    assert!(copies(&requests, &encoded).iter().all(|count| *count == 1), "each attempt carries the one clip");
}

#[tokio::test]
async fn an_attached_clip_is_heard_once_by_a_model_that_accepts_audio_and_never_left_out_unsaid() {
    let wav = silence();
    let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &wav);
    let seen = Requests::default();
    let (hears, server) = provider(&seen, &["hears"], "hears").await;
    let reads = Config { model: "reads".into(), ..hears.clone() };
    let profile = tempdir().unwrap();
    let (tx, _rx) = async_channel::unbounded();
    let requests = || std::mem::take(&mut *seen.lock().unwrap());
    let copies = |bodies: &[Value]| copies(bodies, &encoded);

    let dir = profile.path().join("chat");
    let mut session = Session::open_for_profile(&dir, None, profile.path()).unwrap();
    let clip = mercury_engine::Attachment::capture_bytes(&dir, "memo.wav".into(), &wav).unwrap();
    session.turn_with_attachments(hears.clone(), "Listen".into(), vec![clip.clone()], tx.clone(), CancellationToken::new()).await.unwrap();
    assert_eq!(session.history().turns[0].status, Status::Complete);
    let heard = requests();
    assert_eq!(copies(&heard), [1], "the clip arrives once");
    assert!(heard[0]["messages"].to_string().contains(r#""type":"input_audio""#));

    // The clip belongs to its own message: a later one does not carry a second copy, and a model
    // that cannot hear the earlier clip is told it was left out.
    session.turn(hears.clone(), "And now?".into(), tx.clone(), CancellationToken::new()).await.unwrap();
    assert_eq!(copies(&requests()), [1], "history replays the one clip, the new message adds none");
    session.turn(reads.clone(), "Summarize".into(), tx.clone(), CancellationToken::new()).await.unwrap();
    assert_eq!(session.history().turns[2].status, Status::Complete);
    let replayed = requests();
    assert_eq!(copies(&replayed), [0]);
    assert!(replayed[0].to_string().contains("[audio omitted: this model is not known to accept audio]"), "{}", replayed[0]);

    // A clip attached to this message stops the turn before any request when its model cannot
    // take it, and the same clip is sent after the user picks a model that can.
    session.turn_with_attachments(reads.clone(), "Listen again".into(), vec![clip.clone()], tx.clone(), CancellationToken::new()).await.unwrap();
    assert!(matches!(
        &session.history().turns[3].status,
        Status::Failed(reason) if reason.contains("The attached audio was not sent: this model is not known to accept audio"),
    ), "{:?}", session.history().turns[3].status);
    assert!(requests().is_empty(), "nothing was sent without the clip");

    // With audio input set to text the clip is never sent, and the model is told so.
    mercury_engine::settings::ProfileSettings::update(profile.path(), json!({"audio_input":"text"}).as_object().unwrap()).unwrap();
    let text_dir = profile.path().join("text");
    let mut text = Session::open_for_profile(&text_dir, None, profile.path()).unwrap();
    let clip = mercury_engine::Attachment::capture_bytes(&text_dir, "memo.wav".into(), &wav).unwrap();
    text.turn_with_attachments(hears, "Listen".into(), vec![clip], tx, CancellationToken::new()).await.unwrap();
    assert_eq!(text.history().turns[0].status, Status::Complete);
    let told = requests();
    assert_eq!(copies(&told), [0]);
    assert!(told[0].to_string().contains("[audio omitted: audio input is set to text for this profile]"), "{}", told[0]);
    server.abort();
}
