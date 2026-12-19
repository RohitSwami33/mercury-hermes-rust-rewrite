//! Context recovery retries an unstreamed request once and preserves a partial reply.
use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::{get, post}};
use mercury_engine::{CancellationToken, Config, Entry, Session, Status};
use serde_json::json;
use std::{sync::{Arc, atomic::{AtomicUsize, Ordering}}, time::Duration};

#[tokio::test]
async fn overflow_recovery_is_bounded_and_never_replays_streamed_text() {
    for (streamed, expected) in [(false, 2), (true, 1)] {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let app = Router::new()
            .route("/v1/models", get(|| async {
                Json(json!({"data":[{"id":"context-fixture","context_length":32768}]}))
            }))
            .route("/v1/chat/completions", post(move || {
                let seen = seen.clone();
                async move {
                    let request = seen.fetch_add(1, Ordering::SeqCst) + 1;
                    let failure = json!({"error":{
                        "code":"context_length_exceeded","message":"Maximum context length exceeded"
                    }});
                    if request <= expected {
                        if !streamed {
                            return (StatusCode::PAYLOAD_TOO_LARGE, Json(failure)).into_response();
                        }
                        let chunk = json!({"choices":[{"index":0,
                            "delta":{"content":"Visible reply"},"finish_reason":null}]});
                        return ([("content-type","text/event-stream")],
                            format!("data: {chunk}\n\ndata: {failure}\n\ndata: [DONE]\n\n")).into_response();
                    }
                    // Let an invalid extra retry finish so its assertions report the error.
                    let reply = json!({"choices":[{"index":0,
                        "delta":{"content":"Unexpected retry"},"finish_reason":"stop"}]});
                    ([("content-type","text/event-stream")],
                        format!("data: {reply}\n\ndata: [DONE]\n\n")).into_response()
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = Config {
            base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
            model: "context-fixture".into(), api_key: String::new(), ..Default::default()
        };
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let profile = tempfile::tempdir().unwrap();
        let mut session = Session::open_channel(&profile.path().join("chat"), profile.path()).unwrap();
        let (events, _rx) = async_channel::unbounded();
        tokio::time::timeout(Duration::from_secs(15), session.turn(
            config, "Continue".into(), events, CancellationToken::new(),
        )).await.expect("Context recovery must stop after its one retry").unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), expected);
        let turn = session.history().turns.last().unwrap();
        assert!(matches!(turn.status, Status::Failed(_)));
        if streamed {
            assert!(turn.entries.iter().any(|entry| matches!(
                entry, Entry::Assistant { text, .. } if text.contains("Visible reply")
            )));
        }
        server.abort();
    }
}
