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
    let mut admitted = receipt(false);
    if log.submissions.len() == 3 {
        admitted["admission_id"] = json!("retired");
    }
    if log.submissions.len() == 4 {
        admitted["admission_id"] = json!("unknown-1");
        admitted["status"] = json!("unknown");
    }
    if log.submissions.len() == 5 {
        return StatusCode::FORBIDDEN.into_response();
    }
    if log.submissions.len() == 6 {
        admitted["admission_id"] = json!("withdrawn");
    }
    (StatusCode::ACCEPTED, Json(admitted)).into_response()
}

// Close each stream after one batch. The second connection has missed the replay
// window. The final receipt is available only via a read of the admitted run.
async fn events(State(state): State<Fixture>, OriginalUri(uri): OriginalUri) -> Response {
    let mut log = state.lock().unwrap();
    let frames = match uri.query() {
        None => {
            log.tools += 1;
            "id: one\nevent: message.delta\ndata: {\"delta\":\"streaming\"}\n\n\
             id: steer\nevent: message.correction\ndata: {\"payload\":{\"text\":\"redirect\"}}\n\n\
             id: reply\nevent: message.delta\ndata: {\"delta\":\"continued\"}\n\n\
             id: two\nevent: tool.completed\ndata: {\"tool_id\":\"call\",\"tool\":\"echo\",\"preview\":\"preview\"}\n\n"
        }
        Some("cursor=two") => {
            log.settled = true;
            "id: three\nevent: run.snapshot\ndata: {\"messages\":[{\"role\":\"user\",\"text\":\"try echo\"},{\"role\":\"user\",\"text\":\"redirect\"},{\"role\":\"assistant\",\"text\":\"after gap\"}]}\n\n"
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
    } else if state.lock().unwrap().submissions.len() >= 4 {
        json!([{"role":"assistant","content":"stored answer"},
            {"role":"tool","turn_id":"unknown-1","content":"saved partial result"}])
    } else if state.lock().unwrap().settled {
        json!([{"role":"user","content":"try echo"},{"role":"tool","content":"echo output"},
            {"role":"assistant","content":"stored answer"}])
    } else if state.lock().unwrap().tools > 0 {
        json!([{"role":"user","turn_id":"turn-1","content":"try echo"}])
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
  await wait('history list', () => known.has('other') && !el('new').hidden);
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
  if (!live().includes('You · redirect') || !live().includes('continued')) throw Error('missing steer');
  known.get('other').click();
  known.get('chat').click();
  await wait('history loaded', () => !selected.loading);
  if (messages().includes('try echo')) throw Error('duplicate prompt');
  el('prompt').focus();
  type('next draft');
  await wait('gap', () => live().includes('after gap') && !live().includes('streaming'));
  if (!live().includes('redirect')) throw Error('lost steer on snapshot');
  await wait('terminal', () => el('receipt').textContent.includes('turn-1') && messages().includes('stored answer'));
  if (live() || !messages().includes('echo output') || el('prompt').value !== 'next draft') throw Error('reconcile');
  if (document.activeElement !== el('prompt')) throw Error('lost focus');
  el('earlier').click();
  await wait('paging', () => messages().includes('oldest') && messages().includes('stored answer'));
  el('send').click();
  await wait('admitted', () => el('prompt').value === '');
  type('keep me');
  await wait('retired', () => el('receipt').textContent.includes('Receipt unavailable') && !el('send').disabled);
  if (el('prompt').value !== 'keep me' || !live().includes('next draft')) throw Error('retired draft lost');
  await wait('restored', () => messages().includes('stored answer') && !messages().includes('oldest'));
  el('send').click();
  await wait('unknown', () => el('receipt').textContent.includes('Outcome unknown') && !selected.loading);
  if (!live().includes('keep me')) throw Error('unsaved turn lost');
  if (!messages().includes('saved partial result')) throw Error('partial history hidden');
  type('denied');
  el('send').click();
  await wait('denied', () => el('receipt').textContent.includes('Sending unavailable'));
  if (el('prompt').value !== 'denied' || !messages().includes('stored answer')) throw Error('draft cleared');
  type('new work');
  el('send').click();
  await wait('observing', () => el('prompt').value === '');
  type('draft during stream');
  await wait('forbidden lookup', () => el('receipt').textContent.includes('withdrawn') && !el('send').disabled);
  if (el('prompt').value !== 'draft during stream' || !live().includes('new work')) throw Error('recovery blocked');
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
            "/api/sessions/chat/runs/withdrawn",
            get(|| async { StatusCode::FORBIDDEN }),
        )
        .route(
            "/api/sessions/chat/runs/turn-1",
            get(|State(state): State<Fixture>| async move {
                Json(json!({"receipt":receipt(state.lock().unwrap().settled)}))
            }),
        )
        .with_state(state.clone());
    let member = routes.clone().route(
        "/api/auth/me",
        get(|| async { Json(json!({"user_id":"reader","member_id":"member"})) }),
    );
    browser::run(
        prefix,
        member,
        r#"
      await wait('member', () => known.has('other'));
      known.get('other').click();
      await wait('loaded', () => !selected.loading);
      if (!el('compose').hidden || !el('new').hidden) throw Error('read only');
    "#,
    )
    .await;
    let operator = routes.route(
        "/api/auth/me",
        get(|| async { Json(json!({"user_id":"operator"})) }),
    );
    browser::run(prefix, operator, CHECKS).await;
    let log = state.lock().unwrap();
    assert_eq!((log.created, log.tools, log.submissions.len()), (1, 1, 6));
    assert_eq!(log.submissions[0], log.submissions[1]);
    assert_eq!(log.submissions[2]["text"], "next draft");
    assert_ne!(
        log.submissions[2]["submission_id"],
        log.submissions[1]["submission_id"]
    );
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
