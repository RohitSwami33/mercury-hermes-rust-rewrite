//! Exercise the shipped page in an isolated browser against a loopback gateway fixture.
mod browser;
use axum::{
    Json, Router,
    extract::{OriginalUri, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Log {
    created: usize,
    submissions: Vec<Value>,
    tools: usize,
    settled: bool,
}
type Fixture = Arc<Mutex<Log>>;

fn receipt(done: bool) -> Value {
    json!({"ref":{"session_id":"chat"},"admission_id":"turn-1",
        "status":if done {"terminal"} else {"started"},
        "outcome":if done {"complete"} else {""}})
}

async fn send(State(state): State<Fixture>, Json(body): Json<Value>) -> Response {
    let mut log = state.lock().unwrap();
    log.submissions.push(body);
    if log.submissions.len() == 1 {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    (StatusCode::ACCEPTED, Json(receipt(false))).into_response()
}

// Close each stream after one batch. The second connection has missed the replay
// window. The final receipt is available only via a read of the admitted run.
async fn events(State(state): State<Fixture>, OriginalUri(uri): OriginalUri) -> Response {
    let mut log = state.lock().unwrap();
    let frames = match uri.query() {
        None => {
            log.tools += 1;
            "id: one\nevent: message.delta\ndata: {\"delta\":\"streaming\"}\n\n\
             id: two\nevent: tool.completed\ndata: {\"tool_id\":\"call\",\"tool\":\"echo\",\"preview\":\"preview\"}\n\n"
        }
        Some("cursor=two") => {
            log.settled = true;
            "id: three\nevent: run.snapshot\ndata: {\"messages\":[{\"role\":\"assistant\",\"text\":\"after gap\"}]}\n\n"
        }
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    ([(header::CONTENT_TYPE, "text/event-stream")], frames).into_response()
}

async fn history(State(state): State<Fixture>, OriginalUri(uri): OriginalUri) -> Json<Value> {
    let older = uri
        .query()
        .unwrap_or_default()
        .contains("before_cursor=previous");
    let rows = if older {
        json!([{"role":"user","content":"oldest"}])
    } else if state.lock().unwrap().settled {
        json!([{"role":"user","content":"try echo"},{"role":"tool","content":"echo output"},
            {"role":"assistant","content":"stored answer"}])
    } else {
        json!([])
    };
    Json(json!({"session_id":"chat","messages":rows,
        "pagination":{"has_more":!older,"next_cursor":"previous"}}))
}

const CHECKS: &str = r#"
  const type = value => { el('prompt').value = value; el('prompt').dispatchEvent(new Event('input')); };
  const messages = () => el('messages').textContent;
  const live = () => el('live').textContent;
  await wait('history list', () => known.has('other'));
  el('new').click();
  await wait('create', () => selected?.id === 'chat');
  type('try echo');
  el('send').click();
  await wait('retry', () => el('send').textContent === 'Retry' && !el('send').disabled);
  known.get('other').click();
  known.get('chat').click();
  if (el('prompt').value !== 'try echo') throw Error('draft lost');
  el('send').click();
  await wait('delta and tool', () => live().includes('streaming') && live().includes('preview'));
  type('next draft');
  await wait('gap', () => live().includes('after gap') && !live().includes('streaming'));
  await wait('terminal', () => el('receipt').textContent.includes('turn-1') && messages().includes('stored answer'));
  if (live() || !messages().includes('echo output') || el('prompt').value !== 'next draft') throw Error('reconcile');
  el('earlier').click();
  await wait('paging', () => messages().includes('oldest') && messages().includes('stored answer'));
"#;

async fn exercise(prefix: &str) {
    let state = Fixture::default();
    let routes = Router::new()
        .route(
            "/api/sessions",
            get(|| async { Json(json!({"sessions":[{"id":"other","title":"Other"}],"total":1})) })
                .post(
                    |State(state): State<Fixture>, headers: HeaderMap| async move {
                        if !headers.contains_key("idempotency-key") {
                            return StatusCode::BAD_REQUEST.into_response();
                        }
                        state.lock().unwrap().created += 1;
                        Json(json!({"id":"chat","title":"Fixture"})).into_response()
                    },
                ),
        )
        .route("/api/sessions/chat/messages", get(history))
        .route("/api/sessions/chat/runs", post(send))
        .route("/api/sessions/chat/runs/turn-1/events", get(events))
        .route(
            "/api/sessions/chat/runs/turn-1",
            get(|State(state): State<Fixture>| async move {
                Json(json!({"receipt":receipt(state.lock().unwrap().settled)}))
            }),
        )
        .with_state(state.clone());
    browser::run(prefix, routes, CHECKS).await;
    let log = state.lock().unwrap();
    assert_eq!((log.created, log.tools, log.submissions.len()), (1, 1, 2));
    assert_eq!(log.submissions[0], log.submissions[1]);
    assert_eq!(log.submissions[1]["text"], "try echo");
    assert!(
        log.submissions[1]["submission_id"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_chat_reconciles_a_missed_stream_without_repeating_work() {
    exercise("").await;
    exercise("/mercury").await;
}
